//! `sqlite_stmt` (ext/misc/stmt.c, `SQLITE_ENABLE_STMTVTAB`): the eponymous
//! virtual table listing the connection's prepared statements, and the
//! per-connection state of the library's other miscellaneous modules
//! (`carray` bindings, the shell modules switch).
//!
//! graphitesql prepares a statement when it runs it: the "prepared
//! statements" of a connection are those running (a `query` / `execute`
//! call in progress, nested ones included) and those the C API holds
//! (`sqlite3_prepare` to `sqlite3_finalize`), newest first like
//! `sqlite3_next_stmt`. `ncol` and `ro` come from compiling the text again;
//! the counters graphitesql does not keep (`nscan`, `nsort`, `naidx`,
//! `nstep`, `reprep`, `mem`) read 0.

use super::vm_carray::CArray;
use crate::error::Result;
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// The connection settings the code generator reads for these modules
/// (shared with every `Parse` of the connection).
#[derive(Debug, Default)]
pub struct VmConnExt {
    /// The `sqlite3` shell's `completion` virtual table is registered on the
    /// connection.
    pub shell_modules: Cell<bool>,
    /// The `sqlite3` shell's `fsdir` virtual table is registered.
    pub shell_fsdir: Cell<bool>,
    /// `sqlite3CarrayRegister` ran: `carray` is in `db->aModule` (and so in
    /// `PRAGMA module_list`).
    pub carray_registered: Cell<bool>,
    /// The virtual tables whose `xCreate` ran on this connection, by
    /// `(database, lowercased name)`: SQLite keeps the object `xCreate`
    /// made connected, so the next statement that reaches the table does
    /// not run the constructor's prepare-time part again (see
    /// [`VtabModule::connect_prepare`](crate::vm::codegen::vtab::VtabModule::connect_prepare)).
    pub vtab_created: RefCell<Vec<(i32, String)>>,
    /// `db->mDbFlags & DBFLAG_Vacuum`: VACUUM's copy statements are being
    /// prepared (the transfer optimization needs no empty-destination
    /// test then).
    pub vacuum: Cell<bool>,
}

impl VmConnExt {
    /// Record that `xCreate` made table `name` of database `i_db`.
    pub fn created_set(&self, i_db: i32, name: &str) {
        let name = name.to_ascii_lowercase();
        let mut v = self.vtab_created.borrow_mut();
        if !v.iter().any(|(d, n)| *d == i_db && *n == name) {
            v.push((i_db, name));
        }
    }

    /// Whether `xCreate` made table `name` of database `i_db` (and it was
    /// not reached since), forgetting it.
    pub fn created_take(&self, i_db: i32, name: &str) -> bool {
        let mut v = self.vtab_created.borrow_mut();
        let n0 = v.len();
        v.retain(|(d, n)| !(*d == i_db && n.eq_ignore_ascii_case(name)));
        v.len() != n0
    }
}

/// A statement of the connection, for `sqlite_stmt`.
#[derive(Debug, Clone)]
pub struct LiveStmt {
    /// Registration id.
    pub id: u64,
    /// `sqlite3_sql()`.
    pub sql: String,
    /// `sqlite3_stmt_busy()`.
    pub busy: bool,
    /// `SQLITE_STMTSTATUS_RUN`.
    pub run: i64,
}

/// The state a [`Connection`](crate::Connection) keeps for the
/// miscellaneous modules.
#[derive(Debug, Default)]
pub struct ConnMisc {
    /// Shared with the code generator.
    pub ext: Rc<VmConnExt>,
    /// `pParse->explain` of the statement being compiled for an `EXPLAIN`
    /// (1) or `EXPLAIN QUERY PLAN` (2): unknown functions are allowed
    /// (`SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION`).
    pub explain: Cell<u8>,
    /// `SQLITE_DBCONFIG_TRIGGER_EQP` (`SQLITE_TriggerEQP`): `EXPLAIN QUERY
    /// PLAN` lists the trigger programs too.
    pub trigger_eqp: Cell<bool>,
    /// Called as a statement run on the write path (a `SELECT` whose
    /// virtual table writes, a `RETURNING`) yields each result row, which
    /// the write path otherwise only hands over once the statement is done
    /// (see [`Connection::set_row_hook`](crate::Connection::set_row_hook)).
    pub row_hook: RowHook,
    /// The arrays bound to parameters for `carray()`, by parameter number.
    pub carrays: RefCell<Vec<(i64, Rc<CArray>)>>,
    /// The statements of the connection, oldest first.
    pub stmts: RefCell<Vec<LiveStmt>>,
    /// The next [`LiveStmt::id`].
    pub next_stmt_id: Cell<u64>,
    /// The text buffers of statements that went away, reused by the next
    /// ones (a statement is registered at each run).
    pub spare_sql: RefCell<Vec<String>>,
    /// A C API statement is running: the `query` / `execute` calls it makes
    /// are not other statements.
    pub external: Cell<u32>,
    /// `Connection::execute_returning` is running a SELECT on the write
    /// path (one whose virtual table writes, see
    /// [`VTAB_SELECT_WRITES`](crate::vm::codegen::vtab::VTAB_SELECT_WRITES)).
    pub select_writes: Cell<bool>,
    /// The statement-expiry epoch (`sqlite3ExpirePreparedStatements`):
    /// bumped when the authorizer is set, so the internal statements the
    /// virtual tables cached are prepared — and authorized — again.
    pub stmt_epoch: Cell<u64>,
    /// The authorizer, while a statement already authorized runs with it
    /// detached (`Connection::without_authorizer`): the internal statements
    /// of its virtual tables still consult it.
    pub auth_detached: AuthStash,
    /// Where the callback lent to a virtual table came from: the attached
    /// slot (`true`) or [`auth_detached`](Self::auth_detached).
    pub auth_lent_attached: Cell<bool>,
    /// The statement `sqlite3_step` is running, already authorized by its
    /// `sqlite3_prepare` (and not expired since): the paths that run it
    /// replay these answers instead of consulting the authorizer again.
    pub preauth: RefCell<Option<PreAuth>>,
    /// A C API prepare compiles against the schema the connection has
    /// loaded, without checking the files' schema cookies first (SQLite
    /// checks them only when the compile fails, `schemaIsValid`).
    pub prep_no_sync: Cell<bool>,
    /// `SQLITE_DBCONFIG_STMT_SCANSTATUS` (`SQLITE_StmtScanStatus`).
    pub scan_status: Cell<bool>,
    /// The scan status of the last program compiled with it that ran.
    pub last_scan: RefCell<Option<Rc<crate::vm::vdbe::scanstatus::ScanState>>>,
}

/// See [`ConnMisc::preauth`].
#[derive(Debug, Default)]
pub struct PreAuth {
    /// The statement's text.
    pub sql: String,
    /// The authorizer's answers at prepare.
    pub answers: Vec<crate::vm::codegen::auth::AuthAnswer>,
    /// An `SQLITE_IGNORE` made the statement a no-op.
    pub noop: bool,
}

/// The [`ConnMisc::row_hook`] callback.
#[derive(Default)]
pub struct RowHook(pub RefCell<Option<Box<dyn FnMut()>>>);

impl core::fmt::Debug for RowHook {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("RowHook")
    }
}

/// A parked authorizer callback (see [`ConnMisc::auth_detached`]).
#[derive(Default)]
pub struct AuthStash(pub RefCell<Option<Box<crate::vm::codegen::auth::AuthFn>>>);

impl core::fmt::Debug for AuthStash {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(if self.0.borrow().is_some() {
            "AuthStash(Some)"
        } else {
            "AuthStash(None)"
        })
    }
}

impl ConnMisc {
    /// Call the [`row_hook`](Self::row_hook), if any (taken out for the
    /// call).
    pub fn row_hook_fire(&self) {
        let taken = self.row_hook.0.borrow_mut().take();
        if let Some(mut h) = taken {
            h();
            let mut slot = self.row_hook.0.borrow_mut();
            if slot.is_none() {
                *slot = Some(h);
            }
        }
    }

    /// Register a statement (`sqlite3_prepare`); returns its id.
    pub fn stmt_add(&self, sql: &str, busy: bool) -> u64 {
        let id = self.next_stmt_id.get() + 1;
        self.next_stmt_id.set(id);
        let mut text = self.spare_sql.borrow_mut().pop().unwrap_or_default();
        text.clear();
        text.push_str(sql);
        self.stmts.borrow_mut().push(LiveStmt {
            id,
            sql: text,
            busy,
            run: i64::from(busy),
        });
        id
    }

    /// A statement starts (`run` counts it) or stops running.
    pub fn stmt_set_busy(&self, id: u64, busy: bool) {
        if let Some(s) = self.stmts.borrow_mut().iter_mut().find(|s| s.id == id) {
            if busy && !s.busy {
                s.run += 1;
            }
            s.busy = busy;
        }
    }

    /// `db->nVdbeActive`: how many statements are running.
    pub fn n_active(&self) -> usize {
        self.stmts.borrow().iter().filter(|s| s.busy).count()
    }

    /// Forget a statement (`sqlite3_finalize`).
    pub fn stmt_remove(&self, id: u64) {
        let mut stmts = self.stmts.borrow_mut();
        // The newest is the one usually removed.
        if let Some(i) = stmts.iter().rposition(|s| s.id == id) {
            let s = stmts.remove(i);
            let mut spare = self.spare_sql.borrow_mut();
            if spare.len() < 4 && s.sql.capacity() <= 4096 {
                spare.push(s.sql);
            }
        }
    }

    /// A `query` / `execute` call starts running `sql`: `Some(id)` unless a
    /// C API statement is running it.
    pub fn stmt_begin(&self, sql: &str) -> Option<u64> {
        if self.external.get() > 0 {
            return None;
        }
        Some(self.stmt_add(sql.trim_start(), true))
    }

    /// The end of [`stmt_begin`](Self::stmt_begin).
    pub fn stmt_end(&self, id: Option<u64>) {
        if let Some(id) = id {
            self.stmt_remove(id);
        }
    }

    /// The array bound to parameter `var` for `carray()`.
    pub fn carray(&self, var: i64) -> Option<Rc<CArray>> {
        self.carrays
            .borrow()
            .iter()
            .find(|(v, _)| *v == var)
            .map(|(_, a)| Rc::clone(a))
    }
}

/// The `xConnect` of `sqlite_stmt`.
pub(crate) fn stmt_connect() -> VtabConnect {
    VtabConnect {
        decl: String::from(
            "CREATE TABLE x(sql,ncol,ro,busy,nscan,nsort,naidx,nstep,reprep,run,mem)",
        ),
        module: Box::new(StmtVtab),
        b_all_schemas: false,
    }
}

/// `stmt_vtab`.
#[derive(Debug)]
struct StmtVtab;

/// `StmtRow`: the SQL and the eleven columns.
struct StmtRow {
    sql: String,
    a_col: [i64; 11],
}

/// `stmt_cursor`.
struct StmtCursor {
    rows: Vec<StmtRow>,
    k: usize,
}

/// `STMT_COLUMN_*`.
const STMT_COLUMN_NCOL: usize = 1;
const STMT_COLUMN_RO: usize = 2;
const STMT_COLUMN_BUSY: usize = 3;
const STMT_COLUMN_RUN: usize = 9;

impl VtabModule for StmtVtab {
    /// `stmtBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        info.estimated_cost = 500.0;
        info.estimated_rows = 500;
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(StmtCursor {
            rows: Vec::new(),
            k: 0,
        }))
    }
}

impl VtabCursor for StmtCursor {
    /// `stmtFilter`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        _idx_num: i32,
        _idx_str: Option<&str>,
        _argv: &mut [Mem],
    ) -> Result<()> {
        self.rows.clear();
        self.k = 0;
        let Some(host) = ctx.env.func_host else {
            return Ok(());
        };
        // sqlite3_next_stmt: the newest statement first.
        for s in host.vtab_live_stmts().unwrap_or_default().iter().rev() {
            let mut a_col = [0i64; 11];
            if let Some(Ok(p)) = host.vtab_prepare(&s.sql) {
                a_col[STMT_COLUMN_NCOL] = p.a_col_name.len() as i64;
                a_col[STMT_COLUMN_RO] = i64::from(p.read_only);
            }
            a_col[STMT_COLUMN_BUSY] = i64::from(s.busy);
            a_col[STMT_COLUMN_RUN] = s.run;
            self.rows.push(StmtRow {
                sql: s.sql.clone(),
                a_col,
            });
        }
        Ok(())
    }
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.k += 1;
        Ok(())
    }
    fn eof(&self) -> bool {
        self.k >= self.rows.len()
    }
    /// `stmtColumn`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        if let Some(r) = self.rows.get(self.k) {
            if i == 0 {
                out.set_value(&Value::Text(r.sql.as_str().into()));
            } else if let Some(&x) = r.a_col.get(i as usize) {
                out.set_int(x);
            }
        }
        Ok(())
    }
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.k as i64 + 1)
    }
}
