//! A `libsqlite3`-compatible C ABI (subset) over [graphitesql](https://crates.io/crates/graphitesql).
//!
//! This is the ROADMAP **D7 (C-API shim)** track. It exports `extern "C"`
//! functions with the same names, signatures and result codes as SQLite's C API,
//! so existing C/C++/FFI code that links `libsqlite3` can link this instead and
//! drive graphitesql's engine.
//!
//! # The `capi` feature
//!
//! The core `graphitesql` crate is `#![forbid(unsafe_code)]`, `no_std`+alloc and
//! zero-dependency. A C ABI needs `extern "C"`, raw pointers and `unsafe`, so this
//! module is gated behind the opt-in `capi` feature with a scoped
//! `#[allow(unsafe_code)]`; the rest of the crate stays `deny(unsafe_code)`.
//!
//! # Scope
//!
//! The connection/statement lifecycle and the common read/write path:
//! `open`/`open_v2`/`close`, `exec`, `prepare_v2`/`step`/`reset`/`finalize`,
//! `bind_*`, `column_*`, `errmsg`/`errcode`, `changes`, `last_insert_rowid`,
//! `libversion`. Prepared statements are emulated over graphitesql's materialized
//! query model (a `step` walks the already-computed rows), which is behaviourally
//! equivalent to SQLite's incremental VDBE stepping for these entry points.
//!
//! Not (yet) covered: incremental BLOB I/O, online backup, and the
//! authorizer/hooks.

#![allow(non_camel_case_types)]
// The C ABI is documented by `include/sqlite3.h`, not rustdoc; the symbols
// intentionally mirror libsqlite3's names/signatures.
#![allow(missing_docs)]
// C ABI names are fixed by SQLite; silence Rust's "fn arg" style lints on them.
#![allow(clippy::missing_safety_doc)]

use crate::connection::Params;
use crate::{Connection, QueryResult, UpdateOp, Value};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::ffi::{c_char, c_double, c_int, c_longlong, c_uchar, c_uint, c_ulonglong, c_void};
use std::ffi::{CStr, CString};

// --- Result codes (subset of sqlite3.h) ---------------------------------------
pub const SQLITE_OK: c_int = 0;
pub const SQLITE_ERROR: c_int = 1;
pub const SQLITE_NOMEM: c_int = 7;
pub const SQLITE_RANGE: c_int = 25;
pub const SQLITE_TOOBIG: c_int = 18;
pub const SQLITE_MISUSE: c_int = 21;
pub const SQLITE_INTERNAL: c_int = 2;
pub const SQLITE_PERM: c_int = 3;
pub const SQLITE_INTERRUPT: c_int = 9;
pub const SQLITE_IOERR: c_int = 10;
pub const SQLITE_CORRUPT: c_int = 11;
pub const SQLITE_NOTFOUND: c_int = 12;
pub const SQLITE_FULL: c_int = 13;
pub const SQLITE_CANTOPEN: c_int = 14;
pub const SQLITE_PROTOCOL: c_int = 15;
pub const SQLITE_SCHEMA: c_int = 17;
pub const SQLITE_CONSTRAINT: c_int = 19;
pub const SQLITE_MISMATCH: c_int = 20;
pub const SQLITE_NOLFS: c_int = 22;
pub const SQLITE_AUTH: c_int = 23;
pub const SQLITE_FORMAT: c_int = 24;
pub const SQLITE_NOTADB: c_int = 26;
pub const SQLITE_NOTICE: c_int = 27;
pub const SQLITE_WARNING: c_int = 28;
pub const SQLITE_ABORT_ROLLBACK: c_int = SQLITE_ABORT | (2 << 8);
pub const SQLITE_CONSTRAINT_CHECK: c_int = SQLITE_CONSTRAINT | (1 << 8);
pub const SQLITE_CONSTRAINT_FOREIGNKEY: c_int = SQLITE_CONSTRAINT | (3 << 8);
pub const SQLITE_CONSTRAINT_NOTNULL: c_int = SQLITE_CONSTRAINT | (5 << 8);
pub const SQLITE_CONSTRAINT_PRIMARYKEY: c_int = SQLITE_CONSTRAINT | (6 << 8);
pub const SQLITE_CONSTRAINT_TRIGGER: c_int = SQLITE_CONSTRAINT | (7 << 8);
pub const SQLITE_CONSTRAINT_UNIQUE: c_int = SQLITE_CONSTRAINT | (8 << 8);
pub const SQLITE_CONSTRAINT_ROWID: c_int = SQLITE_CONSTRAINT | (10 << 8);
pub const SQLITE_CONSTRAINT_DATATYPE: c_int = SQLITE_CONSTRAINT | (12 << 8);
pub const SQLITE_ERROR_MISSING_COLLSEQ: c_int = SQLITE_ERROR | (1 << 8);

/// The extended result code SQLite reports for an engine error
/// (`sqlite3_extended_errcode`); its low byte is the primary code. Every
/// code the engine distinguishes is reported: the shared-cache table lock
/// (`SQLITE_LOCKED_SHAREDCACHE`), a rolled-back blob (`SQLITE_ABORT_ROLLBACK`),
/// every `SQLITE_CONSTRAINT_*` kind and the `SQLITE_CORRUPT_*` kinds (as
/// [`crate::Error::extended_code`] carries them), a missing collating
/// sequence (`SQLITE_ERROR_MISSING_COLLSEQ`), read-only
/// writes (`SQLITE_READONLY`), busy transaction control (`SQLITE_BUSY`), and the
/// primary codes [`crate::Error::code`] maps (`MISMATCH`, `TOOBIG`, `NOTADB`,
/// `CORRUPT`, `IOERR`, `CANTOPEN`, ...).
pub fn extended_code(e: &crate::Error) -> c_int {
    use crate::Error as E;
    match e {
        E::Locked(_) => SQLITE_LOCKED_SHAREDCACHE,
        E::BusySnapshot | E::ReadOnlyCode(_) => e.extended_code(),
        // SQLITE_IOERR_WRITE.
        E::Io(m) if m == crate::pager::write::IOERR_WRITE_READONLY => SQLITE_IOERR | (3 << 8),
        E::Abort(m) if m == "abort due to ROLLBACK" => SQLITE_ABORT_ROLLBACK,
        // The engine carries the exact `SQLITE_CONSTRAINT_*` and
        // `SQLITE_CORRUPT_*` codes.
        e if e.is_constraint() || e.is_corrupt() => e.extended_code(),
        E::Error(m) | E::ErrorAt(m, _) => match m.as_str() {
            "attempt to write a readonly database" => SQLITE_READONLY,
            "interrupted" => SQLITE_INTERRUPT,
            "database or disk is full" => SQLITE_FULL,
            "out of memory" => SQLITE_NOMEM,
            "authorization denied" | "not authorized" => SQLITE_AUTH,
            "database is locked" => SQLITE_BUSY,
            // sqlite3GetCollSeq.
            m if m.starts_with("no such collation sequence: ") => SQLITE_ERROR_MISSING_COLLSEQ,
            m if m.ends_with(" - SQL statements in progress") => SQLITE_BUSY,
            // A denied function is a resolve error (SQLITE_ERROR); a denied
            // column read is SQLITE_AUTH (sqlite3AuthReadCol).
            m if m.starts_with("not authorized to use function: ") => e.code(),
            m if m.starts_with("not authorized") => SQLITE_AUTH,
            m if m.starts_with("access to ") && m.ends_with(" is prohibited") => SQLITE_AUTH,
            _ => e.code(),
        },
        other => other.code(),
    }
}

/// SQLite's `sqlite3_errmsg` text for an engine error: the bare message,
/// without the `Display` prefix (`error: `, `SQL error: `, ...).
fn errmsg_of(e: &crate::Error) -> String {
    use crate::Error as E;
    match e {
        E::Error(m)
        | E::ErrorAt(m, _)
        | E::Parse(m)
        | E::ParseAt(m, _)
        | E::Abort(m)
        | E::Locked(m)
        | E::Auth(m)
        | E::Constraint(m)
        | E::ConstraintCode(m, _) => m.clone(),
        // SQLite's message: a corruption diagnostic stays out of it.
        E::Busy | E::BusySnapshot | E::Corrupt(_) | E::CorruptCode(..) => e.message().into(),
        E::Io(m) if m == crate::pager::write::IOERR_WRITE_READONLY => "disk I/O error".into(),
        other => other.to_string(),
    }
}

/// SQLite's `SQLITE_MAX_LENGTH`: the largest blob a `zeroblob` may materialize.
const CAPI_MAX_BLOB_LEN: c_longlong = 1_000_000_000;
pub const SQLITE_ROW: c_int = 100;
pub const SQLITE_DONE: c_int = 101;

/// `sqlite3_open_v2` flag: open the database read-only.
pub const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;

// Transaction states (`sqlite3_txn_state`).
pub const SQLITE_TXN_NONE: c_int = 0;
pub const SQLITE_TXN_READ: c_int = 1;
pub const SQLITE_TXN_WRITE: c_int = 2;

// --- Fundamental datatypes ----------------------------------------------------
pub const SQLITE_INTEGER: c_int = 1;
pub const SQLITE_FLOAT: c_int = 2;
pub const SQLITE_TEXT: c_int = 3;
pub const SQLITE_BLOB: c_int = 4;
pub const SQLITE_NULL: c_int = 5;

// Text encodings (only UTF-8 is meaningful here).
pub const SQLITE_UTF8: c_int = 1;

/// Destructor sentinels for `bind_text`/`bind_blob`.
pub const SQLITE_STATIC: isize = 0;
pub const SQLITE_TRANSIENT: isize = -1;

const LIBVERSION: &CStr = c"3.55.0";
const LIBVERSION_NUMBER: c_int = 3_055_000;
/// The upstream `sqlite3_sourceid()` string for 3.55.0 (the differential oracle
/// version this shim targets), reported verbatim for API compatibility.
const SOURCEID: &CStr =
    c"2026-12-07 14:18:39 c63252be05c68d554991a6c822b67595ea358916c16f2c27d1c611000e56a985";

/// A database connection. Mirrors the opaque `sqlite3` handle.
pub struct sqlite3 {
    conn: Connection,
    errmsg: Option<CString>,
    /// Scratch for `sqlite3_errmsg16`'s returned pointer (UTF-16, NUL-terminated).
    errmsg16: Option<Vec<u16>>,
    errcode: c_int,
    changes: c_int,
    last_insert_rowid: c_longlong,
    /// Byte offset of the most recent error's offending token in the SQL, or -1
    /// when unknown — surfaced by `sqlite3_error_offset`.
    error_offset: c_int,
    /// The filename this connection was opened with, NUL-terminated and stable for
    /// the connection's lifetime — surfaced by `sqlite3_db_filename` for the `main`
    /// schema: the name, then the URI parameters (see `filename_buffer`).
    /// `""` for a temp/in-memory database; empty (NULL) after a failed open.
    filename: Vec<u8>,
    /// Raw pointers to the connection's live prepared statements, in creation
    /// order — pushed on prepare, removed on finalize. Powers `sqlite3_next_stmt`.
    stmts: Vec<*mut sqlite3_stmt>,
    /// The boolean `SQLITE_DBCONFIG_*` settings (bit `op - 1002`).
    dbconfig: u32,
}

impl sqlite3 {
    fn set_error(&mut self, code: c_int, msg: &str) {
        self.errcode = code;
        self.errmsg = Some(CString::new(msg).unwrap_or_default());
        self.error_offset = -1;
    }
    /// Record an engine error, capturing its token byte offset (a syntax error
    /// carries one, like `sqlite3_error_offset`) when present. The extended
    /// code ([`extended_code`]) is kept for `sqlite3_extended_errcode`; the
    /// primary code (its low byte) is returned.
    fn set_error_e(&mut self, e: &crate::Error) -> c_int {
        let ext = extended_code(e);
        self.set_error(ext, &errmsg_of(e));
        self.error_offset = e.parse_offset().map_or(-1, |o| o as c_int);
        ext & 0xff
    }
    fn clear_error(&mut self) {
        self.errcode = SQLITE_OK;
        self.errmsg = None;
        self.error_offset = -1;
    }
}

/// A prepared statement. Mirrors the opaque `sqlite3_stmt` handle.
pub struct sqlite3_stmt {
    db: *mut sqlite3,
    sql: String,
    /// The statement's original bytes when they are not valid UTF-8 (`sql` then
    /// holds their same-length UTF-8 shadow). Executed through the byte API so
    /// non-UTF-8 string literals keep their exact bytes, as in SQLite.
    raw: Option<Vec<u8>>,
    params: Params,
    /// Materialized rows for a row-producing statement (set on first `step`).
    result: Option<QueryResult>,
    /// Index of the row a subsequent `column_*` reads (the last row `step` returned).
    cur: Option<usize>,
    /// Next row `step` will return.
    next: usize,
    executed: bool,
    /// The extended error code the statement's run ended with (`p->rc`;
    /// `SQLITE_OK` when it returned a row or `SQLITE_DONE`), which
    /// `sqlite3_reset` / `sqlite3_finalize` return and hand to the
    /// connection, with its message (`p->zErrMsg`).
    vrc: c_int,
    vmsg: Option<CString>,
    /// A `step` ran the statement since its last reset (`p->pc >= 0`).
    ran: bool,
    /// The run ended (`SQLITE_DONE` or an error): the next `step` resets
    /// the statement first (`VDBE_HALT_STATE`).
    halted: bool,
    /// Prepared with the legacy `sqlite3_prepare` / `sqlite3_prepare16`: a
    /// failed `step` reports `SQLITE_ERROR` (or `SQLITE_BUSY`), and the
    /// error itself is reported by `sqlite3_reset` / `sqlite3_finalize`.
    legacy: bool,
    /// Per-parameter slot metadata by SQLite numbering (index 0 = parameter 1):
    /// `Some(":name")` for a named parameter (bind routes to `params.named`),
    /// `None` for an anonymous `?` or numbered `?N` (routes to `params.positional`).
    /// Length is `sqlite3_bind_parameter_count`.
    param_names: Vec<Option<String>>,
    /// Scratch for `sqlite3_bind_parameter_name`'s returned pointer.
    param_name_scratch: Option<CString>,
    /// Scratch for `sqlite3_sql`'s returned pointer.
    sql_cstr: Option<CString>,
    /// Backing storage keeping `column_text`/`column_blob` pointers valid until the
    /// next `step`/`reset`/`finalize`, per SQLite's lifetime contract.
    text_scratch: Vec<Option<CString>>,
    blob_scratch: Vec<Option<Vec<u8>>>,
    /// Same, for `column_text16` (UTF-16, NUL-terminated).
    text16_scratch: Vec<Option<Vec<u16>>>,
    /// Backing storage for `sqlite3_column_value`: a heap `sqlite3_value` per
    /// column, owned by the statement and valid until the next
    /// `step`/`reset`/`finalize` (cleared alongside the text/blob scratch).
    value_scratch: Vec<Option<Box<sqlite3_value>>>,
    /// A `SELECT` running on the VM, stepped one row per `sqlite3_step`
    /// instead of materialising `result.rows` (`result` then only carries
    /// the column names).
    vm: Option<VmRun>,
    /// The current row of `vm` (set while `step` has returned `SQLITE_ROW`).
    vm_row: Option<Vec<Value>>,
    /// The last finished VM run, whose program the next run reuses (a
    /// prepared statement compiles once).
    vm_prev: Option<crate::connection::VmStream>,
    /// Whether the statement yields rows (`SELECT`/`PRAGMA`/…), by its
    /// leading keyword.
    row_producer: bool,
    /// Whether it is an `INSERT/UPDATE/DELETE … RETURNING` (parsed once).
    returning: bool,
    // carray / sqlite_stmt (fields appended at the end):
    /// The arrays bound with `sqlite3_carray_bind`, by parameter number,
    /// with the destructor (`xDestroy`, `pDestroy`) to call when the binding
    /// is released.
    carrays: Vec<(i64, alloc::rc::Rc<crate::CArray>, isize, *mut c_void)>,
    /// The statement's id among the connection's statements (`sqlite_stmt`).
    live_id: u64,
    /// What `sqlite3_prepare` learnt by compiling the statement (`None`:
    /// compiled when it runs).
    prep: Option<crate::connection::stmt::Prepared>,
    /// Backing storage for `sqlite3_column_decltype`'s pointers.
    decltype_scratch: Vec<Option<CString>>,
    /// The scan status of the program the last run executed
    /// (`sqlite3_stmt_scanstatus_v2`).
    scan: Option<alloc::rc::Rc<crate::vm::vdbe::scanstatus::ScanState>>,
    /// Backing storage for the `SQLITE_SCANSTAT_NAME` / `_EXPLAIN` strings.
    scan_scratch: Vec<CString>,
    /// The halt of an `INSERT` / `UPDATE` / `DELETE … RETURNING` whose rows
    /// are being handed out: it commits when stepped past the last row or
    /// reset (`sqlite3VdbeHalt`).
    halt: Option<crate::connection::PendingHalt>,
}

/// A VM program in progress for one prepared statement: the run-time state
/// (`exec`) borrows the program owned by `stream`.
struct VmRun {
    /// Declared first so it is dropped before the program it points into.
    exec: crate::vm::vdbe::exec::VdbeExec<'static>,
    stream: crate::connection::VmStream,
}

impl VmRun {
    fn new(stream: crate::connection::VmStream) -> VmRun {
        let prog: *const crate::vm::vdbe::Vdbe = alloc::rc::Rc::as_ptr(&stream.prog);
        // SAFETY: the program lives in an `Rc` allocation owned by `stream`,
        // which never moves or frees it while `stream` exists; `exec` is
        // dropped before `stream` (field order) and never handed out, so the
        // `'static` borrow cannot outlive the program.
        let exec = crate::vm::vdbe::exec::VdbeExec::new(unsafe { &*prog });
        VmRun { exec, stream }
    }
}

impl sqlite3_stmt {
    /// `sqlite3VdbeHalt` of a statement reset with its halt pending (an
    /// `INSERT … RETURNING` with rows left): it commits, and its error, if
    /// any, becomes the statement's (returned by the reset).
    fn halt_pending(&mut self) {
        let Some(h) = self.halt.take() else {
            return;
        };
        let Some(db) = (unsafe { self.db.as_mut() }) else {
            return;
        };
        let r = db.conn.write_stmt_halt(h);
        db.changes = db.conn.changes() as c_int;
        if let Err(e) = r {
            let rc = db.set_error_e(&e);
            self.vrc = if db.errcode & 0xff == rc {
                db.errcode
            } else {
                rc
            };
            self.vmsg = db.errmsg.clone();
        }
    }

    /// Stop a VM program in progress, releasing its locks.
    fn vm_end(&mut self) {
        self.vm_row = None;
        if let Some(run) = self.vm.take() {
            let VmRun { exec, mut stream } = run;
            drop(exec);
            if let Some(db) = unsafe { self.db.as_ref() } {
                db.conn.vm_stream_end(&mut stream);
            }
            self.vm_prev = Some(stream);
        }
    }

    fn reset_run(&mut self) {
        self.halt_pending();
        if let Some(db) = unsafe { self.db.as_ref() } {
            db.conn.misc.stmt_set_busy(self.live_id, false);
        }
        self.vm_end();
        self.result = None;
        self.cur = None;
        self.next = 0;
        self.executed = false;
        self.text_scratch.clear();
        self.blob_scratch.clear();
        self.text16_scratch.clear();
        self.value_scratch.clear();
    }
}

/// A pure read (`step` → `SQLITE_ROW`), dispatched by leading keyword — matching
/// how SQLite classifies at prepare time. An `INSERT/UPDATE/DELETE … RETURNING`
/// also produces rows but is handled separately (see [`has_returning`]).
fn is_row_producer(sql: &str) -> bool {
    let kw: String = sql
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .flat_map(|c| c.to_uppercase())
        .collect();
    match kw.as_str() {
        "SELECT" | "VALUES" | "PRAGMA" | "EXPLAIN" => true,
        // `WITH` prefixes a SELECT or an INSERT/UPDATE/DELETE: classify by
        // the parsed statement. One that does not parse goes down the read
        // path, which reports the same parse error.
        "WITH" => !matches!(
            crate::sql::parser::parse_one(sql),
            Ok(crate::sql::ast::Statement::Insert(_)
                | crate::sql::ast::Statement::Update(_)
                | crate::sql::ast::Statement::Delete(_))
        ),
        _ => false,
    }
}

/// True if `sql` is an `INSERT/UPDATE/DELETE` with a non-empty `RETURNING` clause.
/// Determined structurally via the engine's parser (not a text scan), so a column
/// or literal spelled "returning" is never mistaken for the clause. Anything that
/// doesn't parse as an IUD returns false (it'll route to the mutation path, which
/// reports the same parse error).
fn has_returning(sql: &str) -> bool {
    use crate::sql::ast::Statement;
    match crate::sql::parser::parse_one(sql) {
        Ok(Statement::Insert(i)) => !i.returning.is_empty(),
        Ok(Statement::Update(u)) => !u.returning.is_empty(),
        Ok(Statement::Delete(d)) => !d.returning.is_empty(),
        _ => false,
    }
}

/// The bind parameters of a statement by SQLite's numbering (index 0 =
/// parameter 1): `Some(":name")` for a named parameter, `Some("?N")` for a
/// numbered one, `None` for an anonymous `?` (or a number no parameter has);
/// the length is the parameter count. Shared with
/// [`Statement::parameter_name`](crate::Statement::parameter_name).
fn scan_params(sql: &str) -> Vec<Option<String>> {
    crate::connection::stmt::scan_parameters(sql)
}

/// The name a bound value is stored under in `Params::named`: a named
/// parameter's (`:x`, `@x`, `$x`); `None` for a `?` / `?N` slot, whose value
/// is positional.
fn named_slot(slot: &Option<String>) -> Option<&str> {
    slot.as_deref().filter(|n| !n.starts_with('?'))
}

// --- helpers ------------------------------------------------------------------

/// Borrow a C string as `&str`; empty on NULL/invalid UTF-8.
/// The bytes of a NUL-terminated C string (without the NUL), not required to be
/// UTF-8; empty for NULL.
unsafe fn cbytes<'a>(p: *const c_char) -> &'a [u8] {
    if p.is_null() {
        return &[];
    }
    unsafe { CStr::from_ptr(p) }.to_bytes()
}

unsafe fn cstr<'a>(p: *const c_char) -> &'a str {
    if p.is_null() {
        return "";
    }
    unsafe { CStr::from_ptr(p) }.to_str().unwrap_or("")
}

fn value_type(v: &Value) -> c_int {
    match v {
        Value::Null => SQLITE_NULL,
        Value::Integer(_) => SQLITE_INTEGER,
        Value::Real(_) => SQLITE_FLOAT,
        Value::Text(_) => SQLITE_TEXT,
        Value::Blob(_) => SQLITE_BLOB,
    }
}

/// SQLite's `sqlite3_column_int64` coercion.
fn value_to_i64(v: &Value) -> c_longlong {
    match v {
        Value::Null => 0,
        Value::Integer(i) => *i,
        Value::Real(f) => *f as c_longlong,
        Value::Text(s) => text_prefix_i64(s),
        Value::Blob(b) => text_prefix_i64(&String::from_utf8_lossy(b)),
    }
}

fn value_to_f64(v: &Value) -> c_double {
    match v {
        Value::Null => 0.0,
        Value::Integer(i) => *i as c_double,
        Value::Real(f) => *f,
        Value::Text(s) => s.trim().parse().unwrap_or(0.0),
        Value::Blob(b) => String::from_utf8_lossy(b).trim().parse().unwrap_or(0.0),
    }
}

/// Leading-integer parse (SQLite reads the longest numeric prefix).
fn text_prefix_i64(s: &str) -> c_longlong {
    let t = s.trim_start();
    let bytes = t.as_bytes();
    let mut i = 0;
    if i < bytes.len() && (bytes[i] == b'+' || bytes[i] == b'-') {
        i += 1;
    }
    let start_digits = i;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == start_digits {
        return 0;
    }
    t[..i].parse().unwrap_or(0)
}

/// The text SQLite's `sqlite3_column_text` yields (numeric classes stringify).
fn value_to_text(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Integer(i) => Some(i.to_string().into_bytes()),
        Value::Real(f) => Some(crate::func::ops::format_real(*f).into_bytes()),
        Value::Text(s) => Some(s.clone().into_bytes()),
        Value::Blob(b) => Some(b.clone()),
    }
}

// --- version ------------------------------------------------------------------

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_libversion() -> *const c_char {
    LIBVERSION.as_ptr()
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_libversion_number() -> c_int {
    LIBVERSION_NUMBER
}

/// The `sqlite3_sourceid()` build identifier (matches the 3.55.0 oracle).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_sourceid() -> *const c_char {
    SOURCEID.as_ptr()
}

/// Reports 1 (`sqlite3_threadsafe`) so `libsqlite3` consumers that gate on a
/// nonzero value load. Note: this shim adds no internal per-connection mutexes,
/// so — like SQLite's multi-thread mode — a single connection must not be used
/// concurrently from two threads; separate connections per thread are fine.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_threadsafe() -> c_int {
    1
}

/// Library lifecycle no-ops: the engine has no global state to set up or tear
/// down, so these succeed unconditionally (`sqlite3_initialize`,
/// `sqlite3_shutdown`, `sqlite3_os_init`, `sqlite3_os_end`).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_initialize() -> c_int {
    SQLITE_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_shutdown() -> c_int {
    SQLITE_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_os_init() -> c_int {
    SQLITE_OK
}

#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_os_end() -> c_int {
    SQLITE_OK
}

// --- open / close -------------------------------------------------------------

/// `sqlite3_open_v2` flag: open the database for reading and writing.
pub const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
/// `sqlite3_open_v2` flag: create the database file if it does not exist.
pub const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
/// `sqlite3_open_v2` flag: the filename may be a `file:` URI.
pub const SQLITE_OPEN_URI: c_int = 0x0000_0040;
/// `sqlite3_open_v2` flag: open an in-memory database.
pub const SQLITE_OPEN_MEMORY: c_int = 0x0000_0080;
/// `sqlite3_open_v2` flag: use the shared cache.
pub const SQLITE_OPEN_SHAREDCACHE: c_int = 0x0002_0000;
/// `sqlite3_open_v2` flag: use a private cache.
pub const SQLITE_OPEN_PRIVATECACHE: c_int = 0x0004_0000;
/// The `sqlite3_db_filename` buffer of an open: the file name, then each
/// URI parameter's name and value, NUL-terminated (and a final empty
/// name), as SQLite lays it out for `sqlite3_uri_parameter`. Empty for a
/// failed open (`sqlite3_db_filename` is then NULL).
fn filename_buffer(p: &crate::vfs::uri::ParsedUri) -> Vec<u8> {
    let mut b = Vec::new();
    // ("" for a temp/in-memory database; else the full path, as the VFS's
    // `xFullPathname` makes it.)
    if !p.path.is_empty() && !p.is_memory() {
        let full = std::fs::canonicalize(&p.path)
            .ok()
            .or_else(|| {
                let d = std::env::current_dir().ok()?;
                Some(d.join(&p.path))
            })
            .map_or_else(|| p.path.clone(), |f| f.to_string_lossy().into_owned());
        b.extend_from_slice(full.as_bytes());
    }
    b.push(0);
    for (k, v) in &p.params {
        for part in [k, v] {
            b.extend_from_slice(part.as_bytes());
            b.push(0);
        }
    }
    b.extend_from_slice(&[0, 0, 0]);
    b
}

/// `openDatabase`: check the flags, read the name (`sqlite3ParseUri`), and
/// open it. On failure, the result code and `sqlite3_errmsg`.
fn open_connection(
    path: Option<&str>,
    flags: c_int,
    vfs: Option<&str>,
) -> Result<(Connection, Vec<u8>), (c_int, Option<String>)> {
    use crate::vfs::OpenFlags;
    // (Exactly one of READONLY, READWRITE, READWRITE|CREATE.)
    if (1 << (flags & 7)) & 0x46 == 0 {
        return Err((SQLITE_MISUSE, None));
    }
    let mut flags = flags as u32;
    if flags & SQLITE_OPEN_PRIVATECACHE as u32 != 0 {
        flags &= !(SQLITE_OPEN_SHAREDCACHE as u32);
    }
    let p = crate::vfs::uri::parse(path.unwrap_or(":memory:"), flags, vfs)
        .map_err(|e| (e.code, Some(e.message)))?;
    let how = if flags & SQLITE_OPEN_READONLY as u32 != 0 {
        OpenFlags::READ_ONLY
    } else if flags & SQLITE_OPEN_CREATE as u32 != 0 {
        OpenFlags::READ_WRITE_CREATE
    } else {
        OpenFlags::READ_WRITE
    };
    let uri = flags & SQLITE_OPEN_URI as u32 != 0;
    let vfs = crate::vfs::std_file::StdVfs::new();
    match Connection::open_parsed_vfs(&vfs, &p, how, uri) {
        Ok(c) => Ok((c, filename_buffer(&p))),
        Err(e) => {
            let (code, msg) = open_error(&e);
            Err((code, Some(msg)))
        }
    }
}

/// The result code and `sqlite3_errmsg` of a failed `sqlite3_open_v2`: a
/// file that cannot be opened or created (a directory, a missing parent
/// directory, no permission) is `SQLITE_CANTOPEN` with
/// `sqlite3ErrStr(SQLITE_CANTOPEN)`, as SQLite reports it.
fn open_error(e: &crate::Error) -> (c_int, String) {
    match e {
        crate::Error::CantOpen(_) | crate::Error::Io(_) => {
            (SQLITE_CANTOPEN, "unable to open database file".into())
        }
        e => (extended_code(e), errmsg_of(e)),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open(filename: *const c_char, pp_db: *mut *mut sqlite3) -> c_int {
    unsafe {
        sqlite3_open_v2(
            filename,
            pp_db,
            SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE,
            core::ptr::null(),
        )
    }
}

/// `sqlite3_open_v2`: open `filename` as `flags` say — exactly one of
/// `SQLITE_OPEN_READONLY`, `SQLITE_OPEN_READWRITE` or `READWRITE|CREATE`
/// (else `SQLITE_MISUSE`), `SQLITE_OPEN_URI` for `file:` URI filenames
/// (off by default, as in SQLite), `SQLITE_OPEN_MEMORY`, and the cache
/// flags. `vfs` (NULL for the default) must name a known VFS.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open_v2(
    filename: *const c_char,
    pp_db: *mut *mut sqlite3,
    flags: c_int,
    vfs: *const c_char,
) -> c_int {
    if pp_db.is_null() {
        return SQLITE_ERROR;
    }
    let path = (!filename.is_null()).then(|| unsafe { cstr(filename) });
    let vfs = (!vfs.is_null()).then(|| unsafe { cstr(vfs) });
    let new = |conn: Connection, filename: Vec<u8>| {
        Box::new(sqlite3 {
            conn,
            errmsg: None,
            errmsg16: None,
            errcode: SQLITE_OK,
            changes: 0,
            last_insert_rowid: 0,
            error_offset: -1,
            filename,
            stmts: Vec::new(),
            dbconfig: DBCONFIG_DEFAULTS,
        })
    };
    match open_connection(path, flags, vfs) {
        Ok((conn, fname)) => {
            unsafe { *pp_db = Box::into_raw(new(conn, fname)) };
            SQLITE_OK
        }
        Err((code, msg)) => {
            // On failure SQLite still allocates a handle carrying the error
            // (with no database: no filename, not read-only nor writable).
            let conn = Connection::open_memory().expect("in-memory always opens");
            let mut db = new(conn, Vec::new());
            let msg = msg.unwrap_or_else(|| {
                unsafe { CStr::from_ptr(sqlite3_errstr(code)) }
                    .to_string_lossy()
                    .into_owned()
            });
            db.set_error(code, &msg);
            unsafe { *pp_db = Box::into_raw(db) };
            code & 0xff
        }
    }
}

/// The value of query parameter `param` of a database filename
/// `sqlite3_db_filename` returned (`sqlite3_uri_parameter`), or NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_uri_parameter(
    filename: *const c_char,
    param: *const c_char,
) -> *const c_char {
    if filename.is_null() || param.is_null() {
        return core::ptr::null();
    }
    let want = unsafe { CStr::from_ptr(param) };
    // (`uriParameter`: past the file name, name / value pairs up to an
    // empty name.)
    let mut z = unsafe { filename.add(CStr::from_ptr(filename).count_bytes() + 1) };
    loop {
        let name = unsafe { CStr::from_ptr(z) };
        if name.is_empty() {
            return core::ptr::null();
        }
        z = unsafe { z.add(name.count_bytes() + 1) };
        if name == want {
            return z;
        }
        z = unsafe { z.add(CStr::from_ptr(z).count_bytes() + 1) };
    }
}

/// The name of the `n`th query parameter of a database filename
/// (`sqlite3_uri_key`), or NULL past the last.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_uri_key(filename: *const c_char, n: c_int) -> *const c_char {
    if filename.is_null() || n < 0 {
        return core::ptr::null();
    }
    let mut z = unsafe { filename.add(CStr::from_ptr(filename).count_bytes() + 1) };
    let mut n = n;
    loop {
        let name = unsafe { CStr::from_ptr(z) };
        if name.is_empty() {
            return core::ptr::null();
        }
        if n == 0 {
            return z;
        }
        n -= 1;
        z = unsafe { z.add(name.count_bytes() + 1) };
        z = unsafe { z.add(CStr::from_ptr(z).count_bytes() + 1) };
    }
}

/// Query parameter `param` of a database filename read as a boolean
/// (`sqlite3_uri_boolean`): `default` (nonzero: true) when absent or not
/// a boolean word.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_uri_boolean(
    filename: *const c_char,
    param: *const c_char,
    default: c_int,
) -> c_int {
    let v = unsafe { sqlite3_uri_parameter(filename, param) };
    let default = default != 0;
    if v.is_null() {
        return default as c_int;
    }
    let v = unsafe { CStr::from_ptr(v) }.to_string_lossy();
    crate::vfs::uri::uri_bool(&v, default) as c_int
}

/// Query parameter `param` of a database filename read as an integer
/// (`sqlite3_uri_int64`): `default` when absent or not an integer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_uri_int64(
    filename: *const c_char,
    param: *const c_char,
    default: c_longlong,
) -> c_longlong {
    let v = unsafe { sqlite3_uri_parameter(filename, param) };
    if v.is_null() {
        return default;
    }
    let v = unsafe { CStr::from_ptr(v) }.to_string_lossy();
    // (`sqlite3DecOrHexToI64`: decimal, with an optional sign, or 0x hex.)
    let t = v.as_ref();
    let parsed = if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok().map(|u| u as i64)
    } else {
        t.parse::<i64>().ok()
    };
    parsed.unwrap_or(default)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_close(db: *mut sqlite3) -> c_int {
    if !db.is_null() {
        // Release the locks of VM programs still in progress.
        for &st in &unsafe { &*db }.stmts {
            if let Some(st) = unsafe { st.as_mut() } {
                st.vm_end();
            }
        }
        drop(unsafe { Box::from_raw(db) });
    }
    SQLITE_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_close_v2(db: *mut sqlite3) -> c_int {
    unsafe { sqlite3_close(db) }
}

// --- error / status -----------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errmsg(db: *mut sqlite3) -> *const c_char {
    if db.is_null() {
        return c"out of memory".as_ptr();
    }
    let db = unsafe { &*db };
    // The message of the last error while there is one (`db->pErr`), else
    // the result code's own text (`another row available`, ...).
    match &db.errmsg {
        Some(m) if db.errcode != SQLITE_OK => m.as_ptr(),
        _ => sqlite3_errstr(db.errcode),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errcode(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return SQLITE_ERROR;
    }
    unsafe { &*db }.errcode & 0xff
}

/// The byte offset of the most recent error's offending token within the SQL, or
/// -1 when the error had no location (or there was no error) — mirrors SQLite's
/// `sqlite3_error_offset` (available for a syntax error via [`crate::Error::parse_offset`]).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_error_offset(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return -1;
    }
    unsafe { &*db }.error_offset
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_changes(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return 0;
    }
    unsafe { &*db }.changes
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_last_insert_rowid(db: *mut sqlite3) -> c_longlong {
    if db.is_null() {
        return 0;
    }
    unsafe { &*db }.last_insert_rowid
}

/// Override the value `sqlite3_last_insert_rowid` returns (SQLite's
/// `sqlite3_set_last_insert_rowid`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_set_last_insert_rowid(db: *mut sqlite3, rowid: c_longlong) {
    if let Some(db) = unsafe { db.as_mut() } {
        db.last_insert_rowid = rowid;
    }
}

/// 64-bit form of [`sqlite3_changes`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_changes64(db: *mut sqlite3) -> c_longlong {
    if db.is_null() {
        return 0;
    }
    unsafe { &*db }.changes as c_longlong
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_total_changes(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return 0;
    }
    unsafe { &*db }.conn.total_changes() as c_int
}

/// 64-bit form of [`sqlite3_total_changes`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_total_changes64(db: *mut sqlite3) -> c_longlong {
    if db.is_null() {
        return 0;
    }
    unsafe { &*db }.conn.total_changes() as c_longlong
}

/// 1 in autocommit mode, 0 inside an explicit `BEGIN`…`COMMIT` transaction.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_get_autocommit(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return 1;
    }
    unsafe { &*db }.conn.is_autocommit() as c_int
}

/// The extended result code of the most recent error (see [`extended_code`]).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_extended_errcode(db: *mut sqlite3) -> c_int {
    if db.is_null() {
        return SQLITE_ERROR;
    }
    unsafe { &*db }.errcode
}

/// `sqlite3_busy_timeout`: wait up to `ms` milliseconds for a lock held by
/// another connection or process (`PRAGMA busy_timeout`; `ms <= 0` clears it).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_busy_timeout(db: *mut sqlite3, ms: c_int) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    let db = unsafe { &mut *db };
    match db
        .conn
        .execute(&format!("PRAGMA busy_timeout={}", ms.max(0)))
    {
        Ok(_) => SQLITE_OK,
        Err(_) => SQLITE_ERROR,
    }
}

/// No-op: this shim runs statements to completion synchronously, so there is no
/// in-flight step to interrupt.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_interrupt(_db: *mut sqlite3) {}

/// English text for a result code, primary or extended (`sqlite3ErrStr`).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_errstr(rc: c_int) -> *const c_char {
    let s: &CStr = match rc {
        SQLITE_ABORT_ROLLBACK => c"abort due to ROLLBACK",
        SQLITE_ROW => c"another row available",
        SQLITE_DONE => c"no more rows available",
        _ => match rc & 0xff {
            SQLITE_OK => c"not an error",
            SQLITE_ERROR => c"SQL logic error",
            SQLITE_INTERNAL => c"unknown error",
            SQLITE_PERM => c"access permission denied",
            SQLITE_ABORT => c"query aborted",
            SQLITE_BUSY => c"database is locked",
            SQLITE_LOCKED => c"database table is locked",
            SQLITE_NOMEM => c"out of memory",
            SQLITE_READONLY => c"attempt to write a readonly database",
            SQLITE_INTERRUPT => c"interrupted",
            SQLITE_IOERR => c"disk I/O error",
            SQLITE_CORRUPT => c"database disk image is malformed",
            SQLITE_NOTFOUND => c"unknown operation",
            SQLITE_FULL => c"database or disk is full",
            SQLITE_CANTOPEN => c"unable to open database file",
            SQLITE_PROTOCOL => c"locking protocol",
            SQLITE_SCHEMA => c"database schema has changed",
            SQLITE_TOOBIG => c"string or blob too big",
            SQLITE_CONSTRAINT => c"constraint failed",
            SQLITE_MISMATCH => c"datatype mismatch",
            SQLITE_MISUSE => c"bad parameter or other API misuse",
            SQLITE_NOLFS => c"large file support is disabled",
            SQLITE_AUTH => c"authorization denied",
            SQLITE_RANGE => c"column index out of range",
            SQLITE_NOTADB => c"file is not a database",
            SQLITE_NOTICE => c"notification message",
            SQLITE_WARNING => c"warning message",
            _ => c"unknown error",
        },
    };
    s.as_ptr()
}

// --- exec ---------------------------------------------------------------------

type ExecCallback =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int>;

/// `sqlite3_exec`: prepare, step and finalize each statement of `sql` in
/// turn, as SQLite does, handing each row to `callback`. Any statement
/// `sqlite3_prepare_v2` runs runs here (a row-returning `PRAGMA
/// journal_mode = WAL` included); a callback that returns non-zero stops it
/// with `SQLITE_ABORT`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_exec(
    db: *mut sqlite3,
    sql: *const c_char,
    callback: ExecCallback,
    arg: *mut c_void,
    errmsg: *mut *mut c_char,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    let mut z: *const c_char = if sql.is_null() { c"".as_ptr() } else { sql };
    unsafe { &mut *db }.clear_error();
    let mut rc = SQLITE_OK;
    let mut stmt: *mut sqlite3_stmt = core::ptr::null_mut();
    'statements: while rc == SQLITE_OK && unsafe { *z } != 0 {
        let mut left: *const c_char = core::ptr::null();
        rc = unsafe { sqlite3_prepare_v2(db, z, -1, &mut stmt, &mut left) };
        if rc != SQLITE_OK {
            break;
        }
        if stmt.is_null() {
            // (A comment or white space.)
            z = left;
            continue;
        }
        let mut names: Option<Vec<CString>> = None;
        loop {
            rc = unsafe { sqlite3_step(stmt) };
            if let Some(cb) = callback
                && rc == SQLITE_ROW
            {
                let n = unsafe { sqlite3_column_count(stmt) };
                let names = names.get_or_insert_with(|| {
                    (0..n)
                        .map(|i| {
                            let p = unsafe { sqlite3_column_name(stmt, i) };
                            if p.is_null() {
                                CString::default()
                            } else {
                                CString::from(unsafe { CStr::from_ptr(p) })
                            }
                        })
                        .collect()
                });
                let mut name_ptrs: Vec<*mut c_char> =
                    names.iter().map(|c| c.as_ptr() as *mut c_char).collect();
                let mut cells: Vec<*mut c_char> = (0..n)
                    .map(|i| unsafe { sqlite3_column_text(stmt, i) } as *mut c_char)
                    .collect();
                let stop = unsafe { cb(arg, n, cells.as_mut_ptr(), name_ptrs.as_mut_ptr()) };
                if stop != 0 {
                    // The callback asked to stop: SQLITE_ABORT.
                    unsafe { sqlite3_finalize(stmt) };
                    stmt = core::ptr::null_mut();
                    rc = SQLITE_ABORT;
                    let d = unsafe { &mut *db };
                    d.errcode = SQLITE_ABORT;
                    d.errmsg = None;
                    d.error_offset = -1;
                    break 'statements;
                }
            }
            if rc != SQLITE_ROW {
                rc = unsafe { sqlite3_finalize(stmt) };
                stmt = core::ptr::null_mut();
                z = left;
                while matches!(
                    unsafe { *z } as u8,
                    b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r'
                ) {
                    z = unsafe { z.add(1) };
                }
                break;
            }
        }
    }
    if !stmt.is_null() {
        unsafe { sqlite3_finalize(stmt) };
    }
    if !errmsg.is_null() {
        if rc != SQLITE_OK {
            let m = unsafe { CStr::from_ptr(sqlite3_errmsg(db)) };
            unsafe { *errmsg = heap_cstr(m.to_bytes()) };
        } else {
            unsafe { *errmsg = core::ptr::null_mut() };
        }
    }
    rc
}

/// Write an owned copy of `msg` into `*errmsg` (freed by `sqlite3_free`).
unsafe fn write_errmsg(errmsg: *mut *mut c_char, msg: &str) {
    if errmsg.is_null() {
        return;
    }
    let msg = msg.split('\0').next().unwrap_or("");
    unsafe { *errmsg = heap_cstr(msg.as_bytes()) };
}

// --- prepare / step / finalize ------------------------------------------------

/// The legacy `sqlite3_prepare` (v1): like `sqlite3_prepare_v2`, except that
/// a failed `step` reports `SQLITE_ERROR` (or `SQLITE_BUSY`) and leaves the
/// error to `sqlite3_reset` / `sqlite3_finalize`. (A v1 statement does not
/// auto-reprepare on a schema change either; this shim never exposes a stale
/// prepared plan.)
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare(
    db: *mut sqlite3,
    sql: *const c_char,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    let rc = unsafe { sqlite3_prepare_v2(db, sql, n_byte, pp_stmt, pz_tail) };
    unsafe { mark_legacy(pp_stmt) };
    rc
}

/// A statement of the legacy `sqlite3_prepare` / `sqlite3_prepare16`: its
/// failed `step` reports `SQLITE_ERROR`, the error itself coming from the
/// reset or finalize.
unsafe fn mark_legacy(pp_stmt: *mut *mut sqlite3_stmt) {
    if !pp_stmt.is_null()
        && let Some(st) = unsafe { (*pp_stmt).as_mut() }
    {
        st.legacy = true;
    }
}

/// Like `sqlite3_prepare_v2` with a `prepFlags` argument; the flags (persistent,
/// no-vtab, normalize) don't affect this shim's materialized model, so it simply
/// delegates.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare_v3(
    db: *mut sqlite3,
    sql: *const c_char,
    n_byte: c_int,
    _prep_flags: core::ffi::c_uint,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    unsafe { sqlite3_prepare_v2(db, sql, n_byte, pp_stmt, pz_tail) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare_v2(
    db: *mut sqlite3,
    sql: *const c_char,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_char,
) -> c_int {
    if db.is_null() || pp_stmt.is_null() {
        return SQLITE_ERROR;
    }
    unsafe { *pp_stmt = core::ptr::null_mut() };
    let db_ref = unsafe { &mut *db };
    db_ref.clear_error();

    // Honour an explicit byte length; otherwise NUL-terminated. The SQL is a
    // byte string: non-UTF-8 bytes (legal inside literals, identifiers and
    // comments) are carried through via the shadow text + raw bytes pair.
    let full = unsafe { cbytes(sql) };
    let bytes = if n_byte < 0 {
        full
    } else {
        let n = (n_byte as usize).min(full.len());
        &full[..n]
    };
    let shadow = crate::sql::token::utf8_shadow(bytes);
    let text = shadow.as_str();

    // SQLite compiles ONE statement and points pz_tail at the rest.
    let (head, tail_off) = first_statement(text);
    let raw = (shadow.as_bytes() != bytes)
        .then(|| bytes[..head.len()].to_vec())
        .filter(|r| core::str::from_utf8(r).is_err());
    if !pz_tail.is_null() {
        // Point into the caller's buffer at the tail offset.
        unsafe { *pz_tail = sql.add(tail_off) };
    }
    let body = strip_ws_comments(head);
    if body.trim().is_empty() || body.trim_end() == ";" {
        // Empty statement (white space, comments, a lone `;`): a NULL stmt
        // with SQLITE_OK, like SQLite.
        return SQLITE_OK;
    }

    let stmt = Box::new(sqlite3_stmt {
        db,
        param_names: scan_params(head),
        sql: head.to_string(),
        raw,
        params: Params::default(),
        result: None,
        cur: None,
        next: 0,
        executed: false,
        vrc: SQLITE_OK,
        vmsg: None,
        ran: false,
        halted: false,
        legacy: false,
        param_name_scratch: None,
        sql_cstr: None,
        text_scratch: Vec::new(),
        blob_scratch: Vec::new(),
        text16_scratch: Vec::new(),
        value_scratch: Vec::new(),
        vm: None,
        vm_row: None,
        vm_prev: None,
        row_producer: is_row_producer(head),
        returning: !is_row_producer(head) && has_returning(head),
        carrays: Vec::new(),
        live_id: db_ref.conn.misc.stmt_add(head.trim_start(), false),
        prep: None,
        decltype_scratch: Vec::new(),
        scan: None,
        scan_scratch: Vec::new(),
        halt: None,
    });
    let mut stmt = stmt;
    // `sqlite3_prepare` compiles the statement: its compile errors fail
    // the prepare, the authorizer and the collation-needed callback run
    // now, and its columns are known.
    if stmt.raw.is_none() {
        match db_ref.conn.prepare_compile(head) {
            Ok(p) => stmt.prep = p,
            Err(e) => {
                db_ref.conn.misc.stmt_remove(stmt.live_id);
                return db_ref.set_error_e(&e);
            }
        }
    }
    let raw = Box::into_raw(stmt);
    // Track the live statement for `sqlite3_next_stmt`.
    db_ref.stmts.push(raw);
    unsafe { *pp_stmt = raw };
    SQLITE_OK
}

/// Run the statement if it hasn't run yet. A row-producer populates `result`
/// (so column metadata is available before the first `step`, like SQLite); a
/// mutation executes and records `changes`/`last_insert_rowid`. Idempotent.
fn ensure_executed(stmt: &mut sqlite3_stmt) -> c_int {
    if stmt.executed {
        return SQLITE_OK;
    }
    let db = unsafe { &mut *stmt.db };
    db.conn.misc.stmt_set_busy(stmt.live_id, true);
    let saved = carray_enter(stmt);
    prepared_enter(stmt);
    db.conn.clear_last_scan_status();
    let rc = ensure_executed_inner(stmt);
    // The program that ran: the VM stream's, or whichever the connection ran.
    let scan = match &stmt.vm {
        Some(run) => run.stream.prog.scan.clone(),
        None => db.conn.misc.last_scan.borrow().clone(),
    };
    if scan.is_some() {
        stmt.scan = scan;
    }
    prepared_leave(stmt);
    carray_leave(stmt, saved);
    rc
}

/// The run of a statement starts: one `sqlite3_prepare` compiled runs
/// with the authorizer answers it got then, unless it has expired since
/// (it is prepared again then, its previous program dropped).
fn prepared_enter(stmt: &mut sqlite3_stmt) {
    let db = unsafe { &*stmt.db };
    if let Some(p) = stmt.prep.as_mut()
        && db.conn.prepared_enter(p, &stmt.sql)
    {
        stmt.vm_prev = None;
    }
}

/// The end of [`prepared_enter`].
fn prepared_leave(stmt: &mut sqlite3_stmt) {
    let db = unsafe { &*stmt.db };
    if let Some(p) = stmt.prep.as_mut() {
        db.conn.prepared_leave(p);
    }
}

/// Run the engine for `stmt` with its `carray` bindings, as this C API
/// statement (`sqlite_stmt` lists it once): returns the connection's own
/// bindings, for [`carray_leave`].
fn carray_enter(stmt: &sqlite3_stmt) -> Vec<(i64, alloc::rc::Rc<crate::CArray>)> {
    let db = unsafe { &*stmt.db };
    let m = &db.conn.misc;
    m.external.set(m.external.get() + 1);
    let mine = stmt
        .carrays
        .iter()
        .map(|(v, a, _, _)| (*v, alloc::rc::Rc::clone(a)))
        .collect();
    core::mem::replace(&mut *m.carrays.borrow_mut(), mine)
}

/// The end of [`carray_enter`].
fn carray_leave(stmt: &sqlite3_stmt, saved: Vec<(i64, alloc::rc::Rc<crate::CArray>)>) {
    let db = unsafe { &*stmt.db };
    let m = &db.conn.misc;
    m.external.set(m.external.get() - 1);
    *m.carrays.borrow_mut() = saved;
}

/// The error of a SELECT whose virtual table writes, to be run again on the
/// write path ([`VTAB_SELECT_WRITES`](crate::vm::codegen::vtab::VTAB_SELECT_WRITES)).
fn is_select_writes(e: &crate::Error) -> bool {
    matches!(e, crate::Error::Unsupported(m) if *m == crate::vm::codegen::vtab::VTAB_SELECT_WRITES)
}

fn ensure_executed_inner(stmt: &mut sqlite3_stmt) -> c_int {
    stmt.executed = true;
    let db = unsafe { &mut *stmt.db };
    if stmt.row_producer {
        // A SELECT the VM runs is stepped one row at a time.
        if stmt.raw.is_none() {
            match db
                .conn
                .vm_stream_start(&stmt.sql, &stmt.params, stmt.vm_prev.as_ref())
            {
                Some(Ok(stream)) => {
                    stmt.result = Some(QueryResult {
                        columns: stream.prog.a_col_name.clone(),
                        rows: Vec::new(),
                    });
                    stmt.vm = Some(VmRun::new(stream));
                    return SQLITE_OK;
                }
                Some(Err(e)) if !is_select_writes(&e) => return db.set_error_e(&e),
                Some(Err(_)) | None => {}
            }
        }
        // Pure read: SELECT/WITH/VALUES/PRAGMA/EXPLAIN.
        let mut r = match &stmt.raw {
            Some(raw) => db.conn.query_params_bytes(raw, &stmt.params),
            None => db.conn.query_params(&stmt.sql, &stmt.params),
        };
        // A SELECT whose virtual table writes (FTS3 `optimize()`): run it
        // on the write path.
        if r.as_ref().is_err_and(is_select_writes) {
            r = match &stmt.raw {
                Some(raw) => db.conn.execute_returning_bytes(raw, &stmt.params),
                None => db.conn.execute_returning(&stmt.sql, &stmt.params),
            };
        }
        // A PRAGMA that writes or changes the connection (`journal_mode =
        // OFF`, `foreign_keys = ON`, …): run it on the write path, keeping
        // its rows.
        if stmt.raw.is_none()
            && matches!(&r, Err(crate::Error::Unsupported(m)) if m.starts_with("PRAGMA modifies"))
        {
            r = db.conn.execute_pragma(&stmt.sql, &stmt.params);
        }
        match r {
            Ok(qr) => {
                stmt.result = Some(qr);
                SQLITE_OK
            }
            Err(e) => db.set_error_e(&e),
        }
    } else if stmt.returning {
        // INSERT/UPDATE/DELETE … RETURNING: a mutation that also yields rows,
        // handed out before the statement halts (commits), as SQLite does.
        let r = match &stmt.raw {
            Some(raw) => db
                .conn
                .execute_returning_bytes(raw, &stmt.params)
                .map(|qr| (qr, None)),
            None => db.conn.execute_returning_deferred(&stmt.sql, &stmt.params),
        };
        match r {
            Ok((qr, halt)) => {
                if halt.is_none() {
                    db.changes = db.conn.changes() as c_int;
                }
                db.last_insert_rowid = db.conn.last_insert_rowid();
                stmt.halt = halt;
                stmt.result = Some(qr);
                SQLITE_OK
            }
            Err(e) => {
                // `sqlite3VdbeSetChanges` of the failed statement (0, or
                // what an `OR FAIL` one changed).
                db.changes = db.conn.changes() as c_int;
                db.set_error_e(&e)
            }
        }
    } else {
        // Plain mutation/DDL.
        let r = match &stmt.raw {
            Some(raw) => db.conn.execute_params_bytes(raw, &stmt.params),
            None => db.conn.execute_params(&stmt.sql, &stmt.params),
        };
        match r {
            Ok(_) => {
                // (A statement that is not INSERT / UPDATE / DELETE leaves
                // the count alone.)
                db.changes = db.conn.changes() as c_int;
                db.last_insert_rowid = db.conn.last_insert_rowid();
                SQLITE_OK
            }
            Err(e) => {
                // `sqlite3VdbeSetChanges` of the failed statement (0, or
                // what an `OR FAIL` one changed).
                db.changes = db.conn.changes() as c_int;
                db.set_error_e(&e)
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_step(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        // (`vdbeSafetyNotNull`.)
        return SQLITE_MISUSE;
    }
    let st = unsafe { &mut *stmt };
    // A statement whose run ended is reset first (SQLite's automatic reset
    // of a halted statement), handing its error to the connection.
    if st.halted {
        stmt_reset(st);
    }
    st.ran = true;
    let Some(db) = (unsafe { st.db.as_mut() }) else {
        return SQLITE_MISUSE;
    };
    // (The connection's message as it stood: a legacy statement's failed
    // step leaves it alone.)
    let prev_msg = if st.legacy { db.errmsg.clone() } else { None };
    let rc = unsafe { step_inner(stmt) };
    let st = unsafe { &mut *stmt };
    let db = unsafe { &mut *st.db };
    match rc {
        SQLITE_ROW => db.errcode = SQLITE_ROW,
        SQLITE_DONE => {
            db.errcode = SQLITE_DONE;
            st.halted = true;
        }
        _ => {
            // `p->rc`, with the message, kept for reset / finalize. The
            // engine recorded both on the connection (`sqlite3VdbeTransferError`
            // of a `sqlite3_prepare_v2` statement).
            st.halted = true;
            st.vrc = if db.errcode & 0xff == rc {
                db.errcode
            } else {
                rc
            };
            st.vmsg = db.errmsg.clone();
            if st.legacy {
                let code = if rc == SQLITE_BUSY {
                    SQLITE_BUSY
                } else {
                    SQLITE_ERROR
                };
                db.errcode = code;
                db.errmsg = prev_msg;
                db.error_offset = -1;
                return code;
            }
        }
    }
    rc
}

/// `sqlite3VdbeReset` of a statement: end its run, hand its error (or
/// success) to the connection if it ran, and return that error's primary
/// code.
fn stmt_reset(st: &mut sqlite3_stmt) -> c_int {
    st.reset_run();
    st.halted = false;
    let rc = core::mem::replace(&mut st.vrc, SQLITE_OK);
    let msg = st.vmsg.take();
    if core::mem::replace(&mut st.ran, false)
        && let Some(db) = unsafe { st.db.as_mut() }
    {
        db.errcode = rc;
        db.errmsg = msg;
        db.error_offset = -1;
    }
    rc & 0xff
}

/// [`sqlite3_step`] proper.
unsafe fn step_inner(stmt: *mut sqlite3_stmt) -> c_int {
    let stmt = unsafe { &mut *stmt };
    let rc = ensure_executed(stmt);
    if rc != SQLITE_OK {
        // A statement that failed has halted: it no longer counts as
        // running (`db->nVdbeActive`, `sqlite3_stmt_busy`), and the next
        // `step` runs it again (SQLite's automatic reset of a halted
        // statement — an autocommit write whose commit was BUSY, rolled
        // back, is retried whole; a BUSY COMMIT commits).
        unsafe { &*stmt.db }
            .conn
            .misc
            .stmt_set_busy(stmt.live_id, false);
        stmt.executed = false;
        return rc;
    }
    if let Some(run) = stmt.vm.as_mut() {
        // Invalidate the previous row's text/blob/value scratch.
        stmt.text_scratch.clear();
        stmt.blob_scratch.clear();
        stmt.text16_scratch.clear();
        stmt.value_scratch.clear();
        let db = unsafe { &mut *stmt.db };
        let saved = {
            let m = &db.conn.misc;
            m.external.set(m.external.get() + 1);
            let mine = stmt
                .carrays
                .iter()
                .map(|(v, a, _, _)| (*v, alloc::rc::Rc::clone(a)))
                .collect();
            core::mem::replace(&mut *m.carrays.borrow_mut(), mine)
        };
        let first = stmt.vm_row.is_none();
        let r = db.conn.vm_stream_step(&mut run.stream, &mut run.exec);
        {
            let m = &db.conn.misc;
            m.external.set(m.external.get() - 1);
            *m.carrays.borrow_mut() = saved;
        }
        // A SELECT whose virtual table writes (FTS3 `optimize()`), before
        // its first row: run it again on the write path, rows materialized.
        if first && r.as_ref().is_err_and(is_select_writes) {
            stmt.vm_end();
            let saved = carray_enter(stmt);
            prepared_enter(stmt);
            let r = match &stmt.raw {
                Some(raw) => db.conn.execute_returning_bytes(raw, &stmt.params),
                None => db.conn.execute_returning(&stmt.sql, &stmt.params),
            };
            prepared_leave(stmt);
            carray_leave(stmt, saved);
            match r {
                Ok(qr) => {
                    stmt.result = Some(qr);
                    stmt.next = 0;
                }
                Err(e) => {
                    stmt.cur = None;
                    db.conn.misc.stmt_set_busy(stmt.live_id, false);
                    return db.set_error_e(&e);
                }
            }
        } else {
            return match r {
                Ok(crate::vm::vdbe::exec::StepResult::Row) => {
                    let row = stmt.vm_row.get_or_insert_with(Vec::new);
                    row.clear();
                    row.extend(
                        run.exec
                            .result_row()
                            .iter()
                            .map(crate::connection::mem_to_value),
                    );
                    stmt.cur = Some(0);
                    SQLITE_ROW
                }
                Ok(crate::vm::vdbe::exec::StepResult::Done) => {
                    db.conn.misc.stmt_set_busy(stmt.live_id, false);
                    stmt.vm_end();
                    stmt.cur = None;
                    // The next `step` re-runs the statement (SQLite's automatic
                    // reset of a finished statement).
                    stmt.executed = false;
                    SQLITE_DONE
                }
                Err(e) => {
                    db.conn.misc.stmt_set_busy(stmt.live_id, false);
                    stmt.vm_end();
                    stmt.cur = None;
                    // (Halted: the next `step` runs it again.)
                    stmt.executed = false;
                    db.set_error_e(&e)
                }
            };
        }
    }
    // The first step of an EXPLAIN of a statement that writes: it runs
    // (as a writer) until it halts.
    if stmt.next == 0
        && stmt.halt.is_none()
        && stmt.result.is_some()
        && crate::connection::stmt::is_explain(&stmt.sql)
        && let Some(db) = unsafe { stmt.db.as_ref() }
        && let Some(dml) = db.conn.explain_writes(&stmt.sql)
    {
        stmt.halt = Some(db.conn.explain_halt_begin(dml));
    }
    match &stmt.result {
        // Row-producer: walk the materialized rows.
        Some(qr) if stmt.next < qr.rows.len() => {
            stmt.cur = Some(stmt.next);
            stmt.next += 1;
            // Invalidate the previous row's text/blob/value scratch.
            stmt.text_scratch.clear();
            stmt.blob_scratch.clear();
            stmt.value_scratch.clear();
            SQLITE_ROW
        }
        // Exhausted row-producer, or a mutation (result stays None) — done.
        _ => {
            // The halt of an INSERT / UPDATE / DELETE … RETURNING: it
            // commits now.
            let halted = match (stmt.halt.take(), unsafe { stmt.db.as_mut() }) {
                (Some(h), Some(db)) => {
                    let r = db.conn.write_stmt_halt(h);
                    db.changes = db.conn.changes() as c_int;
                    r.map_err(|e| db.set_error_e(&e))
                }
                _ => Ok(()),
            };
            if let Some(db) = unsafe { stmt.db.as_ref() } {
                db.conn.misc.stmt_set_busy(stmt.live_id, false);
            }
            match halted {
                Ok(()) => SQLITE_DONE,
                Err(rc) => {
                    stmt.cur = None;
                    rc
                }
            }
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_reset(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return SQLITE_OK;
    }
    // (Like `sqlite3_reset`: the error of the most recent step, if any.)
    stmt_reset(unsafe { &mut *stmt })
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_clear_bindings(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    unsafe { &mut *stmt }.params = Params::default();
    carray_release(unsafe { &mut *stmt }, None);
    SQLITE_OK
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_finalize(stmt: *mut sqlite3_stmt) -> c_int {
    let mut rc = SQLITE_OK;
    if !stmt.is_null() {
        // `sqlite3VdbeFinalize`: the reset's error is the finalize's.
        rc = stmt_reset(unsafe { &mut *stmt });
        // De-register from the owning connection's live-statement list first, so a
        // later `sqlite3_next_stmt` never hands back this dangling pointer.
        let db = unsafe { &*stmt }.db;
        if let Some(db) = unsafe { db.as_mut() } {
            db.stmts.retain(|&p| p != stmt);
            db.conn.misc.stmt_remove(unsafe { &*stmt }.live_id);
        }
        unsafe { &mut *stmt }.vm_end();
        carray_release(unsafe { &mut *stmt }, None);
        drop(unsafe { Box::from_raw(stmt) });
    }
    rc
}

/// The connection that prepared this statement (`sqlite3_db_handle`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_handle(stmt: *mut sqlite3_stmt) -> *mut sqlite3 {
    if stmt.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { &*stmt }.db
}

/// The original SQL text of the prepared statement (`sqlite3_sql`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_sql(stmt: *mut sqlite3_stmt) -> *const c_char {
    if stmt.is_null() {
        return core::ptr::null();
    }
    let stmt = unsafe { &mut *stmt };
    let c = match &stmt.raw {
        Some(raw) => CString::new(raw.clone()),
        None => CString::new(stmt.sql.as_str()),
    }
    .unwrap_or_default();
    let p = c.as_ptr();
    stmt.sql_cstr = Some(c);
    p
}

// --- bind ---------------------------------------------------------------------

/// Bind parameter `idx` (1-based). Routes to `params.named` when that slot is a
/// named parameter (`:x`/`@x`/`$x`), else to `params.positional`. Out-of-range
/// against the statement's known parameter count yields `SQLITE_RANGE`.
fn bind_at(stmt: &mut sqlite3_stmt, idx: c_int, v: Value) -> c_int {
    // `vdbeUnbind`: a statement that ran since its last reset cannot be
    // bound (SQLITE_MISUSE); the outcome is the connection's error.
    let rc = if stmt.ran {
        SQLITE_MISUSE
    } else if idx < 1 || idx as usize > stmt.param_names.len() {
        SQLITE_RANGE
    } else {
        SQLITE_OK
    };
    if let Some(db) = unsafe { stmt.db.as_mut() } {
        db.errcode = rc;
        if rc != SQLITE_OK {
            db.errmsg = None;
            db.error_offset = -1;
        }
    }
    if rc != SQLITE_OK {
        return rc;
    }
    // Column metadata (`sqlite3_column_count` before the first `step`) may
    // have started the query already: rebinding before any row was stepped
    // restarts it with the new values, as if it had not run.
    if stmt.executed && stmt.cur.is_none() && stmt.next == 0 && stmt.row_producer {
        stmt.reset_run();
    }
    carray_release(stmt, Some(i64::from(idx)));
    let i = (idx - 1) as usize;
    match named_slot(&stmt.param_names[i]) {
        Some(name) => {
            let name = String::from(name);
            match stmt.params.named.iter_mut().find(|(k, _)| *k == name) {
                Some(slot) => slot.1 = v,
                None => stmt.params.named.push((name, v)),
            }
        }
        None => {
            if stmt.params.positional.len() <= i {
                stmt.params.positional.resize(i + 1, Value::Null);
            }
            stmt.params.positional[i] = v;
        }
    }
    SQLITE_OK
}

// --- carray ---------------------------------------------------------------------

/// `SQLITE_CARRAY_INT32` … `SQLITE_CARRAY_BLOB`.
const SQLITE_CARRAY_INT32: c_int = 0;
const SQLITE_CARRAY_INT64: c_int = 1;
const SQLITE_CARRAY_DOUBLE: c_int = 2;
const SQLITE_CARRAY_TEXT: c_int = 3;
const SQLITE_CARRAY_BLOB: c_int = 4;

/// `struct iovec`.
#[repr(C)]
struct IoVec {
    iov_base: *const c_void,
    iov_len: usize,
}

/// Call a C destructor unless it is `SQLITE_STATIC` (0) or
/// `SQLITE_TRANSIENT` (-1).
fn call_destructor(x_destroy: isize, p: *mut c_void) {
    if x_destroy == 0 || x_destroy == -1 {
        return;
    }
    // SAFETY: any other value is the address of a `void(*)(void*)`
    // destructor the caller passed to sqlite3_carray_bind.
    let f: unsafe extern "C" fn(*mut c_void) = unsafe { core::mem::transmute(x_destroy) };
    unsafe { f(p) };
}

/// Release the carray bindings of parameter `idx` (all with `None`),
/// calling their destructors (`carrayBindDel`).
fn carray_release(stmt: &mut sqlite3_stmt, idx: Option<i64>) {
    let mut kept = Vec::new();
    for b in core::mem::take(&mut stmt.carrays) {
        if idx.is_none_or(|i| i == b.0) {
            call_destructor(b.2, b.3);
        } else {
            kept.push(b);
        }
    }
    stmt.carrays = kept;
}

/// `sqlite3_carray_bind_v2`: bind the array `a_data` of `n_data` elements
/// of type `m_flags` (`SQLITE_CARRAY_*`) to parameter `idx` for the
/// one-argument `carray(?)`. The elements are copied when bound;
/// `x_destroy(p_destroy)` runs when the binding is released (rebinding the
/// parameter, `sqlite3_clear_bindings`, `sqlite3_finalize`), unless it is
/// `SQLITE_STATIC` / `SQLITE_TRANSIENT`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_carray_bind_v2(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    a_data: *mut c_void,
    n_data: c_int,
    m_flags: c_int,
    x_destroy: isize,
    p_destroy: *mut c_void,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    if !(SQLITE_CARRAY_INT32..=SQLITE_CARRAY_BLOB).contains(&m_flags) {
        call_destructor(x_destroy, p_destroy);
        return SQLITE_ERROR;
    }
    let n = n_data.max(0) as usize;
    let ptr = a_data as *const u8;
    // SAFETY (each arm): the caller passes `n_data` elements of the
    // `m_flags` type at `a_data` (NULL only with no element).
    let arr = if n == 0 || ptr.is_null() {
        match m_flags {
            SQLITE_CARRAY_INT32 => crate::CArray::Int32(Vec::new()),
            SQLITE_CARRAY_INT64 => crate::CArray::Int64(Vec::new()),
            SQLITE_CARRAY_DOUBLE => crate::CArray::Double(Vec::new()),
            SQLITE_CARRAY_TEXT => crate::CArray::Text(Vec::new()),
            _ => crate::CArray::Blob(Vec::new()),
        }
    } else {
        match m_flags {
            SQLITE_CARRAY_INT32 => crate::CArray::Int32(
                unsafe { core::slice::from_raw_parts(ptr as *const i32, n) }.to_vec(),
            ),
            SQLITE_CARRAY_INT64 => crate::CArray::Int64(
                unsafe { core::slice::from_raw_parts(ptr as *const i64, n) }.to_vec(),
            ),
            SQLITE_CARRAY_DOUBLE => crate::CArray::Double(
                unsafe { core::slice::from_raw_parts(ptr as *const f64, n) }.to_vec(),
            ),
            SQLITE_CARRAY_TEXT => crate::CArray::Text(
                unsafe { core::slice::from_raw_parts(ptr as *const *const c_char, n) }
                    .iter()
                    .map(|&z| {
                        (!z.is_null()).then(|| {
                            String::from_utf8_lossy(unsafe { CStr::from_ptr(z) }.to_bytes())
                                .into_owned()
                        })
                    })
                    .collect(),
            ),
            _ => crate::CArray::Blob(
                unsafe { core::slice::from_raw_parts(ptr as *const IoVec, n) }
                    .iter()
                    .map(|v| {
                        (!v.iov_base.is_null()).then(|| {
                            unsafe {
                                core::slice::from_raw_parts(v.iov_base as *const u8, v.iov_len)
                            }
                            .to_vec()
                        })
                    })
                    .collect(),
            ),
        }
    };
    let stmt = unsafe { &mut *stmt };
    if idx < 1 || idx as usize > stmt.param_names.len() {
        call_destructor(x_destroy, p_destroy);
        return SQLITE_RANGE;
    }
    // sqlite3_bind_pointer: the parameter's value is the (NULL) pointer.
    let rc = bind_at(stmt, idx, Value::Null);
    if rc != SQLITE_OK {
        call_destructor(x_destroy, p_destroy);
        return rc;
    }
    stmt.carrays.push((
        i64::from(idx),
        alloc::rc::Rc::new(arr),
        x_destroy,
        p_destroy,
    ));
    SQLITE_OK
}

/// `sqlite3_carray_bind`: [`sqlite3_carray_bind_v2`] with `pDestroy` the
/// array itself.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_carray_bind(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    a_data: *mut c_void,
    n_data: c_int,
    m_flags: c_int,
    x_destroy: isize,
) -> c_int {
    unsafe { sqlite3_carray_bind_v2(stmt, idx, a_data, n_data, m_flags, x_destroy, a_data) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_int(stmt: *mut sqlite3_stmt, idx: c_int, v: c_int) -> c_int {
    unsafe { sqlite3_bind_int64(stmt, idx, v as c_longlong) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_int64(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    v: c_longlong,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    bind_at(unsafe { &mut *stmt }, idx, Value::Integer(v))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_double(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    v: c_double,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    bind_at(unsafe { &mut *stmt }, idx, Value::Real(v))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_null(stmt: *mut sqlite3_stmt, idx: c_int) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    bind_at(unsafe { &mut *stmt }, idx, Value::Null)
}

/// Bind an all-zeroes BLOB of `n` bytes to parameter `idx` (SQLite's
/// `sqlite3_bind_zeroblob`). A negative `n` binds an empty blob; an oversized `n`
/// returns `SQLITE_TOOBIG`. (SQLite defers the allocation; graphite materializes
/// it, which is equivalent for a supported length.)
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_zeroblob(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    n: c_int,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    let n = n as c_longlong;
    if n > CAPI_MAX_BLOB_LEN {
        return SQLITE_TOOBIG;
    }
    let len = n.max(0) as usize;
    bind_at(
        unsafe { &mut *stmt },
        idx,
        Value::Blob(alloc::vec![0u8; len]),
    )
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_text(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    text: *const c_char,
    n_byte: c_int,
    _destructor: isize,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    let s = if text.is_null() {
        String::new()
    } else if n_byte < 0 {
        unsafe { cstr(text) }.to_string()
    } else {
        let bytes = unsafe { core::slice::from_raw_parts(text as *const u8, n_byte as usize) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    bind_at(unsafe { &mut *stmt }, idx, Value::Text(s.into()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_blob(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    data: *const c_void,
    n_byte: c_int,
    _destructor: isize,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    let bytes = if data.is_null() || n_byte <= 0 {
        Vec::new()
    } else {
        unsafe { core::slice::from_raw_parts(data as *const u8, n_byte as usize) }.to_vec()
    };
    bind_at(unsafe { &mut *stmt }, idx, Value::Blob(bytes))
}

// --- parameter introspection --------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_parameter_count(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    unsafe { &*stmt }.param_names.len() as c_int
}

/// Name (with sigil) of parameter `idx` (1-based), or NULL for an anonymous `?`
/// / numbered `?N` / out-of-range index.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_parameter_name(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
) -> *const c_char {
    if stmt.is_null() || idx < 1 {
        return core::ptr::null();
    }
    let stmt = unsafe { &mut *stmt };
    match stmt.param_names.get((idx - 1) as usize) {
        Some(Some(name)) => {
            let c = CString::new(name.as_str()).unwrap_or_default();
            let p = c.as_ptr();
            stmt.param_name_scratch = Some(c);
            p
        }
        _ => core::ptr::null(),
    }
}

/// 1-based index of the named parameter `name` (given with its sigil, e.g. `:id`),
/// or 0 if there is no such parameter.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_parameter_index(
    stmt: *mut sqlite3_stmt,
    name: *const c_char,
) -> c_int {
    if stmt.is_null() || name.is_null() {
        return 0;
    }
    let want = unsafe { cstr(name) };
    let stmt = unsafe { &*stmt };
    for (i, slot) in stmt.param_names.iter().enumerate() {
        if slot.as_deref() == Some(want) {
            return (i + 1) as c_int;
        }
    }
    0
}

/// Number of columns in the current result row: `column_count` while a row is
/// available (after `step` → `SQLITE_ROW`), else 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_data_count(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    let stmt = unsafe { &*stmt };
    match (&stmt.result, stmt.cur) {
        (Some(qr), Some(_)) => qr.columns.len() as c_int,
        _ => 0,
    }
}

// --- column accessors ---------------------------------------------------------

fn stmt_cell(stmt: &sqlite3_stmt, col: c_int) -> Option<&Value> {
    let cur = stmt.cur?;
    if let Some(row) = &stmt.vm_row {
        return row.get(usize::try_from(col).ok()?);
    }
    let qr = stmt.result.as_ref()?;
    let row = qr.rows.get(cur)?;
    row.get(col as usize)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_count(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    let stmt = unsafe { &mut *stmt };
    stmt_columns(stmt).map_or(0, |c| c.len() as c_int)
}

/// The result column names: the run's, else those `sqlite3_prepare`
/// compiled. A statement not compiled then is started to know them (only
/// a row-producer has columns: a mutation must not run).
fn stmt_columns(stmt: &mut sqlite3_stmt) -> Option<&[String]> {
    if stmt.result.is_none() && stmt.prep.is_none() && stmt.row_producer {
        let _ = ensure_executed(stmt);
    }
    match (&stmt.result, &stmt.prep) {
        (Some(qr), _) => Some(&qr.columns),
        (None, Some(p)) => Some(&p.columns),
        (None, None) => None,
    }
}

/// The declared type of result column `col` (`sqlite3_column_decltype`):
/// that of the table column it reads, as written in its `CREATE TABLE`;
/// NULL for an expression or a column declared without a type.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_decltype(
    stmt: *mut sqlite3_stmt,
    col: c_int,
) -> *const c_char {
    if stmt.is_null() || col < 0 {
        return core::ptr::null();
    }
    let stmt = unsafe { &mut *stmt };
    let n = stmt_columns(stmt).map_or(0, <[String]>::len);
    let idx = col as usize;
    if idx >= n {
        return core::ptr::null();
    }
    let decl = match (&stmt.vm, &stmt.prep) {
        (Some(run), _) => run.stream.prog.a_col_decltype.get(idx).cloned(),
        (None, Some(p)) => p.decltypes.get(idx).cloned(),
        (None, None) => None,
    };
    let Some(Some(decl)) = decl else {
        return core::ptr::null();
    };
    if stmt.decltype_scratch.len() <= idx {
        stmt.decltype_scratch.resize(idx + 1, None);
    }
    let c = CString::new(decl).unwrap_or_default();
    let p = c.as_ptr();
    stmt.decltype_scratch[idx] = Some(c);
    p
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_name(stmt: *mut sqlite3_stmt, col: c_int) -> *const c_char {
    if stmt.is_null() {
        return core::ptr::null();
    }
    let stmt = unsafe { &mut *stmt };
    let name = match stmt_columns(stmt) {
        Some(cols) => match cols.get(col as usize) {
            Some(n) => n.clone(),
            None => return core::ptr::null(),
        },
        None => return core::ptr::null(),
    };
    // Cache in scratch so the pointer stays valid for the statement's lifetime.
    let idx = col as usize;
    if stmt.text_scratch.len() <= idx {
        stmt.text_scratch.resize(idx + 1, None);
    }
    let c = CString::new(name).unwrap_or_default();
    let p = c.as_ptr();
    stmt.text_scratch[idx] = Some(c);
    p
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_type(stmt: *mut sqlite3_stmt, col: c_int) -> c_int {
    if stmt.is_null() {
        return SQLITE_NULL;
    }
    match stmt_cell(unsafe { &*stmt }, col) {
        Some(v) => value_type(v),
        None => SQLITE_NULL,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_int(stmt: *mut sqlite3_stmt, col: c_int) -> c_int {
    unsafe { sqlite3_column_int64(stmt, col) as c_int }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_int64(stmt: *mut sqlite3_stmt, col: c_int) -> c_longlong {
    if stmt.is_null() {
        return 0;
    }
    match stmt_cell(unsafe { &*stmt }, col) {
        Some(v) => value_to_i64(v),
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_double(stmt: *mut sqlite3_stmt, col: c_int) -> c_double {
    if stmt.is_null() {
        return 0.0;
    }
    match stmt_cell(unsafe { &*stmt }, col) {
        Some(v) => value_to_f64(v),
        None => 0.0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_text(
    stmt: *mut sqlite3_stmt,
    col: c_int,
) -> *const c_uchar {
    if stmt.is_null() {
        return core::ptr::null();
    }
    let stmt = unsafe { &mut *stmt };
    let bytes = match stmt_cell(stmt, col) {
        Some(v) => match value_to_text(v) {
            Some(b) => b,
            None => return core::ptr::null(), // NULL column
        },
        None => return core::ptr::null(),
    };
    let idx = col as usize;
    if stmt.text_scratch.len() <= idx {
        stmt.text_scratch.resize(idx + 1, None);
    }
    // NUL-terminate for C string consumers.
    let c = CString::new(bytes).unwrap_or_default();
    let p = c.as_ptr() as *const c_uchar;
    stmt.text_scratch[idx] = Some(c);
    p
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_blob(stmt: *mut sqlite3_stmt, col: c_int) -> *const c_void {
    if stmt.is_null() {
        return core::ptr::null();
    }
    let stmt = unsafe { &mut *stmt };
    let bytes = match stmt_cell(stmt, col) {
        Some(Value::Blob(b)) => b.clone(),
        Some(Value::Text(s)) => s.clone().into_bytes(),
        Some(Value::Null) | None => return core::ptr::null(),
        Some(other) => match value_to_text(other) {
            Some(b) => b,
            None => return core::ptr::null(),
        },
    };
    let idx = col as usize;
    if stmt.blob_scratch.len() <= idx {
        stmt.blob_scratch.resize(idx + 1, None);
    }
    let p = bytes.as_ptr() as *const c_void;
    stmt.blob_scratch[idx] = Some(bytes);
    p
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_bytes(stmt: *mut sqlite3_stmt, col: c_int) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    match stmt_cell(unsafe { &*stmt }, col) {
        Some(v) => value_to_text(v).map(|b| b.len() as c_int).unwrap_or(0),
        None => 0,
    }
}

// --- user-defined scalar functions -------------------------------------------

/// A protected value passed to a UDF (`sqlite3_value*`). Owns its `Value` so
/// `sqlite3_value_text`/`_blob` can hand back a stable pointer for the call.
pub struct sqlite3_value {
    v: Value,
    scratch: Option<CString>,
}

/// The call context of a UDF (`sqlite3_context*`): the pending result / error, the
/// application pointer registered with the function, and — for an aggregate — a
/// back-pointer to the accumulator so `sqlite3_aggregate_context` can reach its
/// per-group buffer. `agg` is null in a scalar context.
pub struct sqlite3_context {
    result: Value,
    error: Option<String>,
    user_data: *mut c_void,
    agg: *mut CAggregate,
}

type XFunc = Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>;
type XStep = Option<unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value)>;
type XFinal = Option<unsafe extern "C" fn(*mut sqlite3_context)>;

/// Register a user-defined function callable from SQL: **scalar** (`xFunc` set,
/// `xStep`/`xFinal` NULL) or **aggregate** (`xStep`+`xFinal` set, `xFunc` NULL).
/// Any other combination yields `SQLITE_ERROR`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_function(
    db: *mut sqlite3,
    name: *const c_char,
    _n_arg: c_int,
    _e_text_rep: c_int,
    p_app: *mut c_void,
    x_func: XFunc,
    x_step: XStep,
    x_final: XFinal,
) -> c_int {
    if db.is_null() {
        return SQLITE_ERROR;
    }
    let db = unsafe { &mut *db };
    let name = unsafe { cstr(name) }.to_string();
    match (x_func, x_step, x_final) {
        (Some(func), None, None) => {
            // The closure must be 'static; capture the C fn pointer (Copy) and the
            // app pointer as an integer so the closure body reconstitutes it.
            let app = p_app as usize;
            db.conn.register_function(&name, move |args: &[Value]| {
                let mut vals: Vec<sqlite3_value> = args
                    .iter()
                    .map(|v| sqlite3_value {
                        v: v.clone(),
                        scratch: None,
                    })
                    .collect();
                let mut ptrs: Vec<*mut sqlite3_value> =
                    vals.iter_mut().map(|p| p as *mut sqlite3_value).collect();
                let mut ctx = sqlite3_context {
                    result: Value::Null,
                    error: None,
                    user_data: app as *mut c_void,
                    agg: core::ptr::null_mut(),
                };
                unsafe {
                    func(
                        &mut ctx as *mut sqlite3_context,
                        args.len() as c_int,
                        ptrs.as_mut_ptr(),
                    );
                }
                match ctx.error {
                    Some(e) => Err(crate::Error::Error(e)),
                    None => Ok(ctx.result),
                }
            });
            SQLITE_OK
        }
        (None, Some(step), Some(final_)) => {
            // Aggregate: a fresh accumulator per group wraps the C callbacks.
            let app = p_app as usize;
            db.conn.register_aggregate_function(&name, move || {
                Box::new(CAggregate {
                    step,
                    final_,
                    user_data: app,
                    agg_buf: Vec::new(),
                })
            });
            SQLITE_OK
        }
        // Any other combination (e.g. a no-op, or only one of step/final) is invalid.
        _ => SQLITE_ERROR,
    }
}

/// Register an aggregate usable as a **window function**. graphitesql drives
/// window aggregates by recomputing over each frame (`xStep`/`xFinal` with a
/// fresh accumulator per frame), so the sliding-frame optimization callbacks
/// `xValue`/`xInverse` are accepted for API compatibility but not required; the
/// same registration also serves plain `GROUP BY` aggregation. Requires
/// `xStep`+`xFinal`.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub unsafe extern "C" fn sqlite3_create_window_function(
    db: *mut sqlite3,
    name: *const c_char,
    _n_arg: c_int,
    _e_text_rep: c_int,
    p_app: *mut c_void,
    x_step: XStep,
    x_final: XFinal,
    _x_value: XFinal,
    _x_inverse: XStep,
    _x_destroy: Option<unsafe extern "C" fn(*mut c_void)>,
) -> c_int {
    if db.is_null() {
        return SQLITE_ERROR;
    }
    let db = unsafe { &mut *db };
    let name = unsafe { cstr(name) }.to_string();
    match (x_step, x_final) {
        (Some(step), Some(final_)) => {
            let app = p_app as usize;
            db.conn.register_aggregate_function(&name, move || {
                Box::new(CAggregate {
                    step,
                    final_,
                    user_data: app,
                    agg_buf: Vec::new(),
                })
            });
            SQLITE_OK
        }
        _ => SQLITE_ERROR,
    }
}

/// A C aggregate accumulator: one per group. Holds the C `xStep`/`xFinal`
/// callbacks and the persistent per-group buffer handed out by
/// `sqlite3_aggregate_context`.
struct CAggregate {
    step: unsafe extern "C" fn(*mut sqlite3_context, c_int, *mut *mut sqlite3_value),
    final_: unsafe extern "C" fn(*mut sqlite3_context),
    user_data: usize,
    agg_buf: Vec<u8>,
}

impl crate::AggregateFunction for CAggregate {
    fn step(&mut self, args: &[Value]) -> crate::Result<()> {
        let mut vals: Vec<sqlite3_value> = args
            .iter()
            .map(|v| sqlite3_value {
                v: v.clone(),
                scratch: None,
            })
            .collect();
        let mut ptrs: Vec<*mut sqlite3_value> =
            vals.iter_mut().map(|p| p as *mut sqlite3_value).collect();
        // Copy out what we need so `self` isn't borrowed during the callback (the C
        // side reaches the accumulator only through the raw `agg` pointer).
        let step_fn = self.step;
        let ud = self.user_data;
        let self_ptr = self as *mut CAggregate;
        let mut ctx = sqlite3_context {
            result: Value::Null,
            error: None,
            user_data: ud as *mut c_void,
            agg: self_ptr,
        };
        unsafe { step_fn(&mut ctx, args.len() as c_int, ptrs.as_mut_ptr()) };
        match ctx.error {
            Some(e) => Err(crate::Error::Error(e)),
            None => Ok(()),
        }
    }

    fn finalize(&mut self) -> crate::Result<Value> {
        let final_fn = self.final_;
        let ud = self.user_data;
        let self_ptr = self as *mut CAggregate;
        let mut ctx = sqlite3_context {
            result: Value::Null,
            error: None,
            user_data: ud as *mut c_void,
            agg: self_ptr,
        };
        unsafe { final_fn(&mut ctx) };
        match ctx.error {
            Some(e) => Err(crate::Error::Error(e)),
            None => Ok(ctx.result),
        }
    }
}

/// Per-group aggregate scratch: returns a stable, zero-initialised buffer of at
/// least `n_bytes`, persistent across this group's `xStep` calls and `xFinal`.
/// NULL in a scalar context or when `n_bytes <= 0` before any allocation.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_aggregate_context(
    ctx: *mut sqlite3_context,
    n_bytes: c_int,
) -> *mut c_void {
    let Some(c) = (unsafe { ctx.as_mut() }) else {
        return core::ptr::null_mut();
    };
    if c.agg.is_null() {
        return core::ptr::null_mut();
    }
    let agg = unsafe { &mut *c.agg };
    let n = n_bytes.max(0) as usize;
    if agg.agg_buf.len() < n {
        // Grow only on first request (n is constant per aggregate) so the pointer
        // stays stable across the group's steps.
        agg.agg_buf.resize(n, 0);
    }
    if agg.agg_buf.is_empty() {
        return core::ptr::null_mut();
    }
    agg.agg_buf.as_mut_ptr() as *mut c_void
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_user_data(ctx: *mut sqlite3_context) -> *mut c_void {
    if ctx.is_null() {
        return core::ptr::null_mut();
    }
    unsafe { &*ctx }.user_data
}

// sqlite3_value_* accessors (argument readout inside a UDF).

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_type(v: *mut sqlite3_value) -> c_int {
    if v.is_null() {
        return SQLITE_NULL;
    }
    value_type(&unsafe { &*v }.v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_int(v: *mut sqlite3_value) -> c_int {
    unsafe { sqlite3_value_int64(v) as c_int }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_int64(v: *mut sqlite3_value) -> c_longlong {
    if v.is_null() {
        return 0;
    }
    value_to_i64(&unsafe { &*v }.v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_double(v: *mut sqlite3_value) -> c_double {
    if v.is_null() {
        return 0.0;
    }
    value_to_f64(&unsafe { &*v }.v)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_bytes(v: *mut sqlite3_value) -> c_int {
    if v.is_null() {
        return 0;
    }
    value_to_text(&unsafe { &*v }.v)
        .map(|b| b.len() as c_int)
        .unwrap_or(0)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_text(v: *mut sqlite3_value) -> *const c_uchar {
    if v.is_null() {
        return core::ptr::null();
    }
    let v = unsafe { &mut *v };
    match value_to_text(&v.v) {
        Some(bytes) => {
            let c = CString::new(bytes).unwrap_or_default();
            let p = c.as_ptr() as *const c_uchar;
            v.scratch = Some(c);
            p
        }
        None => core::ptr::null(),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_blob(v: *mut sqlite3_value) -> *const c_void {
    unsafe { sqlite3_value_text(v) as *const c_void }
}

// sqlite3_result_* setters (a UDF's return value).

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_null(ctx: *mut sqlite3_context) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.result = Value::Null;
    }
}

/// Set the function result to an all-zeroes BLOB of `n` bytes (SQLite's
/// `sqlite3_result_zeroblob`). A negative `n` yields an empty blob; an oversized
/// `n` sets a `SQLITE_TOOBIG` error on the context instead.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_zeroblob(ctx: *mut sqlite3_context, n: c_int) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        if n as c_longlong > CAPI_MAX_BLOB_LEN {
            c.error = Some(String::from("string or blob too big"));
            return;
        }
        c.result = Value::Blob(alloc::vec![0u8; n.max(0) as usize]);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_int(ctx: *mut sqlite3_context, v: c_int) {
    unsafe { sqlite3_result_int64(ctx, v as c_longlong) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_int64(ctx: *mut sqlite3_context, v: c_longlong) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.result = Value::Integer(v);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_double(ctx: *mut sqlite3_context, v: c_double) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.result = Value::Real(v);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_text(
    ctx: *mut sqlite3_context,
    text: *const c_char,
    n_byte: c_int,
    _destructor: isize,
) {
    let Some(c) = (unsafe { ctx.as_mut() }) else {
        return;
    };
    let s = if text.is_null() {
        String::new()
    } else if n_byte < 0 {
        unsafe { cstr(text) }.to_string()
    } else {
        let bytes = unsafe { core::slice::from_raw_parts(text as *const u8, n_byte as usize) };
        String::from_utf8_lossy(bytes).into_owned()
    };
    c.result = Value::Text(s.into());
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_blob(
    ctx: *mut sqlite3_context,
    data: *const c_void,
    n_byte: c_int,
    _destructor: isize,
) {
    let Some(c) = (unsafe { ctx.as_mut() }) else {
        return;
    };
    let bytes = if data.is_null() || n_byte <= 0 {
        Vec::new()
    } else {
        unsafe { core::slice::from_raw_parts(data as *const u8, n_byte as usize) }.to_vec()
    };
    c.result = Value::Blob(bytes);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error(
    ctx: *mut sqlite3_context,
    msg: *const c_char,
    _n_byte: c_int,
) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.error = Some(unsafe { cstr(msg) }.to_string());
    }
}

// --- custom collating sequences -----------------------------------------------

type XCompare =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_void, c_int, *const c_void) -> c_int>;
type XDestroy = Option<unsafe extern "C" fn(*mut c_void)>;
type XCollNeeded = Option<unsafe extern "C" fn(*mut c_void, *mut sqlite3, c_int, *const c_char)>;
type XCollNeeded16 = Option<unsafe extern "C" fn(*mut c_void, *mut sqlite3, c_int, *const c_void)>;

pub const SQLITE_UTF16LE: c_int = 2;
pub const SQLITE_UTF16BE: c_int = 3;
pub const SQLITE_UTF16: c_int = 4;
pub const SQLITE_ANY: c_int = 5;
pub const SQLITE_UTF16_ALIGNED: c_int = 8;

/// The application pointer of a collation and its destructor: `xDestroy(pArg)`
/// runs when the last copy of the sequence goes (it was replaced or removed
/// and no prepared program holds it any more, or the connection closed).
struct CollArg {
    arg: *mut c_void,
    destroy: XDestroy,
}

impl Drop for CollArg {
    fn drop(&mut self) {
        if let Some(d) = self.destroy {
            unsafe { d(self.arg) };
        }
    }
}

std::thread_local! {
    /// While a collation-needed callback runs: the connection it was called
    /// for and its registry, so that the `sqlite3_create_collation` the
    /// callback makes registers straight into the registry (the connection
    /// is in the middle of preparing a statement).
    static COLL_NEEDED: core::cell::Cell<Option<(usize, *const crate::Collations)>> =
        const { core::cell::Cell::new(None) };
}

/// `createCollation` (main.c): register, replace or (NULL `xCompare`) remove
/// the sequence `name` for encoding `enc` on `db`.
unsafe fn create_collation(
    db: *mut sqlite3,
    name: &str,
    enc: c_int,
    p_arg: *mut c_void,
    x_compare: XCompare,
    x_destroy: XDestroy,
) -> c_int {
    let enc2 = match enc {
        SQLITE_UTF16 | SQLITE_UTF16_ALIGNED => {
            if cfg!(target_endian = "little") {
                SQLITE_UTF16LE
            } else {
                SQLITE_UTF16BE
            }
        }
        e => e,
    };
    let enc = match enc2 {
        SQLITE_UTF8 => crate::TextEncoding::Utf8,
        SQLITE_UTF16LE => crate::TextEncoding::Utf16Le,
        SQLITE_UTF16BE => crate::TextEncoding::Utf16Be,
        _ => return SQLITE_MISUSE,
    };
    // Replacing or deleting a sequence while statements run is refused
    // (`SQLITE_BUSY`), before the new one is built: its `xDestroy` is not
    // called then, as in SQLite. (A collation-needed callback registers into
    // the registry of the statement being prepared, below.)
    if COLL_NEEDED
        .with(|c| c.get())
        .is_none_or(|(cur, _)| cur != db as usize)
    {
        let db = unsafe { &mut *db };
        let replaces = db.conn.collations_replaces(name, enc);
        if let Err(e) = db.conn.check_collation_change(replaces) {
            return db.set_error_e(&e);
        }
    }
    let coll = x_compare.map(|cmp| {
        let ctx = CollArg {
            arg: p_arg,
            destroy: x_destroy,
        };
        crate::CustomCollation::with_encoding(name, enc, move |x: &[u8], y: &[u8]| {
            // The whole `CollArg` is captured (not just its `arg` field):
            // its destructor runs when the sequence goes, not now.
            let ctx = &ctx;
            let r = unsafe {
                cmp(
                    ctx.arg,
                    x.len() as c_int,
                    x.as_ptr() as *const c_void,
                    y.len() as c_int,
                    y.as_ptr() as *const c_void,
                )
            };
            r.cmp(&0)
        })
    });
    // Inside the collation-needed callback of this connection: register in
    // the registry the callback was handed.
    if let Some((cur, colls)) = COLL_NEEDED.with(|c| c.get())
        && cur == db as usize
    {
        let colls = unsafe { &*colls };
        match coll {
            Some(c) => colls.add(c),
            None => {
                colls.remove_collation_encoding(name, enc);
            }
        }
        return SQLITE_OK;
    }
    let db = unsafe { &mut *db };
    match coll {
        Some(c) => db.conn.add_collation(c),
        None => {
            db.conn.remove_collation_encoding(name, enc);
        }
    }
    db.errcode = SQLITE_OK;
    db.errmsg = None;
    SQLITE_OK
}

/// Register a custom collating sequence callable as `COLLATE zName` in SQL on
/// this connection. The comparison receives the two operands in encoding
/// `eTextRep` (`SQLITE_UTF8`, `SQLITE_UTF16LE`, `SQLITE_UTF16BE`, or
/// `SQLITE_UTF16` for the native order) and returns negative/zero/positive
/// like `memcmp`. A NULL `xCompare` removes the registration.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_collation(
    db: *mut sqlite3,
    z_name: *const c_char,
    e_text_rep: c_int,
    p_arg: *mut c_void,
    x_compare: XCompare,
) -> c_int {
    unsafe { sqlite3_create_collation_v2(db, z_name, e_text_rep, p_arg, x_compare, None) }
}

/// Like `sqlite3_create_collation`, with a destructor for the app pointer,
/// called once the sequence is replaced or removed (and no longer used by a
/// prepared statement) or the connection closes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_collation_v2(
    db: *mut sqlite3,
    z_name: *const c_char,
    e_text_rep: c_int,
    p_arg: *mut c_void,
    x_compare: XCompare,
    x_destroy: XDestroy,
) -> c_int {
    if db.is_null() || z_name.is_null() {
        return SQLITE_MISUSE;
    }
    let name = unsafe { cstr(z_name) }.to_string();
    unsafe { create_collation(db, &name, e_text_rep, p_arg, x_compare, x_destroy) }
}

/// `sqlite3_create_collation` with the name in native-endian UTF-16.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_create_collation16(
    db: *mut sqlite3,
    z_name: *const c_void,
    e_text_rep: c_int,
    p_arg: *mut c_void,
    x_compare: XCompare,
) -> c_int {
    if db.is_null() || z_name.is_null() {
        return SQLITE_MISUSE;
    }
    let name = unsafe { utf16_to_string(z_name, -1) };
    unsafe { create_collation(db, &name, e_text_rep, p_arg, x_compare, None) }
}

/// Install the collation-needed callback for `db` (replacing any earlier one,
/// including a `sqlite3_collation_needed16` one): when a statement being
/// prepared names a collating sequence the connection lacks,
/// `xCollNeeded(pArg, db, eTextRep, zName)` runs and may register it with
/// `sqlite3_create_collation`. A NULL callback removes it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_collation_needed(
    db: *mut sqlite3,
    p_arg: *mut c_void,
    x_coll_needed: XCollNeeded,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    let dbp = db as usize;
    let arg = p_arg as usize;
    let conn = unsafe { &(*db).conn };
    match x_coll_needed {
        None => conn.clear_collation_needed(),
        Some(cb) => conn.collation_needed(move |colls, enc, name| {
            let Ok(z) = CString::new(name) else { return };
            let enc = crate::collation::enc_code(enc) as c_int;
            with_coll_needed(dbp, colls, || unsafe {
                cb(arg as *mut c_void, dbp as *mut sqlite3, enc, z.as_ptr())
            });
        }),
    }
    SQLITE_OK
}

/// `sqlite3_collation_needed` with the name passed in native-endian UTF-16.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_collation_needed16(
    db: *mut sqlite3,
    p_arg: *mut c_void,
    x_coll_needed16: XCollNeeded16,
) -> c_int {
    if db.is_null() {
        return SQLITE_MISUSE;
    }
    let dbp = db as usize;
    let arg = p_arg as usize;
    let conn = unsafe { &(*db).conn };
    match x_coll_needed16 {
        None => conn.clear_collation_needed(),
        Some(cb) => conn.collation_needed(move |colls, enc, name| {
            let z = str_to_utf16_nul(name);
            let enc = crate::collation::enc_code(enc) as c_int;
            with_coll_needed(dbp, colls, || unsafe {
                cb(
                    arg as *mut c_void,
                    dbp as *mut sqlite3,
                    enc,
                    z.as_ptr() as *const c_void,
                )
            });
        }),
    }
    SQLITE_OK
}

/// Run a collation-needed callback with [`COLL_NEEDED`] set (and restored
/// afterwards, for nested connections).
fn with_coll_needed(db: usize, colls: &crate::Collations, f: impl FnOnce()) {
    let prev = COLL_NEEDED.with(|c| c.replace(Some((db, colls as *const _))));
    f();
    COLL_NEEDED.with(|c| c.set(prev));
}

// --- UTF-16 entry points ------------------------------------------------------
//
// SQLite's `*16` API takes/returns UTF-16 in the host's native byte order.
// graphitesql is UTF-8 internally, so these convert at the boundary. `nByte`
// arguments are in BYTES (as in SQLite), so the u16 unit count is `nByte / 2`.

/// Decode a native-endian UTF-16 buffer to a `String`. `n_byte < 0` means
/// NUL-terminated; otherwise it is a byte length.
unsafe fn utf16_to_string(p: *const c_void, n_byte: c_int) -> String {
    if p.is_null() {
        return String::new();
    }
    let p = p as *const u16;
    let units: &[u16] = if n_byte < 0 {
        let mut len = 0usize;
        while unsafe { *p.add(len) } != 0 {
            len += 1;
        }
        unsafe { core::slice::from_raw_parts(p, len) }
    } else {
        unsafe { core::slice::from_raw_parts(p, (n_byte as usize) / 2) }
    };
    String::from_utf16_lossy(units)
}

/// Encode `s` as a NUL-terminated native-endian UTF-16 buffer.
fn str_to_utf16_nul(s: &str) -> Vec<u16> {
    let mut v: Vec<u16> = s.encode_utf16().collect();
    v.push(0);
    v
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_open16(
    filename: *const c_void,
    pp_db: *mut *mut sqlite3,
) -> c_int {
    let name = unsafe { utf16_to_string(filename, -1) };
    let c = CString::new(name).unwrap_or_default();
    unsafe { sqlite3_open(c.as_ptr(), pp_db) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare16_v2(
    db: *mut sqlite3,
    sql: *const c_void,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_void,
) -> c_int {
    // The tail (a pointer into the original UTF-16 buffer) is not tracked here;
    // report "all consumed".
    if !pz_tail.is_null() {
        unsafe { *pz_tail = core::ptr::null() };
    }
    let s = unsafe { utf16_to_string(sql, n_byte) };
    let c = CString::new(s).unwrap_or_default();
    unsafe { sqlite3_prepare_v2(db, c.as_ptr(), -1, pp_stmt, core::ptr::null_mut()) }
}

/// The legacy `sqlite3_prepare16` (v1): `sqlite3_prepare16_v2` with the step
/// error reporting of [`sqlite3_prepare`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare16(
    db: *mut sqlite3,
    sql: *const c_void,
    n_byte: c_int,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_void,
) -> c_int {
    let rc = unsafe { sqlite3_prepare16_v2(db, sql, n_byte, pp_stmt, pz_tail) };
    unsafe { mark_legacy(pp_stmt) };
    rc
}

/// `sqlite3_prepare16_v3`: `sqlite3_prepare16_v2` plus a `prepFlags` argument. The
/// flags don't affect this shim's materialized model, so it delegates.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_prepare16_v3(
    db: *mut sqlite3,
    sql: *const c_void,
    n_byte: c_int,
    _prep_flags: core::ffi::c_uint,
    pp_stmt: *mut *mut sqlite3_stmt,
    pz_tail: *mut *const c_void,
) -> c_int {
    unsafe { sqlite3_prepare16_v2(db, sql, n_byte, pp_stmt, pz_tail) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_text16(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    text: *const c_void,
    n_byte: c_int,
    _destructor: isize,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    let s = unsafe { utf16_to_string(text, n_byte) };
    bind_at(unsafe { &mut *stmt }, idx, Value::Text(s.into()))
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_text16(
    stmt: *mut sqlite3_stmt,
    col: c_int,
) -> *const c_void {
    if stmt.is_null() {
        return core::ptr::null();
    }
    let stmt = unsafe { &mut *stmt };
    let text = match stmt_cell(stmt, col) {
        Some(v) => match value_to_text(v) {
            Some(b) => String::from_utf8_lossy(&b).into_owned(),
            None => return core::ptr::null(), // NULL column
        },
        None => return core::ptr::null(),
    };
    let idx = col as usize;
    if stmt.text16_scratch.len() <= idx {
        stmt.text16_scratch.resize(idx + 1, None);
    }
    let u = str_to_utf16_nul(&text);
    let p = u.as_ptr() as *const c_void;
    stmt.text16_scratch[idx] = Some(u);
    p
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_bytes16(stmt: *mut sqlite3_stmt, col: c_int) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    match stmt_cell(unsafe { &*stmt }, col) {
        Some(v) => value_to_text(v)
            .map(|b| String::from_utf8_lossy(&b).encode_utf16().count() as c_int * 2)
            .unwrap_or(0),
        None => 0,
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_errmsg16(db: *mut sqlite3) -> *const c_void {
    if db.is_null() {
        return core::ptr::null();
    }
    let msg = unsafe { CStr::from_ptr(sqlite3_errmsg(db)) };
    let db = unsafe { &mut *db };
    let u = str_to_utf16_nul(&msg.to_string_lossy());
    let p = u.as_ptr() as *const c_void;
    db.errmsg16 = Some(u);
    p
}

// --- data-change hook ---------------------------------------------------------

// SQLite update-hook op codes.
const SQLITE_DELETE: c_int = 9;
const SQLITE_INSERT: c_int = 18;
const SQLITE_UPDATE: c_int = 23;

type UpdateHookCb =
    Option<unsafe extern "C" fn(*mut c_void, c_int, *const c_char, *const c_char, c_longlong)>;

/// Register a data-change notification callback (`sqlite3_update_hook`): invoked
/// once per inserted/updated/deleted row with the op code
/// (`SQLITE_INSERT`/`_UPDATE`/`_DELETE`), the database and table names, and the
/// rowid. A NULL callback removes the hook. Returns the previous `pArg` — not
/// tracked here, so always NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_update_hook(
    db: *mut sqlite3,
    cb: UpdateHookCb,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    let db = unsafe { &mut *db };
    match cb {
        Some(f) => {
            let a = arg as usize;
            db.conn
                .register_update_hook(move |op, dbname, table, rowid| {
                    let code = match op {
                        UpdateOp::Insert => SQLITE_INSERT,
                        UpdateOp::Update => SQLITE_UPDATE,
                        UpdateOp::Delete => SQLITE_DELETE,
                    };
                    let db_c = CString::new(dbname).unwrap_or_default();
                    let tb_c = CString::new(table).unwrap_or_default();
                    unsafe {
                        f(a as *mut c_void, code, db_c.as_ptr(), tb_c.as_ptr(), rowid);
                    }
                });
        }
        None => db.conn.remove_update_hook(),
    }
    core::ptr::null_mut()
}

/// The C `sqlite3_commit_hook` callback: returns non-zero to convert the pending
/// commit into a rollback.
type CommitHookCb = Option<unsafe extern "C" fn(*mut c_void) -> c_int>;
/// The C `sqlite3_rollback_hook` callback.
type RollbackHookCb = Option<unsafe extern "C" fn(*mut c_void)>;

/// Register a commit callback (`sqlite3_commit_hook`): invoked just before each
/// write transaction commits; a non-zero return converts the commit into a
/// rollback. A NULL callback removes the hook. Returns the previous `pArg` — not
/// tracked here, so always NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_commit_hook(
    db: *mut sqlite3,
    cb: CommitHookCb,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    let db = unsafe { &mut *db };
    match cb {
        Some(f) => {
            let a = arg as usize;
            db.conn
                .register_commit_hook(move || unsafe { f(a as *mut c_void) });
        }
        None => db.conn.remove_commit_hook(),
    }
    core::ptr::null_mut()
}

/// Register a rollback callback (`sqlite3_rollback_hook`): invoked whenever a
/// transaction rolls back. A NULL callback removes the hook. Returns the previous
/// `pArg` — not tracked here, so always NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_rollback_hook(
    db: *mut sqlite3,
    cb: RollbackHookCb,
    arg: *mut c_void,
) -> *mut c_void {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    let db = unsafe { &mut *db };
    match cb {
        Some(f) => {
            let a = arg as usize;
            db.conn
                .register_rollback_hook(move || unsafe { f(a as *mut c_void) });
        }
        None => db.conn.remove_rollback_hook(),
    }
    core::ptr::null_mut()
}

/// The C `sqlite3_set_authorizer` callback: `(pArg, action, arg1, arg2, dbName,
/// triggerName) -> SQLITE_OK | SQLITE_DENY | SQLITE_IGNORE`. NULL string args are
/// passed for absent values.
type AuthorizerCb = Option<
    unsafe extern "C" fn(
        *mut c_void,
        c_int,
        *const c_char,
        *const c_char,
        *const c_char,
        *const c_char,
    ) -> c_int,
>;

/// Register an authorizer (`sqlite3_set_authorizer`): consulted while preparing a
/// statement with an action code and up to two action-specific strings; returning
/// `SQLITE_DENY` rejects the statement. A NULL callback removes the authorizer.
/// Always returns `SQLITE_OK`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_set_authorizer(
    db: *mut sqlite3,
    cb: AuthorizerCb,
    arg: *mut c_void,
) -> c_int {
    if db.is_null() {
        return SQLITE_ERROR;
    }
    let db = unsafe { &mut *db };
    match cb {
        Some(f) => {
            let a = arg as usize;
            db.conn.set_authorizer(move |action, a1, a2, dbn, trig| {
                // Convert each Option<&str> to a NUL-terminated C string kept
                // alive across the call; None → a null pointer.
                let c1 = a1.map(|s| CString::new(s).unwrap_or_default());
                let c2 = a2.map(|s| CString::new(s).unwrap_or_default());
                let c3 = dbn.map(|s| CString::new(s).unwrap_or_default());
                let c4 = trig.map(|s| CString::new(s).unwrap_or_default());
                let p = |c: &Option<CString>| c.as_ref().map_or(core::ptr::null(), |s| s.as_ptr());
                unsafe { f(a as *mut c_void, action, p(&c1), p(&c2), p(&c3), p(&c4)) }
            });
        }
        None => db.conn.clear_authorizer(),
    }
    SQLITE_OK
}

// --- online backup ------------------------------------------------------------
//
// A thin shim over the engine's `BackupState` (see `graphitesql::Backup`), which
// follows backup.c: the destination is write-locked from the first step and
// replaced by one commit when the last page is copied, a source modified
// between steps restarts the copy, and the destination adopts the source page
// size (SQLITE_READONLY for a WAL / non-empty in-memory destination when the
// sizes differ). Only the `main` database of each side is supported.

pub const SQLITE_BUSY: c_int = 5;
pub const SQLITE_READONLY: c_int = 8;

/// An in-progress backup. Mirrors the opaque `sqlite3_backup`.
pub struct sqlite3_backup {
    dest: *mut sqlite3,
    src: *mut sqlite3,
    state: crate::connection::BackupState,
    /// The last step's error code (0 if none), reported by `backup_finish`.
    rc: c_int,
}

fn backup_err_code(e: &crate::Error) -> c_int {
    extended_code(e) & 0xff
}

/// Start a backup from `source`'s database `source_name` to `dest`'s
/// `dest_name` (`main`, `temp` or attached). Returns NULL, leaving the error on `dest`, for an
/// unknown database, the same connection on both sides, or a destination with
/// an open transaction.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_backup_init(
    dest: *mut sqlite3,
    dest_name: *const c_char,
    source: *mut sqlite3,
    source_name: *const c_char,
) -> *mut sqlite3_backup {
    if dest.is_null() || source.is_null() {
        return core::ptr::null_mut();
    }
    let dname = unsafe { cstr(dest_name) };
    let sname = unsafe { cstr(source_name) };
    if dest == source {
        unsafe { &mut *dest }.set_error(SQLITE_ERROR, "source and destination must be distinct");
        return core::ptr::null_mut();
    }
    let state = {
        let (d, s) = unsafe { (&*dest, &*source) };
        crate::connection::BackupState::new(
            &d.conn,
            if dname.is_empty() { "main" } else { dname },
            &s.conn,
            if sname.is_empty() { "main" } else { sname },
        )
    };
    match state {
        Ok(state) => Box::into_raw(Box::new(sqlite3_backup {
            dest,
            src: source,
            state,
            rc: SQLITE_OK,
        })),
        Err(e) => {
            let d = unsafe { &mut *dest };
            blob_error(d, &e);
            core::ptr::null_mut()
        }
    }
}

/// Copy up to `n_page` pages (all if negative). Returns `SQLITE_OK` while pages
/// remain, `SQLITE_DONE` when complete, else an error code (`SQLITE_BUSY`,
/// `SQLITE_READONLY`, ...).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_backup_step(p: *mut sqlite3_backup, n_page: c_int) -> c_int {
    if p.is_null() {
        return SQLITE_MISUSE;
    }
    let p = unsafe { &mut *p };
    if p.dest.is_null() || p.src.is_null() {
        return SQLITE_ERROR;
    }
    let (dest, src) = unsafe { (&mut *p.dest, &*p.src) };
    match p.state.step(&mut dest.conn, &src.conn, n_page) {
        Ok(true) => {
            p.rc = SQLITE_DONE;
            SQLITE_DONE
        }
        Ok(false) => {
            p.rc = SQLITE_OK;
            SQLITE_OK
        }
        Err(e) => {
            let rc = backup_err_code(&e);
            p.rc = rc;
            rc
        }
    }
}

/// Finish a backup, freeing the handle. An incomplete backup is abandoned (the
/// destination is left unchanged and unlocked). Returns `SQLITE_OK`, or the
/// error of the last step (busy/locked are not errors here, as in SQLite).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_backup_finish(p: *mut sqlite3_backup) -> c_int {
    if p.is_null() {
        return SQLITE_OK;
    }
    let mut b = unsafe { Box::from_raw(p) };
    if !b.dest.is_null() {
        b.state.abort(&mut unsafe { &mut *b.dest }.conn);
    }
    match b.rc {
        SQLITE_OK | SQLITE_DONE | SQLITE_BUSY | 6 => SQLITE_OK,
        rc => rc,
    }
}

/// The number of pages still to be backed up, as of the last step.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_backup_remaining(p: *mut sqlite3_backup) -> c_int {
    if p.is_null() {
        return 0;
    }
    unsafe { &*p }.state.remaining() as c_int
}

/// The total number of pages in the source, as of the last step.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_backup_pagecount(p: *mut sqlite3_backup) -> c_int {
    if p.is_null() {
        return 0;
    }
    unsafe { &*p }.state.pagecount() as c_int
}

// --- incremental BLOB I/O -----------------------------------------------------
//
// A thin shim over `graphitesql::Blob` (vdbeblob.c semantics: SQLite's open
// errors, SQLITE_ABORT once the row changes, SQLITE_READONLY for a write
// through a read-only handle, no resizing).

pub const SQLITE_ABORT: c_int = 4;
/// `SQLITE_LOCKED`: a shared-cache table lock conflict.
pub const SQLITE_LOCKED: c_int = 6;
/// `SQLITE_LOCKED_SHAREDCACHE`, the extended code of a table lock conflict.
pub const SQLITE_LOCKED_SHAREDCACHE: c_int = SQLITE_LOCKED | (1 << 8);

/// An open BLOB handle. Mirrors the opaque `sqlite3_blob`.
pub struct sqlite3_blob {
    db: *mut sqlite3,
    blob: crate::Blob,
}

/// Record a blob error on `db` and return its result code.
fn blob_error(db: &mut sqlite3, e: &crate::Error) -> c_int {
    db.set_error_e(e)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_blob_open(
    db: *mut sqlite3,
    z_db: *const c_char,
    z_table: *const c_char,
    z_column: *const c_char,
    i_row: c_longlong,
    flags: c_int,
    pp_blob: *mut *mut sqlite3_blob,
) -> c_int {
    if db.is_null() || pp_blob.is_null() || z_table.is_null() || z_column.is_null() {
        return SQLITE_MISUSE;
    }
    unsafe { *pp_blob = core::ptr::null_mut() };
    let db_ref = unsafe { &mut *db };
    // A NULL schema searches temp, main, then attached databases (like an
    // unqualified table name in `sqlite3LocateTable`).
    let zdb = unsafe { cstr(z_db) };
    let table = unsafe { cstr(z_table) };
    let column = unsafe { cstr(z_column) };
    match crate::Blob::open(&db_ref.conn, zdb, table, column, i_row, flags != 0) {
        Ok(blob) => {
            db_ref.clear_error();
            unsafe { *pp_blob = Box::into_raw(Box::new(sqlite3_blob { db, blob })) };
            SQLITE_OK
        }
        Err(e) => blob_error(db_ref, &e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_blob_bytes(blob: *mut sqlite3_blob) -> c_int {
    if blob.is_null() {
        return 0;
    }
    unsafe { &*blob }.blob.len() as c_int
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_blob_read(
    blob: *mut sqlite3_blob,
    z: *mut c_void,
    n: c_int,
    offset: c_int,
) -> c_int {
    if blob.is_null() {
        return SQLITE_MISUSE;
    }
    let b = unsafe { &mut *blob };
    let db = unsafe { &mut *b.db };
    if n < 0 || offset < 0 || (n > 0 && z.is_null()) {
        db.set_error(SQLITE_ERROR, "SQL logic error");
        return SQLITE_ERROR;
    }
    let mut buf = vec![0u8; n as usize];
    match b.blob.read_at(&db.conn, &mut buf, offset as usize) {
        Ok(()) => {
            if n > 0 {
                unsafe { core::ptr::copy_nonoverlapping(buf.as_ptr(), z as *mut u8, buf.len()) };
            }
            SQLITE_OK
        }
        Err(e) => blob_error(db, &e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_blob_write(
    blob: *mut sqlite3_blob,
    z: *const c_void,
    n: c_int,
    offset: c_int,
) -> c_int {
    if blob.is_null() {
        return SQLITE_MISUSE;
    }
    let b = unsafe { &mut *blob };
    let db = unsafe { &mut *b.db };
    if n < 0 || offset < 0 || (n > 0 && z.is_null()) {
        db.set_error(SQLITE_ERROR, "SQL logic error");
        return SQLITE_ERROR;
    }
    let data: &[u8] = if n == 0 {
        &[]
    } else {
        unsafe { core::slice::from_raw_parts(z as *const u8, n as usize) }
    };
    match b.blob.write_at(&mut db.conn, data, offset as usize) {
        Ok(()) => SQLITE_OK,
        Err(e) => blob_error(db, &e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_blob_reopen(blob: *mut sqlite3_blob, i_row: c_longlong) -> c_int {
    if blob.is_null() {
        return SQLITE_MISUSE;
    }
    let b = unsafe { &mut *blob };
    let db = unsafe { &mut *b.db };
    match b.blob.reopen(&db.conn, i_row) {
        Ok(()) => SQLITE_OK,
        Err(e) => blob_error(db, &e),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_blob_close(blob: *mut sqlite3_blob) -> c_int {
    if blob.is_null() {
        return SQLITE_OK;
    }
    let b = unsafe { Box::from_raw(blob) };
    let db = unsafe { &mut *b.db };
    // Finalizing the blob statement commits the implicit transaction a
    // writable handle held in autocommit mode.
    match b.blob.finish(&mut db.conn) {
        Ok(()) => SQLITE_OK,
        Err(e) => blob_error(db, &e),
    }
}

// --- memory -------------------------------------------------------------------

// --- sqlite3_get_table / sqlite3_free_table -----------------------------------
//
// A faithful port of `src/table.c`. The result is a single flat `char**` block:
//
//   [ hidden count | col0name … col(nCol-1)name | cell(0,0) … cell(nRow-1,nCol-1) ]
//
// `*pazResult` points at the FIRST NAME (i.e. one past the hidden count slot), so
// its usable length is `nColumn * (nRow + 1)`. A SQL NULL cell is a NULL `char*`
// (not the string "NULL"). The names are learned only from the first result row
// that ever arrives, so a query returning **zero rows yields nRow=0 AND nColumn=0**
// (verified against the 3.50.4 oracle). Two row-producing statements with
// different column counts abort with SQLITE_ERROR and the classic message.
//
// Allocation scheme (see also `sqlite3_free_table`): the block is a
// `Box<[*mut c_char]>` of length `nData == 1 + nColumn*(nRow+1)`. Slot 0 stores
// `nData` itself (as a pointer), exactly like SQLite's `azResult[-1]`; the
// remaining slots hold each cell string in a `sqlite3_malloc64` buffer (so an
// individual cell is also freeable by `sqlite3_free`), or NULL. We hand the
// caller `block.add(1)`. `sqlite3_free_table` recovers the block by stepping back
// one slot, reads `nData` = the block length, frees each non-NULL cell string,
// then reconstructs and drops the boxed slice — so get_table and free_table are
// the only two routines that know this layout, and they agree.

/// `sqlite3_get_table`: run `zSql` (all `;`-separated statements) and marshal the
/// result rows into one flat `char**` array. See the module note above for the
/// layout and the zero-rows / incompatible-queries quirks.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_get_table(
    db: *mut sqlite3,
    z_sql: *const c_char,
    paz_result: *mut *mut *mut c_char,
    pn_row: *mut c_int,
    pn_column: *mut c_int,
    pz_errmsg: *mut *mut c_char,
) -> c_int {
    if db.is_null() || paz_result.is_null() {
        return SQLITE_ERROR;
    }
    unsafe {
        *paz_result = core::ptr::null_mut();
        if !pn_column.is_null() {
            *pn_column = 0;
        }
        if !pn_row.is_null() {
            *pn_row = 0;
        }
        if !pz_errmsg.is_null() {
            *pz_errmsg = core::ptr::null_mut();
        }
    }
    // `sqlite3_exec` with `sqlite3_get_table_cb` (so any statement exec
    // runs runs here), accumulating into an owned, flat, row-major list:
    // the column names first, then one entry per cell (`None` for a SQL
    // NULL). On an error it is simply dropped.
    let mut acc = GetTable {
        cells: Vec::new(),
        n_col: 0,
        n_row: 0,
        err: None,
    };
    let rc = unsafe {
        sqlite3_exec(
            db,
            z_sql,
            Some(get_table_cb),
            &mut acc as *mut GetTable as *mut c_void,
            pz_errmsg,
        )
    };
    if rc & 0xff == SQLITE_ABORT
        && let Some(msg) = acc.err
    {
        // The callback stopped it: two incompatible queries.
        if !pz_errmsg.is_null() {
            unsafe {
                sqlite3_free(*pz_errmsg as *mut c_void);
                write_errmsg(pz_errmsg, msg);
            }
        }
        unsafe { &mut *db }.errcode = SQLITE_ERROR;
        return SQLITE_ERROR;
    }
    if rc != SQLITE_OK {
        return rc;
    }
    let GetTable {
        cells,
        n_col,
        n_row,
        ..
    } = acc;

    // Materialize the flat block: slot 0 = nData, then every cell as a raw
    // CString (NULL cell → NULL pointer).
    let n_data = 1 + cells.len(); // cells.len() == n_col*(n_row+1)
    let mut block: Vec<*mut c_char> = Vec::with_capacity(n_data);
    block.push(n_data as *mut c_char);
    for c in cells {
        match c {
            Some(bytes) => {
                let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
                block.push(heap_cstr(&bytes[..end]))
            }
            None => block.push(core::ptr::null_mut()),
        }
    }
    let boxed: Box<[*mut c_char]> = block.into_boxed_slice();
    let base = Box::into_raw(boxed) as *mut *mut c_char;
    unsafe {
        *paz_result = base.add(1);
        if !pn_column.is_null() {
            *pn_column = n_col as c_int;
        }
        if !pn_row.is_null() {
            *pn_row = n_row as c_int;
        }
    }
    SQLITE_OK
}

/// What `sqlite3_get_table` collects (`TabResult`).
struct GetTable {
    cells: Vec<Option<Vec<u8>>>,
    n_col: usize,
    n_row: usize,
    /// The error that stopped it (`TabResult.zErrMsg`).
    err: Option<&'static str>,
}

/// `sqlite3_get_table_cb`: the column names with the first row, then each
/// row's cells.
unsafe extern "C" fn get_table_cb(
    arg: *mut c_void,
    n_col: c_int,
    argv: *mut *mut c_char,
    colv: *mut *mut c_char,
) -> c_int {
    let acc = unsafe { &mut *(arg as *mut GetTable) };
    let n = n_col.max(0) as usize;
    let text =
        |p: *mut c_char| (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) }.to_bytes().to_vec());
    if acc.n_row == 0 {
        acc.n_col = n;
        for i in 0..n {
            acc.cells.push(text(unsafe { *colv.add(i) }));
        }
    } else if acc.n_col != n {
        acc.err = Some("sqlite3_get_table() called with two or more incompatible queries");
        return 1;
    }
    if !argv.is_null() {
        for i in 0..n {
            acc.cells.push(text(unsafe { *argv.add(i) }));
        }
        acc.n_row += 1;
    }
    0
}

/// `sqlite3_free_table`: release a block returned by [`sqlite3_get_table`]. See
/// the module note above for the layout this reverses.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_free_table(az_result: *mut *mut c_char) {
    if az_result.is_null() {
        return;
    }
    // Step back to slot 0 (the hidden count); it holds nData == the block length.
    let base = unsafe { az_result.offset(-1) };
    let n_data = unsafe { *base } as usize;
    for i in 1..n_data {
        let cell = unsafe { *base.add(i) };
        unsafe { sqlite3_free(cell as *mut c_void) };
    }
    let slice = core::ptr::slice_from_raw_parts_mut(base, n_data);
    drop(unsafe { Box::from_raw(slice) });
}

// --- SQL keyword introspection ------------------------------------------------
//
// The exact keyword set and the exact order `sqlite3_keyword_name(i)` returns
// were extracted from the real libsqlite3 3.50.4 (a throwaway program linking
// `-lsqlite3` that printed `sqlite3_keyword_count()` and every
// `sqlite3_keyword_name(i)`), then hardcoded verbatim below. The C test
// cross-checks a sample against the oracle.

/// SQLite's SQL keywords, in `sqlite3_keyword_name` index order (3.50.4).
static SQL_KEYWORDS: [&CStr; 147] = [
    c"REINDEX",
    c"INDEXED",
    c"INDEX",
    c"DESC",
    c"ESCAPE",
    c"EACH",
    c"CHECK",
    c"KEY",
    c"BEFORE",
    c"FOREIGN",
    c"FOR",
    c"IGNORE",
    c"REGEXP",
    c"EXPLAIN",
    c"INSTEAD",
    c"ADD",
    c"DATABASE",
    c"AS",
    c"SELECT",
    c"TABLE",
    c"LEFT",
    c"THEN",
    c"END",
    c"DEFERRABLE",
    c"ELSE",
    c"EXCLUDE",
    c"DELETE",
    c"TEMPORARY",
    c"TEMP",
    c"OR",
    c"ISNULL",
    c"NULLS",
    c"SAVEPOINT",
    c"INTERSECT",
    c"TIES",
    c"NOTNULL",
    c"NOT",
    c"NO",
    c"NULL",
    c"LIKE",
    c"EXCEPT",
    c"TRANSACTION",
    c"ACTION",
    c"ON",
    c"NATURAL",
    c"ALTER",
    c"RAISE",
    c"EXCLUSIVE",
    c"EXISTS",
    c"CONSTRAINT",
    c"INTO",
    c"OFFSET",
    c"OF",
    c"SET",
    c"TRIGGER",
    c"RANGE",
    c"GENERATED",
    c"DETACH",
    c"HAVING",
    c"GLOB",
    c"BEGIN",
    c"INNER",
    c"REFERENCES",
    c"UNIQUE",
    c"QUERY",
    c"WITHOUT",
    c"WITH",
    c"OUTER",
    c"RELEASE",
    c"ATTACH",
    c"BETWEEN",
    c"NOTHING",
    c"GROUPS",
    c"GROUP",
    c"CASCADE",
    c"ASC",
    c"DEFAULT",
    c"CASE",
    c"COLLATE",
    c"CREATE",
    c"CURRENT_DATE",
    c"IMMEDIATE",
    c"JOIN",
    c"INSERT",
    c"MATCH",
    c"PLAN",
    c"ANALYZE",
    c"PRAGMA",
    c"MATERIALIZED",
    c"DEFERRED",
    c"DISTINCT",
    c"IS",
    c"UPDATE",
    c"VALUES",
    c"VIRTUAL",
    c"ALWAYS",
    c"WHEN",
    c"WHERE",
    c"RECURSIVE",
    c"ABORT",
    c"AFTER",
    c"RENAME",
    c"AND",
    c"DROP",
    c"PARTITION",
    c"AUTOINCREMENT",
    c"TO",
    c"IN",
    c"CAST",
    c"COLUMN",
    c"COMMIT",
    c"CONFLICT",
    c"CROSS",
    c"CURRENT_TIMESTAMP",
    c"CURRENT_TIME",
    c"CURRENT",
    c"PRECEDING",
    c"FAIL",
    c"LAST",
    c"FILTER",
    c"REPLACE",
    c"FIRST",
    c"FOLLOWING",
    c"FROM",
    c"FULL",
    c"LIMIT",
    c"IF",
    c"ORDER",
    c"RESTRICT",
    c"OTHERS",
    c"OVER",
    c"RETURNING",
    c"RIGHT",
    c"ROLLBACK",
    c"ROWS",
    c"ROW",
    c"UNBOUNDED",
    c"UNION",
    c"USING",
    c"VACUUM",
    c"VIEW",
    c"WINDOW",
    c"DO",
    c"BY",
    c"INITIALLY",
    c"ALL",
    c"PRIMARY",
];

/// `sqlite3_keyword_count`: the number of SQL keywords known to the parser.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_keyword_count() -> c_int {
    SQL_KEYWORDS.len() as c_int
}

/// `sqlite3_keyword_name`: for a valid index `i` in `[0, keyword_count)`, write the
/// keyword's (upper-case) name pointer and byte length and return `SQLITE_OK`;
/// otherwise return `SQLITE_ERROR`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_keyword_name(
    i: c_int,
    pz_name: *mut *const c_char,
    pn_name: *mut c_int,
) -> c_int {
    if i < 0 || (i as usize) >= SQL_KEYWORDS.len() {
        return SQLITE_ERROR;
    }
    let kw = SQL_KEYWORDS[i as usize];
    unsafe {
        if !pz_name.is_null() {
            *pz_name = kw.as_ptr();
        }
        if !pn_name.is_null() {
            *pn_name = kw.to_bytes().len() as c_int;
        }
    }
    SQLITE_OK
}

/// `sqlite3_keyword_check`: return 1 if the `n_name`-byte name is a SQL keyword
/// (case-insensitive, ASCII), else 0.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_keyword_check(z_name: *const c_char, n_name: c_int) -> c_int {
    if z_name.is_null() || n_name < 0 {
        return 0;
    }
    let name = unsafe { core::slice::from_raw_parts(z_name as *const u8, n_name as usize) };
    for kw in SQL_KEYWORDS {
        let k = kw.to_bytes();
        if k.len() == name.len()
            && k.iter()
                .zip(name)
                .all(|(a, b)| upper_to_lower(*a) == upper_to_lower(*b))
        {
            return 1;
        }
    }
    0
}

// --- statement splitting ------------------------------------------------------

/// Return `(first_statement, byte_offset_of_tail)` — the first `;`-terminated
/// statement (respecting string/identifier quoting and comments) and where the
/// rest begins.
fn first_statement(sql: &str) -> (&str, usize) {
    match statement_end(sql) {
        Some(end) => (&sql[..end], end),
        None => (sql, sql.len()),
    }
}

/// Byte offset just past the first top-level `;` (INCLUSIVE of the `;`), or None.
fn statement_end(sql: &str) -> Option<usize> {
    let b = sql.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                i += 1;
                while i < b.len() {
                    if b[i] == q {
                        // Doubled quote is an escape.
                        if i + 1 < b.len() && b[i + 1] == q {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'-' if i + 1 < b.len() && b[i + 1] == b'-' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            // A `;` inside a CREATE TRIGGER body does not end it.
            b';' if crate::util::complete::complete(&b[..=i]) => return Some(i + 1),
            _ => i += 1,
        }
    }
    None
}

/// Strip leading whitespace and `--` / `/* */` comments, returning the remainder.
fn strip_ws_comments(s: &str) -> &str {
    let b = s.as_bytes();
    let mut i = 0;
    loop {
        while i < b.len() && b[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < b.len() && b[i] == b'-' && b[i + 1] == b'-' {
            while i < b.len() && b[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < b.len() && b[i] == b'/' && b[i + 1] == b'*' {
            i += 2;
            while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(b.len());
        } else {
            break;
        }
    }
    &s[i.min(s.len())..]
}

/// `sqlite3_complete`: true if `sql` ends with a `;` that terminates a
/// statement — not one inside a string, identifier, comment, or an unfinished
/// `CREATE TRIGGER … BEGIN … END` body (the 3.55 `complete.c` state machine).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_complete(sql: *const c_char) -> c_int {
    if sql.is_null() {
        return 0;
    }
    // SAFETY: `sql` is NUL-terminated per the API contract.
    let bytes = unsafe { CStr::from_ptr(sql) }.to_bytes();
    crate::util::complete::complete(bytes) as c_int
}

/// `sqlite3_complete16`: the UTF-16 form of [`sqlite3_complete`]. Decodes the
/// native-endian, NUL-terminated UTF-16 buffer to UTF-8 and delegates.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_complete16(sql: *const c_void) -> c_int {
    let s = unsafe { utf16_to_string(sql, -1) };
    let c = CString::new(s).unwrap_or_default();
    unsafe { sqlite3_complete(c.as_ptr()) }
}

/// `sqlite3_stmt_readonly`: true if the statement makes no direct changes to the
/// database (a `SELECT`/`WITH`/`VALUES`/`EXPLAIN`/read-only `PRAGMA`), false for a
/// mutation or an `INSERT/UPDATE/DELETE … RETURNING`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_readonly(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return 1;
    }
    let stmt = unsafe { &*stmt };
    if let Some(p) = &stmt.prep {
        return p.readonly as c_int;
    }
    match unsafe { stmt.db.as_ref() } {
        Some(db) => db.conn.sql_readonly(&stmt.sql) as c_int,
        None => (stmt.row_producer && !has_returning(&stmt.sql)) as c_int,
    }
}

// --- ASCII case-insensitive string helpers (sqlite3StrICmp / patternCompare) ---

/// ASCII case-fold used by `sqlite3_stricmp`/`sqlite3_strnicmp` — SQLite's
/// `UpperToLower` table only folds `A`..`Z`.
#[inline]
fn upper_to_lower(c: u8) -> u8 {
    if c.is_ascii_uppercase() { c + 32 } else { c }
}

/// `sqlite3_stricmp`: case-insensitive (ASCII) comparison of two NUL-terminated
/// strings, returning a negative/zero/positive `int` like `strcmp` on the
/// case-folded bytes. Ported from `sqlite3StrICmp`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stricmp(left: *const c_char, right: *const c_char) -> c_int {
    if left.is_null() {
        return if right.is_null() { 0 } else { -1 };
    }
    if right.is_null() {
        return 1;
    }
    let mut a = left as *const u8;
    let mut b = right as *const u8;
    loop {
        let c = unsafe { *a };
        let x = unsafe { *b };
        if c == x {
            if c == 0 {
                return 0;
            }
        } else {
            let d = upper_to_lower(c) as c_int - upper_to_lower(x) as c_int;
            if d != 0 {
                return d;
            }
        }
        a = unsafe { a.add(1) };
        b = unsafe { b.add(1) };
    }
}

/// `sqlite3_strnicmp`: like [`sqlite3_stricmp`] but compares at most `n` bytes.
/// Ported from `sqlite3_strnicmp`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strnicmp(
    left: *const c_char,
    right: *const c_char,
    n: c_int,
) -> c_int {
    if left.is_null() {
        return if right.is_null() { 0 } else { -1 };
    }
    if right.is_null() {
        return 1;
    }
    let mut a = left as *const u8;
    let mut b = right as *const u8;
    let mut n = n;
    while n > 0 {
        let ca = unsafe { *a };
        if ca == 0 || upper_to_lower(ca) != upper_to_lower(unsafe { *b }) {
            break;
        }
        a = unsafe { a.add(1) };
        b = unsafe { b.add(1) };
        n -= 1;
    }
    if n <= 0 {
        0
    } else {
        upper_to_lower(unsafe { *a }) as c_int - upper_to_lower(unsafe { *b }) as c_int
    }
}

/// `sqlite3_strlike(P, S, esc)`: 0 if `S` matches the `LIKE` pattern `P` (with
/// `esc` as the escape character, or none when `esc == 0`), non-zero otherwise.
/// `LIKE` is case-insensitive over ASCII, matching SQLite.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strlike(
    glob: *const c_char,
    str: *const c_char,
    esc: c_uint,
) -> c_int {
    if glob.is_null() || str.is_null() {
        return 1;
    }
    let pattern = unsafe { CStr::from_ptr(glob) }.to_bytes();
    let text = unsafe { CStr::from_ptr(str) }.to_bytes();
    let escape = if esc == 0 {
        None
    } else {
        core::char::from_u32(esc)
    };
    if crate::func::ops::like_match_escape_bytes(pattern, text, escape, false) {
        0
    } else {
        1
    }
}

/// `sqlite3_strglob(P, S)`: 0 if `S` matches the `GLOB` pattern `P`, non-zero
/// otherwise.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_strglob(glob: *const c_char, str: *const c_char) -> c_int {
    if glob.is_null() || str.is_null() {
        return 1;
    }
    let pattern = unsafe { CStr::from_ptr(glob) }.to_bytes();
    let text = unsafe { CStr::from_ptr(str) }.to_bytes();
    if crate::func::ops::glob_match_bytes(pattern, text) {
        0
    } else {
        1
    }
}

// --- 64-bit bind/result variants and value/result extras ----------------------

/// 64-bit-length form of [`sqlite3_bind_text`] (the `encoding` byte is accepted
/// for signature compatibility; only UTF-8 text is stored).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_text64(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    text: *const c_char,
    n_byte: c_ulonglong,
    destructor: isize,
    _encoding: c_uchar,
) -> c_int {
    let n = clamp_len_i64(n_byte);
    if n < 0 {
        return SQLITE_TOOBIG;
    }
    unsafe { sqlite3_bind_text(stmt, idx, text, n, destructor) }
}

/// 64-bit-length form of [`sqlite3_bind_blob`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_blob64(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    data: *const c_void,
    n_byte: c_ulonglong,
    destructor: isize,
) -> c_int {
    let n = clamp_len_i64(n_byte);
    if n < 0 {
        return SQLITE_TOOBIG;
    }
    unsafe { sqlite3_bind_blob(stmt, idx, data, n, destructor) }
}

/// 64-bit-length form of [`sqlite3_bind_zeroblob`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_zeroblob64(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    n: c_ulonglong,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    if n > CAPI_MAX_BLOB_LEN as c_ulonglong {
        return SQLITE_TOOBIG;
    }
    bind_at(
        unsafe { &mut *stmt },
        idx,
        Value::Blob(alloc::vec![0u8; n as usize]),
    )
}

/// 64-bit-length form of [`sqlite3_result_text`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_text64(
    ctx: *mut sqlite3_context,
    text: *const c_char,
    n_byte: c_ulonglong,
    destructor: isize,
    _encoding: c_uchar,
) {
    let n = clamp_len_i64(n_byte);
    if n < 0 {
        unsafe { sqlite3_result_error_toobig(ctx) };
        return;
    }
    unsafe { sqlite3_result_text(ctx, text, n, destructor) };
}

/// 64-bit-length form of [`sqlite3_result_blob`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_blob64(
    ctx: *mut sqlite3_context,
    data: *const c_void,
    n_byte: c_ulonglong,
    destructor: isize,
) {
    let n = clamp_len_i64(n_byte);
    if n < 0 {
        unsafe { sqlite3_result_error_toobig(ctx) };
        return;
    }
    unsafe { sqlite3_result_blob(ctx, data, n, destructor) };
}

/// 64-bit-length form of [`sqlite3_result_zeroblob`] (returns a result code).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_zeroblob64(
    ctx: *mut sqlite3_context,
    n: c_ulonglong,
) -> c_int {
    if n > CAPI_MAX_BLOB_LEN as c_ulonglong {
        if let Some(c) = unsafe { ctx.as_mut() } {
            c.error = Some(String::from("string or blob too big"));
        }
        return SQLITE_TOOBIG;
    }
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.result = Value::Blob(alloc::vec![0u8; n as usize]);
    }
    SQLITE_OK
}

/// Set the function result to an out-of-range-length error
/// (`sqlite3_result_error_toobig`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error_toobig(ctx: *mut sqlite3_context) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.error = Some(String::from("string or blob too big"));
    }
}

/// Set the function result to an out-of-memory error
/// (`sqlite3_result_error_nomem`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error_nomem(ctx: *mut sqlite3_context) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.error = Some(String::from("out of memory"));
    }
}

/// Set the function result to an error carrying the English text of result code
/// `err_code` (`sqlite3_result_error_code`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_error_code(ctx: *mut sqlite3_context, err_code: c_int) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        let msg = unsafe { CStr::from_ptr(sqlite3_errstr(err_code)) }
            .to_string_lossy()
            .into_owned();
        c.error = Some(msg);
    }
}

/// `sqlite3_value_numeric_type`: apply numeric affinity to a text value in place
/// (an integer-looking text becomes `INTEGER`, a real-looking one `FLOAT`) and
/// return the value's resulting fundamental type. Non-text values are unchanged.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_numeric_type(v: *mut sqlite3_value) -> c_int {
    let Some(v) = (unsafe { v.as_mut() }) else {
        return SQLITE_NULL;
    };
    if matches!(v.v, Value::Text(_))
        && let Some(n) = crate::func::ops::to_number_strict(&v.v)
    {
        v.v = n;
    }
    value_type(&v.v)
}

/// Clamp a C `sqlite3_uint64` byte length to an `int`, returning -1 (→ TOOBIG)
/// when it exceeds `SQLITE_MAX_LENGTH`.
#[inline]
fn clamp_len_i64(n: c_ulonglong) -> c_int {
    if n > CAPI_MAX_BLOB_LEN as c_ulonglong {
        -1
    } else {
        n as c_int
    }
}

// --- introspection: expanded_sql / stmt_isexplain / next_stmt -----------------

/// Render a bound value as the SQL literal `sqlite3_expanded_sql` substitutes:
/// an integer verbatim, a real via graphite's round-trip formatting, text
/// single-quoted with `''` escaping, a blob as lowercase `x'..'`, and NULL as the
/// bare word `NULL` — matching SQLite's `sqlite3VdbeExpandSql`.
fn expand_literal(v: &Value) -> String {
    match v {
        Value::Null => String::from("NULL"),
        Value::Integer(i) => format!("{i}"),
        Value::Real(r) => crate::func::ops::format_real(*r),
        Value::Text(s) => {
            // SQLite reads the text as a C string, so an embedded NUL truncates.
            let s = s.split('\0').next().unwrap_or("");
            format!("'{}'", s.replace('\'', "''"))
        }
        Value::Blob(b) => {
            let mut out = String::with_capacity(b.len() * 2 + 3);
            out.push_str("x'");
            for byte in b {
                out.push_str(&format!("{byte:02x}"));
            }
            out.push('\'');
            out
        }
    }
}

/// The value bound to SQLite parameter `idx` (1-based) of `stmt`, or NULL when the
/// index is unknown or the parameter is unbound.
fn bound_value(stmt: &sqlite3_stmt, idx: usize) -> Value {
    match stmt.param_names.get(idx - 1).map(named_slot) {
        Some(Some(name)) => stmt
            .params
            .named
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .unwrap_or(Value::Null),
        Some(None) => stmt
            .params
            .positional
            .get(idx - 1)
            .cloned()
            .unwrap_or(Value::Null),
        None => Value::Null,
    }
}

/// `sqlite3_expanded_sql`: the statement's SQL with every bound parameter replaced
/// by its value as a SQL literal (an unbound parameter becomes `NULL`). Returns a
/// heap C string the caller releases with `sqlite3_free`. The tokenizer mirrors
/// `scan_params` so the parameter numbering matches exactly.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_expanded_sql(stmt: *mut sqlite3_stmt) -> *mut c_char {
    if stmt.is_null() {
        return core::ptr::null_mut();
    }
    let stmt = unsafe { &*stmt };
    let sql = stmt.sql.as_str();
    let b = sql.as_bytes();
    let mut i = 0usize;
    let mut last = 0usize;
    let mut next_auto = 1usize;
    // Mirror of `scan_params`' slot table so numbering stays identical.
    let mut slots: Vec<Option<String>> = Vec::new();
    let ensure = |slots: &mut Vec<Option<String>>, num: usize| {
        if num > slots.len() {
            slots.resize(num, None);
        }
    };
    let mut out = String::with_capacity(sql.len());
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() {
                    if b[i] == q {
                        if i + 1 < b.len() && b[i + 1] == q {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'-' if i + 1 < b.len() && b[i + 1] == b'-' => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if i + 1 < b.len() && b[i + 1] == b'*' => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            b'?' => {
                let tok_start = i;
                i += 1;
                let start = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                let idx = if i > start {
                    match sql[start..i].parse::<usize>() {
                        Ok(num) if num > 0 => {
                            ensure(&mut slots, num);
                            next_auto = next_auto.max(num + 1);
                            num
                        }
                        _ => continue,
                    }
                } else {
                    ensure(&mut slots, next_auto);
                    let n = next_auto;
                    next_auto += 1;
                    n
                };
                out.push_str(&sql[last..tok_start]);
                out.push_str(&expand_literal(&bound_value(stmt, idx)));
                last = i;
            }
            b':' | b'@' | b'$' => {
                let tok_start = i;
                i += 1;
                let nstart = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                if i > nstart {
                    let name = &sql[tok_start..i];
                    let idx =
                        if let Some(pos) = slots.iter().position(|s| s.as_deref() == Some(name)) {
                            pos + 1
                        } else {
                            ensure(&mut slots, next_auto);
                            slots[next_auto - 1] = Some(name.to_string());
                            let n = next_auto;
                            next_auto += 1;
                            n
                        };
                    out.push_str(&sql[last..tok_start]);
                    out.push_str(&expand_literal(&bound_value(stmt, idx)));
                    last = i;
                }
            }
            _ => i += 1,
        }
    }
    out.push_str(&sql[last..]);
    let end = out.find('\0').unwrap_or(out.len());
    heap_cstr(&out.as_bytes()[..end])
}

/// Case-insensitive check that `s` begins with the ASCII keyword `kw` on a word
/// boundary (the following byte, if any, is not alphanumeric or `_`).
fn starts_with_kw(s: &str, kw: &str) -> bool {
    let sb = s.as_bytes();
    let kb = kw.as_bytes();
    if sb.len() < kb.len() {
        return false;
    }
    if !sb[..kb.len()]
        .iter()
        .zip(kb)
        .all(|(a, b)| upper_to_lower(*a) == upper_to_lower(*b))
    {
        return false;
    }
    match sb.get(kb.len()) {
        Some(c) => !(c.is_ascii_alphanumeric() || *c == b'_'),
        None => true,
    }
}

/// `sqlite3_stmt_isexplain`: 2 for an `EXPLAIN QUERY PLAN`, 1 for a plain
/// `EXPLAIN`, else 0. Decided from the statement text (leading keyword past any
/// whitespace/comments, case-insensitive).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_isexplain(stmt: *mut sqlite3_stmt) -> c_int {
    if stmt.is_null() {
        return 0;
    }
    let s = strip_ws_comments(&unsafe { &*stmt }.sql);
    if !starts_with_kw(s, "EXPLAIN") {
        return 0;
    }
    let rest = strip_ws_comments(&s[7..]);
    if starts_with_kw(rest, "QUERY") {
        let rest2 = strip_ws_comments(&rest[5..]);
        if starts_with_kw(rest2, "PLAN") {
            return 2;
        }
    }
    1
}

/// `sqlite3_next_stmt`: iterate the connection's live prepared statements. With a
/// NULL `p_stmt` returns the first; otherwise the one after `p_stmt`; NULL at the
/// end (or if `p_stmt` is not one of `db`'s statements).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_next_stmt(
    db: *mut sqlite3,
    p_stmt: *mut sqlite3_stmt,
) -> *mut sqlite3_stmt {
    if db.is_null() {
        return core::ptr::null_mut();
    }
    let db = unsafe { &*db };
    if p_stmt.is_null() {
        return db.stmts.first().copied().unwrap_or(core::ptr::null_mut());
    }
    match db.stmts.iter().position(|&p| p == p_stmt) {
        Some(i) => db
            .stmts
            .get(i + 1)
            .copied()
            .unwrap_or(core::ptr::null_mut()),
        None => core::ptr::null_mut(),
    }
}

/// `sqlite3_db_filename`: the filename of database `z_db_name` (`main` etc.),
/// `""` for a temp/in-memory database, or NULL for an unknown schema name. The
/// returned pointer is stable for the connection's lifetime.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_filename(
    db: *mut sqlite3,
    z_db_name: *const c_char,
) -> *const c_char {
    if db.is_null() {
        return core::ptr::null();
    }
    let db = unsafe { &*db };
    // Only the `main` (and its alias, the NULL name) schema is tracked here.
    let name = unsafe { cstr(z_db_name) };
    if db.filename.is_empty() {
        // (A failed open has no database.)
        core::ptr::null()
    } else if z_db_name.is_null() || name.eq_ignore_ascii_case("main") {
        db.filename.as_ptr().cast()
    } else {
        core::ptr::null()
    }
}

/// `sqlite3_db_readonly`: 1 if database `z_db_name` (`main` when NULL) is
/// read-only (opened with `SQLITE_OPEN_READONLY`, or attached by such a
/// connection), 0 if read-write, -1 if no database of that name is open.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_readonly(db: *mut sqlite3, z_db_name: *const c_char) -> c_int {
    if db.is_null() {
        return -1;
    }
    let db = unsafe { &*db };
    let name = if z_db_name.is_null() {
        "main"
    } else {
        unsafe { cstr(z_db_name) }
    };
    if db.filename.is_empty() {
        // (A failed open has no database.)
        return -1;
    }
    match db.conn.db_readonly(name) {
        Some(ro) => ro as c_int,
        None => -1,
    }
}

/// `sqlite3_txn_state`: the transaction state of schema `z_schema` (or the whole
/// connection when NULL). Approximated from autocommit mode: `SQLITE_TXN_NONE` in
/// autocommit, else `SQLITE_TXN_WRITE` (this shim does not distinguish a
/// read-only open transaction from a writing one, so an in-transaction connection
/// is always reported as WRITE).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_txn_state(db: *mut sqlite3, _z_schema: *const c_char) -> c_int {
    if db.is_null() {
        return -1;
    }
    if unsafe { &*db }.conn.is_autocommit() {
        SQLITE_TXN_NONE
    } else {
        SQLITE_TXN_WRITE
    }
}

// --- sqlite3_value / bind / result extras -------------------------------------

/// `sqlite3_column_value`: a protected `sqlite3_value*` for result column `col`,
/// owned by the statement and valid until the next `step`/`reset`/`finalize`.
/// NULL when no row is current or the column is out of range.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_column_value(
    stmt: *mut sqlite3_stmt,
    col: c_int,
) -> *mut sqlite3_value {
    if stmt.is_null() || col < 0 {
        return core::ptr::null_mut();
    }
    let stmt = unsafe { &mut *stmt };
    let v = match stmt_cell(stmt, col) {
        Some(v) => v.clone(),
        None => return core::ptr::null_mut(),
    };
    let idx = col as usize;
    if stmt.value_scratch.len() <= idx {
        stmt.value_scratch.resize_with(idx + 1, || None);
    }
    // Own it in the per-column scratch (a `Box` keeps a stable address across any
    // Vec growth); hand back a pointer into that heap allocation.
    stmt.value_scratch[idx] = Some(Box::new(sqlite3_value { v, scratch: None }));
    stmt.value_scratch[idx]
        .as_deref_mut()
        .map(|b| b as *mut sqlite3_value)
        .unwrap_or(core::ptr::null_mut())
}

/// `sqlite3_bind_value`: bind parameter `idx` from a `sqlite3_value` (its inner
/// value is cloned).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_bind_value(
    stmt: *mut sqlite3_stmt,
    idx: c_int,
    val: *const sqlite3_value,
) -> c_int {
    if stmt.is_null() {
        return SQLITE_ERROR;
    }
    let v = match unsafe { val.as_ref() } {
        Some(v) => v.v.clone(),
        None => Value::Null,
    };
    bind_at(unsafe { &mut *stmt }, idx, v)
}

/// `sqlite3_value_dup`: a heap copy of `val` the caller releases with
/// [`sqlite3_value_free`]. NULL argument → NULL.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_dup(val: *const sqlite3_value) -> *mut sqlite3_value {
    match unsafe { val.as_ref() } {
        Some(v) => Box::into_raw(Box::new(sqlite3_value {
            v: v.v.clone(),
            scratch: None,
        })),
        None => core::ptr::null_mut(),
    }
}

/// `sqlite3_value_free`: release a value returned by [`sqlite3_value_dup`]. NULL is
/// a no-op.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_value_free(val: *mut sqlite3_value) {
    if !val.is_null() {
        drop(unsafe { Box::from_raw(val) });
    }
}

/// `sqlite3_result_value`: set the function result from a `sqlite3_value` (its
/// inner value is cloned).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_value(
    ctx: *mut sqlite3_context,
    val: *const sqlite3_value,
) {
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.result = match unsafe { val.as_ref() } {
            Some(v) => v.v.clone(),
            None => Value::Null,
        };
    }
}

// --- limits / memory / mutex (no-op or trivially-correct stubs) ----------------

/// `sqlite3_limit`: query (and, for `new_val >= 0`, change) run-time limit `id`,
/// returning its prior value — forwarded to [`Connection::limit`], which clamps
/// to the hard bound and enforces the limits graphitesql implements. An unknown
/// id (or a NULL handle) returns -1.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_limit(db: *mut sqlite3, id: c_int, new_val: c_int) -> c_int {
    if db.is_null() {
        return -1;
    }
    unsafe { &*db }.conn.limit(id, new_val)
}

/// `sqlite3_soft_heap_limit64`: this shim tracks no allocations and enforces no
/// heap limit, so it always reports the prior limit as 0.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_soft_heap_limit64(_n: c_longlong) -> c_longlong {
    0
}

/// `sqlite3_hard_heap_limit64`: as [`sqlite3_soft_heap_limit64`], always 0.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_hard_heap_limit64(_n: c_longlong) -> c_longlong {
    0
}

/// `sqlite3_memory_used`: this shim does not track its allocations, so it reports
/// 0 bytes outstanding.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_memory_used() -> c_longlong {
    0
}

/// `sqlite3_memory_highwater`: as [`sqlite3_memory_used`], always 0 (the reset
/// flag is ignored).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_memory_highwater(_reset_flag: c_int) -> c_longlong {
    0
}

/// An opaque mutex handle. This shim is single-threaded per connection and holds
/// no real mutex, so the type is zero-sized and the handle is a shared sentinel.
pub struct sqlite3_mutex {
    _private: [u8; 0],
}

/// `sqlite3_mutex_alloc`: return a non-NULL sentinel handle (this shim performs no
/// real locking, so every id maps to the same dangling sentinel, which the
/// enter/leave/try/free no-ops accept without dereferencing).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_mutex_alloc(_id: c_int) -> *mut sqlite3_mutex {
    core::ptr::NonNull::<sqlite3_mutex>::dangling().as_ptr()
}

/// `sqlite3_mutex_free`: no-op (the sentinel owns nothing).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_mutex_free(_m: *mut sqlite3_mutex) {}

/// `sqlite3_mutex_enter`: no-op (single-threaded shim).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_mutex_enter(_m: *mut sqlite3_mutex) {}

/// `sqlite3_mutex_leave`: no-op (single-threaded shim).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_mutex_leave(_m: *mut sqlite3_mutex) {}

/// `sqlite3_mutex_try`: always succeeds (`SQLITE_OK`) — the lock is never held.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_mutex_try(_m: *mut sqlite3_mutex) -> c_int {
    SQLITE_OK
}

// --- heap (sqlite3_malloc family) ----------------------------------------------
//
// Every buffer this library hands to a caller for release with `sqlite3_free`
// comes from `sqlite3_malloc64`: a 16-byte header recording the usable size
// precedes the returned pointer, so `sqlite3_free`/`sqlite3_realloc`/
// `sqlite3_msize` can reconstruct the allocation layout.

const HEAP_HDR: usize = 16;

fn heap_layout(n: usize) -> Option<std::alloc::Layout> {
    std::alloc::Layout::from_size_align(n.checked_add(HEAP_HDR)?, HEAP_HDR).ok()
}

/// `sqlite3_malloc64`: `n` bytes (NULL for `n == 0` or on failure).
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_malloc64(n: u64) -> *mut c_void {
    if n == 0 || n > i64::MAX as u64 {
        return core::ptr::null_mut();
    }
    let Some(layout) = heap_layout(n as usize) else {
        return core::ptr::null_mut();
    };
    // SAFETY: the layout has a non-zero size.
    let base = unsafe { std::alloc::alloc(layout) };
    if base.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `base` is valid for HEAP_HDR + n bytes and 16-aligned.
    unsafe {
        (base as *mut usize).write(n as usize);
        base.add(HEAP_HDR) as *mut c_void
    }
}

/// `sqlite3_malloc`: as [`sqlite3_malloc64`]; a non-positive size yields NULL.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_malloc(n: c_int) -> *mut c_void {
    if n <= 0 {
        return core::ptr::null_mut();
    }
    sqlite3_malloc64(n as u64)
}

/// `sqlite3_msize`: the usable size of a buffer from [`sqlite3_malloc64`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_msize(p: *mut c_void) -> u64 {
    if p.is_null() {
        return 0;
    }
    // SAFETY: `p` came from `sqlite3_malloc64`, which stores the size in the
    // header immediately before it.
    unsafe { ((p as *mut u8).sub(HEAP_HDR) as *const usize).read() as u64 }
}

/// Free memory handed to the caller by this library (`sqlite3_malloc64`
/// buffers: error messages, `sqlite3_expanded_sql`, `sqlite3_str_finish`,
/// `sqlite3_serialize`, ...).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_free(p: *mut c_void) {
    if p.is_null() {
        return;
    }
    // SAFETY: as in `sqlite3_msize`; the layout is rebuilt from the header.
    unsafe {
        let base = (p as *mut u8).sub(HEAP_HDR);
        let n = (base as *const usize).read();
        if let Some(layout) = heap_layout(n) {
            std::alloc::dealloc(base, layout);
        }
    }
}

/// `sqlite3_realloc64`: resize `p` to `n` bytes (malloc when `p` is NULL, free
/// and return NULL when `n` is 0).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_realloc64(p: *mut c_void, n: u64) -> *mut c_void {
    if p.is_null() {
        return sqlite3_malloc64(n);
    }
    if n == 0 {
        unsafe { sqlite3_free(p) };
        return core::ptr::null_mut();
    }
    let q = sqlite3_malloc64(n);
    if q.is_null() {
        return q;
    }
    // SAFETY: both buffers are valid for the copied length.
    unsafe {
        let old = sqlite3_msize(p) as usize;
        core::ptr::copy_nonoverlapping(p as *const u8, q as *mut u8, old.min(n as usize));
        sqlite3_free(p);
    }
    q
}

/// `sqlite3_realloc`: as [`sqlite3_realloc64`]; a negative size frees.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_realloc(p: *mut c_void, n: c_int) -> *mut c_void {
    unsafe { sqlite3_realloc64(p, n.max(0) as u64) }
}

/// A NUL-terminated copy of `bytes` in a `sqlite3_malloc64` buffer.
fn heap_cstr(bytes: &[u8]) -> *mut c_char {
    let p = sqlite3_malloc64(bytes.len() as u64 + 1) as *mut u8;
    if !p.is_null() {
        // SAFETY: `p` holds len+1 bytes.
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            *p.add(bytes.len()) = 0;
        }
    }
    p as *mut c_char
}

// --- sqlite3_incomplete -----------------------------------------------------------

/// `sqlite3_incomplete`: `SQLITE_OK` (0) for complete input, `SQLITE_EMPTY`
/// (16) for whitespace/comments only, `SQLITE_MISUSE` for NULL, otherwise a
/// packed description of what would complete the input (see
/// `util::complete::incomplete`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_incomplete(sql: *const c_char) -> i64 {
    if sql.is_null() {
        return SQLITE_MISUSE as i64;
    }
    // SAFETY: `sql` is a NUL-terminated string per the API contract.
    let bytes = unsafe { CStr::from_ptr(sql) }.to_bytes();
    crate::util::complete::incomplete(bytes)
}

// --- sqlite3_str ------------------------------------------------------------------

/// A dynamic string (`sqlite3_str*`). Only the non-variadic methods exist
/// (`sqlite3_str_appendf`/`vappendf` need C varargs).
pub struct sqlite3_str {
    buf: Vec<u8>,
    err: c_int,
}

/// `sqlite3_str_new`: a new, empty dynamic string.
#[unsafe(no_mangle)]
pub extern "C" fn sqlite3_str_new(_db: *mut sqlite3) -> *mut sqlite3_str {
    Box::into_raw(Box::new(sqlite3_str {
        buf: Vec::new(),
        err: SQLITE_OK,
    }))
}

/// `sqlite3_str_append`: append `n` bytes of `z`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_append(p: *mut sqlite3_str, z: *const c_char, n: c_int) {
    let Some(s) = (unsafe { p.as_mut() }) else {
        return;
    };
    if z.is_null() || n <= 0 || s.err != SQLITE_OK {
        return;
    }
    // SAFETY: the caller guarantees `z` holds `n` bytes.
    s.buf
        .extend_from_slice(unsafe { core::slice::from_raw_parts(z as *const u8, n as usize) });
}

/// `sqlite3_str_appendall`: append the NUL-terminated string `z`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_appendall(p: *mut sqlite3_str, z: *const c_char) {
    let Some(s) = (unsafe { p.as_mut() }) else {
        return;
    };
    if z.is_null() || s.err != SQLITE_OK {
        return;
    }
    // SAFETY: `z` is NUL-terminated.
    s.buf
        .extend_from_slice(unsafe { CStr::from_ptr(z) }.to_bytes());
}

/// `sqlite3_str_appendchar`: append `n` copies of `c`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_appendchar(p: *mut sqlite3_str, n: c_int, c: c_char) {
    let Some(s) = (unsafe { p.as_mut() }) else {
        return;
    };
    if n > 0 && s.err == SQLITE_OK {
        s.buf.extend(core::iter::repeat_n(c as u8, n as usize));
    }
}

/// `sqlite3_str_reset`: discard the accumulated text.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_reset(p: *mut sqlite3_str) {
    if let Some(s) = unsafe { p.as_mut() } {
        s.buf.clear();
    }
}

/// `sqlite3_str_truncate`: shorten the text to `n` bytes (no-op if longer).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_truncate(p: *mut sqlite3_str, n: c_int) {
    if let Some(s) = unsafe { p.as_mut() }
        && n >= 0
        && (n as usize) < s.buf.len()
    {
        s.buf.truncate(n as usize);
    }
}

/// `sqlite3_str_errcode`: the sticky error (`SQLITE_OK` here).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_errcode(p: *mut sqlite3_str) -> c_int {
    match unsafe { p.as_ref() } {
        Some(s) => s.err,
        None => SQLITE_NOMEM,
    }
}

/// `sqlite3_str_length`: the accumulated length in bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_length(p: *mut sqlite3_str) -> c_int {
    unsafe { p.as_ref() }.map_or(0, |s| s.buf.len() as c_int)
}

/// `sqlite3_str_value`: a pointer to the current NUL-terminated text, valid
/// until the next change to the string; NULL if nothing has been appended.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_value(p: *mut sqlite3_str) -> *mut c_char {
    let Some(s) = (unsafe { p.as_mut() }) else {
        return core::ptr::null_mut();
    };
    if s.buf.is_empty() {
        return core::ptr::null_mut();
    }
    s.buf.push(0);
    let ptr = s.buf.as_mut_ptr() as *mut c_char;
    s.buf.pop();
    ptr
}

/// `sqlite3_str_finish`: destroy the object, returning its text in a
/// `sqlite3_malloc64` buffer (NULL if empty).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_finish(p: *mut sqlite3_str) -> *mut c_char {
    if p.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: `p` came from `sqlite3_str_new`.
    let s = unsafe { Box::from_raw(p) };
    if s.buf.is_empty() || s.err != SQLITE_OK {
        return core::ptr::null_mut();
    }
    heap_cstr(&s.buf)
}

/// `sqlite3_str_free`: destroy the object and its text.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_str_free(p: *mut sqlite3_str) {
    if !p.is_null() {
        // SAFETY: `p` came from `sqlite3_str_new`.
        drop(unsafe { Box::from_raw(p) });
    }
}

/// `sqlite3_result_str` flags.
pub const SQLITE_COPY: c_int = 0;
pub const SQLITE_XFER: c_int = 1;
pub const SQLITE_FINISH: c_int = 2;

/// `sqlite3_result_str`: make the dynamic string the function result.
/// `SQLITE_COPY` leaves it unchanged, `SQLITE_XFER` resets it, and
/// `SQLITE_FINISH` also frees it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_result_str(
    ctx: *mut sqlite3_context,
    p: *mut sqlite3_str,
    flags: c_int,
) {
    let Some(s) = (unsafe { p.as_mut() }) else {
        if let Some(c) = unsafe { ctx.as_mut() } {
            c.error = Some(String::from("out of memory"));
        }
        return;
    };
    if let Some(c) = unsafe { ctx.as_mut() } {
        c.result = Value::Text(String::from_utf8_lossy(&s.buf).into_owned().into());
    }
    match flags {
        SQLITE_XFER => s.buf.clear(),
        SQLITE_FINISH => unsafe { sqlite3_str_free(p) },
        _ => {}
    }
}

// --- serialize / deserialize ----------------------------------------------------

pub const SQLITE_SERIALIZE_NOCOPY: c_uint = 0x001;
pub const SQLITE_DESERIALIZE_FREEONCLOSE: c_uint = 1;
pub const SQLITE_DESERIALIZE_RESIZEABLE: c_uint = 2;
pub const SQLITE_DESERIALIZE_READONLY: c_uint = 4;

fn is_main_schema(schema: *const c_char) -> bool {
    schema.is_null() || unsafe { CStr::from_ptr(schema) }.to_bytes() == b"main"
}

/// `sqlite3_serialize`: the database image of schema `main` in a
/// `sqlite3_malloc64` buffer. Returns NULL (with `*piSize` = -1) for another
/// schema or when the image cannot be read (an I/O error), and NULL with the
/// size set for `SQLITE_SERIALIZE_NOCOPY` (no in-memory image to share).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_serialize(
    db: *mut sqlite3,
    schema: *const c_char,
    pi_size: *mut i64,
    flags: c_uint,
) -> *mut u8 {
    unsafe {
        if !pi_size.is_null() {
            *pi_size = -1;
        }
    }
    let Some(db) = (unsafe { db.as_mut() }) else {
        return core::ptr::null_mut();
    };
    if !is_main_schema(schema) {
        return core::ptr::null_mut();
    }
    let Ok(bytes) = db.conn.serialize() else {
        return core::ptr::null_mut();
    };
    unsafe {
        if !pi_size.is_null() {
            *pi_size = bytes.len() as i64;
        }
    }
    if flags & SQLITE_SERIALIZE_NOCOPY != 0 || bytes.is_empty() {
        return core::ptr::null_mut();
    }
    let p = sqlite3_malloc64(bytes.len() as u64) as *mut u8;
    if !p.is_null() {
        // SAFETY: `p` holds bytes.len() bytes.
        unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
    }
    p
}

/// `sqlite3_deserialize`: replace schema `main` with the `sz_db`-byte image at
/// `data` (copied). `SQLITE_DESERIALIZE_FREEONCLOSE` frees `data` here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_deserialize(
    db: *mut sqlite3,
    schema: *const c_char,
    data: *mut u8,
    sz_db: i64,
    _sz_buf: i64,
    flags: c_uint,
) -> c_int {
    let Some(db) = (unsafe { db.as_mut() }) else {
        return SQLITE_MISUSE;
    };
    let rc = if !is_main_schema(schema) || data.is_null() || sz_db < 0 {
        SQLITE_ERROR
    } else {
        // SAFETY: the caller guarantees `data` holds `sz_db` bytes.
        let image = unsafe { core::slice::from_raw_parts(data, sz_db as usize) };
        match Connection::deserialize(image) {
            Ok(c) => {
                db.conn = c;
                SQLITE_OK
            }
            Err(e) => {
                db.errmsg = CString::new(e.to_string()).ok();
                SQLITE_ERROR
            }
        }
    };
    if flags & SQLITE_DESERIALIZE_FREEONCLOSE != 0 {
        unsafe { sqlite3_free(data as *mut c_void) };
    }
    rc
}

// --- sqlite3_db_config ------------------------------------------------------------

pub const SQLITE_DBCONFIG_MAINDBNAME: c_int = 1000;
pub const SQLITE_DBCONFIG_LOOKASIDE: c_int = 1001;
pub const SQLITE_DBCONFIG_FP_DIGITS: c_int = 1023;
pub const SQLITE_DBCONFIG_VDBE_TRACE: c_int = 1024;

/// `sqlite3_db_config` for the `int, int*` boolean options
/// (`SQLITE_DBCONFIG_ENABLE_FKEY` .. `SQLITE_DBCONFIG_ENABLE_COMMENTS`): each
/// setting is remembered per connection and reported back through `p_res`.
/// `SQLITE_DBCONFIG_FP_DIGITS` is a deliberate no-op that returns
/// `SQLITE_ERROR` (as in 3.55), and `SQLITE_DBCONFIG_VDBE_TRACE` — available
/// only in debug builds of SQLite — is likewise `SQLITE_ERROR`.
///
/// The C prototype is variadic; Rust cannot define a variadic function on
/// stable, so this takes the `(int, int*)` pair as fixed parameters. On the
/// System V x86-64, AAPCS64 (non-Apple) and Windows x64 calling conventions
/// integer/pointer variadic arguments are passed exactly like fixed ones, so
/// callers of the variadic prototype interoperate.
#[cfg(not(target_vendor = "apple"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_db_config(
    db: *mut sqlite3,
    op: c_int,
    onoff: c_int,
    p_res: *mut c_int,
) -> c_int {
    let Some(db) = (unsafe { db.as_mut() }) else {
        return SQLITE_MISUSE;
    };
    if !(1002..=1022).contains(&op) {
        return SQLITE_ERROR;
    }
    let bit = 1u32 << (op - 1002);
    // SQLITE_DBCONFIG_WRITABLE_SCHEMA is `PRAGMA writable_schema`.
    if op == 1011 {
        if onoff >= 0 {
            db.conn.set_writable_schema(onoff > 0);
        }
        if !p_res.is_null() {
            unsafe { *p_res = db.conn.writable_schema() as c_int };
        }
        return SQLITE_OK;
    }
    if onoff > 0 {
        db.dbconfig |= bit;
    } else if onoff == 0 {
        db.dbconfig &= !bit;
    }
    // SQLITE_DBCONFIG_STMT_SCANSTATUS: sqlite3_stmt_scanstatus() counters.
    if op == 1018 {
        db.conn.set_stmt_scanstatus(db.dbconfig & bit != 0);
    }
    // SQLITE_DBCONFIG_TRIGGER_EQP: EXPLAIN QUERY PLAN lists trigger plans.
    if op == 1008 {
        db.conn.set_trigger_eqp(db.dbconfig & bit != 0);
    }
    // SQLITE_DBCONFIG_DEFENSIVE is enforced by the engine.
    if op == 1010 {
        db.conn.set_defensive(db.dbconfig & bit != 0);
    }
    // SQLITE_DBCONFIG_DQS_DML (1013) / _DQS_DDL (1014): double-quoted string
    // literals, also enforced by the engine.
    if op == 1013 {
        db.conn.set_dqs_dml(db.dbconfig & bit != 0);
    }
    if op == 1014 {
        db.conn.set_dqs_ddl(db.dbconfig & bit != 0);
    }
    if !p_res.is_null() {
        unsafe { *p_res = (db.dbconfig & bit != 0) as c_int };
    }
    SQLITE_OK
}

/// The SQLite defaults of the boolean `SQLITE_DBCONFIG_*` options, one bit per
/// op starting at `SQLITE_DBCONFIG_ENABLE_FKEY` (1002): triggers, views,
/// double-quoted strings in DML/DDL, trusted schema, attach create/write and
/// comments are on by default.
const DBCONFIG_DEFAULTS: u32 = (1 << (1003 - 1002))
    | (1 << (1013 - 1002))
    | (1 << (1014 - 1002))
    | (1 << (1015 - 1002))
    | (1 << (1017 - 1002))
    | (1 << (1020 - 1002))
    | (1 << (1021 - 1002))
    | (1 << (1022 - 1002));

// --- sqlite3_stmt_scanstatus ------------------------------------------------

/// `SQLITE_SCANSTAT_NLOOP`.
pub const SQLITE_SCANSTAT_NLOOP: c_int = 0;
/// `SQLITE_SCANSTAT_NVISIT`.
pub const SQLITE_SCANSTAT_NVISIT: c_int = 1;
/// `SQLITE_SCANSTAT_EST`.
pub const SQLITE_SCANSTAT_EST: c_int = 2;
/// `SQLITE_SCANSTAT_NAME`.
pub const SQLITE_SCANSTAT_NAME: c_int = 3;
/// `SQLITE_SCANSTAT_EXPLAIN`.
pub const SQLITE_SCANSTAT_EXPLAIN: c_int = 4;
/// `SQLITE_SCANSTAT_SELECTID`.
pub const SQLITE_SCANSTAT_SELECTID: c_int = 5;
/// `SQLITE_SCANSTAT_PARENTID`.
pub const SQLITE_SCANSTAT_PARENTID: c_int = 6;
/// `SQLITE_SCANSTAT_NCYCLE` (an instruction count here: see
/// [`crate::vm::vdbe::scanstatus`]).
pub const SQLITE_SCANSTAT_NCYCLE: c_int = 7;
/// `SQLITE_SCANSTAT_COMPLEX`.
pub const SQLITE_SCANSTAT_COMPLEX: c_int = 1;

/// `sqlite3_stmt_scanstatus_v2` (vdbeapi.c): metric `op` of loop `i_scan`
/// of a statement prepared with `SQLITE_DBCONFIG_STMT_SCANSTATUS` on.
/// Returns 0 and writes `*p_out` (an `sqlite3_int64`, a `double`, a
/// `const char*` or an `int`, by `op`), or 1 if there is no such loop.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_scanstatus_v2(
    p_stmt: *mut sqlite3_stmt,
    i_scan: c_int,
    op: c_int,
    flags: c_int,
    p_out: *mut c_void,
) -> c_int {
    let Some(stmt) = (unsafe { p_stmt.as_mut() }) else {
        return 1;
    };
    if p_out.is_null() || !(SQLITE_SCANSTAT_NLOOP..=SQLITE_SCANSTAT_NCYCLE).contains(&op) {
        return 1;
    }
    let Some(scan) = stmt.scan.clone() else {
        // No `aScan[]`: only the whole-statement cycles, 0.
        if i_scan < 0 && op == SQLITE_SCANSTAT_NCYCLE {
            unsafe { *(p_out as *mut i64) = 0 };
            return 0;
        }
        return 1;
    };
    if i_scan < 0 {
        if op == SQLITE_SCANSTAT_NCYCLE {
            unsafe { *(p_out as *mut i64) = scan.total_cycles() };
            return 0;
        }
        return 1;
    }
    let complex = flags & SQLITE_SCANSTAT_COMPLEX != 0;
    let Some(e) = scan.entries(complex).into_iter().nth(i_scan as usize) else {
        return 1;
    };
    let mut text = |z: Option<String>| -> *const c_char {
        match z.and_then(|z| CString::new(z).ok()) {
            Some(c) => {
                let ptr = c.as_ptr();
                stmt.scan_scratch.push(c);
                ptr
            }
            None => core::ptr::null(),
        }
    };
    unsafe {
        match op {
            SQLITE_SCANSTAT_NLOOP => *(p_out as *mut i64) = e.n_loop,
            SQLITE_SCANSTAT_NVISIT => *(p_out as *mut i64) = e.n_visit,
            SQLITE_SCANSTAT_EST => *(p_out as *mut c_double) = e.est,
            SQLITE_SCANSTAT_NAME => *(p_out as *mut *const c_char) = text(e.name),
            SQLITE_SCANSTAT_EXPLAIN => *(p_out as *mut *const c_char) = text(e.explain),
            SQLITE_SCANSTAT_SELECTID => *(p_out as *mut c_int) = e.select_id,
            SQLITE_SCANSTAT_PARENTID => *(p_out as *mut c_int) = e.parent_id,
            _ => *(p_out as *mut i64) = e.n_cycle,
        }
    }
    0
}

/// `sqlite3_stmt_scanstatus`: [`sqlite3_stmt_scanstatus_v2`] without
/// `SQLITE_SCANSTAT_COMPLEX`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_scanstatus(
    p_stmt: *mut sqlite3_stmt,
    i_scan: c_int,
    op: c_int,
    p_out: *mut c_void,
) -> c_int {
    unsafe { sqlite3_stmt_scanstatus_v2(p_stmt, i_scan, op, 0, p_out) }
}

/// `sqlite3_stmt_scanstatus_reset`: zero the counters.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn sqlite3_stmt_scanstatus_reset(p_stmt: *mut sqlite3_stmt) {
    if let Some(stmt) = unsafe { p_stmt.as_mut() }
        && let Some(s) = &stmt.scan
    {
        s.reset();
    }
}
