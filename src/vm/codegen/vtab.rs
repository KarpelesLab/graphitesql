//! Virtual tables (vtab.c, the `sqlite3_module` interface of sqlite3.h, and
//! the virtual-table parts of build.c / select.c / whereexpr.c).
//!
//! A virtual table is a [`Table`] whose [`Table::vtab`] is set
//! (`eTabType == TABTYP_VTAB`). Its rows come from a module: the planner asks
//! the module how it would scan the table for a set of WHERE constraints
//! ([`VtabModule::best_index`], `xBestIndex`, over an [`IndexInfo`] —
//! `sqlite3_index_info`), and the program drives a cursor
//! ([`VtabCursor`]) with `OP_VOpen` / `OP_VFilter` / `OP_VColumn` /
//! `OP_VNext` (`vdbe::exec_vtab`).
//!
//! The built-in modules are eponymous (they exist without a
//! `CREATE VIRTUAL TABLE`): `generate_series` (series.c), `json_each` /
//! `json_tree` / `jsonb_each` / `jsonb_tree` (json.c) and the `pragma_*`
//! table-valued functions (pragma.c `pragmaVtab`). Their implementations
//! live in `crate::vtab::vm_modules`.
//!
//! | Rust | C |
//! |------|---|
//! | [`VtabModule`] | `sqlite3_module` + `sqlite3_vtab` (one connected instance) |
//! | [`VtabCursor`] | `sqlite3_vtab_cursor` |
//! | [`IndexInfo`] | `sqlite3_index_info` + `HiddenIndexInfo` |
//! | [`VTable`] | `VTable` (`pTab->u.vtab.p`) |
//! | [`sqlite3_vtab_eponymous_table`] | `sqlite3VtabEponymousTableInit` (+ `vtabCallConstructor`, `sqlite3_declare_vtab`) |
//! | [`src_item_vtab`] | the eponymous branch of `sqlite3LocateTable` for a FROM term |
//! | [`sqlite3_where_tab_func_args`] | `sqlite3WhereTabFuncArgs` (whereexpr.c) |
//! | [`sqlite3_where_add_limit`] | `sqlite3WhereAddLimit` (whereexpr.c) |
//! | [`sqlite3_vtab_overload_function`] | `sqlite3VtabOverloadFunction` (vtab.c) |

use super::Parse;
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::schema::{COLFLAG_HIDDEN, TF_NO_VISIBLE_ROWID, TF_WITHOUT_ROWID, Table};
use crate::vm::vdbe::exec::VdbeEnv;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

// sqlite3.h: SQLITE_INDEX_CONSTRAINT_*.
/// `SQLITE_INDEX_CONSTRAINT_EQ`.
pub const SQLITE_INDEX_CONSTRAINT_EQ: u8 = 2;
/// `SQLITE_INDEX_CONSTRAINT_GT`.
pub const SQLITE_INDEX_CONSTRAINT_GT: u8 = 4;
/// `SQLITE_INDEX_CONSTRAINT_LE`.
pub const SQLITE_INDEX_CONSTRAINT_LE: u8 = 8;
/// `SQLITE_INDEX_CONSTRAINT_LT`.
pub const SQLITE_INDEX_CONSTRAINT_LT: u8 = 16;
/// `SQLITE_INDEX_CONSTRAINT_GE`.
pub const SQLITE_INDEX_CONSTRAINT_GE: u8 = 32;
/// `SQLITE_INDEX_CONSTRAINT_MATCH`.
pub const SQLITE_INDEX_CONSTRAINT_MATCH: u8 = 64;
/// `SQLITE_INDEX_CONSTRAINT_LIKE`.
pub const SQLITE_INDEX_CONSTRAINT_LIKE: u8 = 65;
/// `SQLITE_INDEX_CONSTRAINT_GLOB`.
pub const SQLITE_INDEX_CONSTRAINT_GLOB: u8 = 66;
/// `SQLITE_INDEX_CONSTRAINT_REGEXP`.
pub const SQLITE_INDEX_CONSTRAINT_REGEXP: u8 = 67;
/// `SQLITE_INDEX_CONSTRAINT_NE`.
pub const SQLITE_INDEX_CONSTRAINT_NE: u8 = 68;
/// `SQLITE_INDEX_CONSTRAINT_ISNOT`.
pub const SQLITE_INDEX_CONSTRAINT_ISNOT: u8 = 69;
/// `SQLITE_INDEX_CONSTRAINT_ISNOTNULL`.
pub const SQLITE_INDEX_CONSTRAINT_ISNOTNULL: u8 = 70;
/// `SQLITE_INDEX_CONSTRAINT_ISNULL`.
pub const SQLITE_INDEX_CONSTRAINT_ISNULL: u8 = 71;
/// `SQLITE_INDEX_CONSTRAINT_IS`.
pub const SQLITE_INDEX_CONSTRAINT_IS: u8 = 72;
/// `SQLITE_INDEX_CONSTRAINT_LIMIT`.
pub const SQLITE_INDEX_CONSTRAINT_LIMIT: u8 = 73;
/// `SQLITE_INDEX_CONSTRAINT_OFFSET`.
pub const SQLITE_INDEX_CONSTRAINT_OFFSET: u8 = 74;
/// `SQLITE_INDEX_CONSTRAINT_FUNCTION`.
pub const SQLITE_INDEX_CONSTRAINT_FUNCTION: u8 = 150;
/// `SQLITE_INDEX_SCAN_UNIQUE`: the scan visits at most one row.
pub const SQLITE_INDEX_SCAN_UNIQUE: i32 = 0x0000_0001;
/// `SQLITE_INDEX_SCAN_HEX`: display `idxNum` as hex in EXPLAIN QUERY PLAN.
pub const SQLITE_INDEX_SCAN_HEX: i32 = 0x0000_0002;
/// `SQLITE_BIG_DBL`.
pub const SQLITE_BIG_DBL: f64 = 1e99;
/// `TF_HasHidden`.
pub const TF_HAS_HIDDEN: u32 = 0x0000_0002;
/// `TF_OOOHidden`: out-of-order hidden columns.
pub const TF_OOO_HIDDEN: u32 = 0x0000_0400;
/// `TF_Eponymous`.
pub const TF_EPONYMOUS: u32 = 0x0000_8000;

/// `struct sqlite3_index_constraint`.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexConstraint {
    /// `iColumn`: the constrained column (-1 for the rowid).
    pub i_column: i32,
    /// `op`: an `SQLITE_INDEX_CONSTRAINT_*` code.
    pub op: u8,
    /// `usable`.
    pub usable: bool,
    /// `iTermOffset`: the WHERE term (numbered across the clause chain).
    pub i_term_offset: i32,
}

/// `struct sqlite3_index_orderby`.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexOrderBy {
    /// `iColumn`.
    pub i_column: i32,
    /// `desc`.
    pub desc: bool,
}

/// `struct sqlite3_index_constraint_usage`.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexConstraintUsage {
    /// `argvIndex`: if > 0, the constraint's value is argument
    /// `argvIndex - 1` of `xFilter`.
    pub argv_index: i32,
    /// `omit`: do not code a test for this constraint.
    pub omit: bool,
}

/// `sqlite3_index_info` together with its `HiddenIndexInfo`.
#[derive(Debug, Clone, Default)]
pub struct IndexInfo {
    /// `aConstraint[]` (inputs).
    pub a_constraint: Vec<IndexConstraint>,
    /// `aOrderBy[]` (inputs).
    pub a_order_by: Vec<IndexOrderBy>,
    /// `aConstraintUsage[]` (outputs).
    pub a_constraint_usage: Vec<IndexConstraintUsage>,
    /// `idxNum`.
    pub idx_num: i32,
    /// `idxStr`.
    pub idx_str: Option<String>,
    /// `orderByConsumed`.
    pub order_by_consumed: bool,
    /// `estimatedCost`.
    pub estimated_cost: f64,
    /// `estimatedRows`.
    pub estimated_rows: i64,
    /// `idxFlags` (`SQLITE_INDEX_SCAN_*`).
    pub idx_flags: i32,
    /// `colUsed`.
    pub col_used: u64,
    /// `HiddenIndexInfo.eDistinct` (`sqlite3_vtab_distinct`).
    pub e_distinct: i32,
    /// `HiddenIndexInfo.mIn`: constraints that are `IN (...)` operators.
    pub m_in: u32,
    /// `HiddenIndexInfo.mHandleIn`: IN constraints handled by the module
    /// (`sqlite3_vtab_in`).
    pub m_handle_in: u32,
    /// `sqlite3_vtab_collation()` of each constraint.
    pub a_coll: Vec<String>,
}

/// `xBestIndex` result: `SQLITE_OK`.
pub const BEST_INDEX_OK: bool = true;
/// `xBestIndex` result: `SQLITE_CONSTRAINT` (the plan is unusable).
pub const BEST_INDEX_CONSTRAINT: bool = false;

/// `SQLITE_Defensive` (`db->flags`).
pub const SQLITE_DEFENSIVE: u32 = 0x1000_0000;

/// `SQLITE_VTABRISK_Low` (`SQLITE_VTAB_INNOCUOUS`).
pub const SQLITE_VTABRISK_LOW: u8 = 0;
/// `SQLITE_VTABRISK_Normal`.
pub const SQLITE_VTABRISK_NORMAL: u8 = 1;
/// `SQLITE_VTABRISK_High` (`SQLITE_VTAB_DIRECTONLY`).
pub const SQLITE_VTABRISK_HIGH: u8 = 2;

/// The `Error::Unsupported` message of a virtual table that writes from a
/// SELECT run on the read path ([`VtabCtx::writer`]): `Connection::query`
/// reports it, and the statement is run again through
/// `Connection::execute_returning`, on the write path.
pub const VTAB_SELECT_WRITES: &str = "use execute() for a SELECT whose virtual table writes";

/// What a module method sees of the connection (`sqlite3 *db` as the
/// `sqlite3_vtab` methods reach it): the databases, their names, and the
/// `db->vtabOnConflict` of the `OP_VUpdate` being run
/// (`sqlite3_vtab_on_conflict`).
pub struct VtabCtx<'a, 'e> {
    /// The running program's environment (`db->aDb[]`'s pagers, the
    /// functions host).
    pub env: &'a mut VdbeEnv<'e>,
    /// `db->aDb[i].zDbSName`, by database index (empty when unknown: the
    /// program uses no virtual table that needs them).
    pub db_names: &'a [String],
    /// `db->vtabOnConflict`: the `OE_*` code of the running `OP_VUpdate`.
    pub on_conflict: u8,
    /// `sqlite3_vtab_nochange()`: `xColumn` is called by an UPDATE for a
    /// column it does not change (`OPFLAG_NOCHNG`).
    pub nochange: bool,
    /// `db->flags` (the bits the modules read: `SQLITE_Defensive`).
    pub db_flags: u32,
}

impl VtabCtx<'_, '_> {
    /// `sqlite3FindDbName`: the index of the database named `z`.
    pub fn find_db_name(&self, z: &str) -> Option<i32> {
        for (i, n) in self.db_names.iter().enumerate().rev() {
            if n.eq_ignore_ascii_case(z) {
                return Some(i as i32);
            }
        }
        if z.eq_ignore_ascii_case("main") {
            return Some(0);
        }
        None
    }
    /// `db->aDb[i_db].pBt` for reading (`None` when not open: TEMP before
    /// its creation, or no such database).
    pub fn src(&self, i_db: i32) -> Option<&dyn crate::pager::PageSource> {
        use crate::vm::vdbe::exec::PagerRef;
        if !self.env.has_db(i_db) {
            return None;
        }
        Some(match self.env.db(i_db) {
            PagerRef::Read(p) => *p,
            PagerRef::Write(w) => &**w,
        })
    }
    /// `db->aDb[i_db].pBt` for writing. In a SELECT run on the read path
    /// of a writable connection, [`VTAB_SELECT_WRITES`]: the statement is
    /// to run on the write path (a module's nested statements write in C).
    pub fn writer(&mut self, i_db: i32) -> Result<&mut crate::pager::WritePager> {
        use crate::vm::vdbe::exec::PagerRef;
        let escalate = self.env.func_host.is_some_and(|h| h.vm_select_can_write());
        match self.env.db_mut(i_db) {
            PagerRef::Write(w) => Ok(&mut **w),
            PagerRef::Read(_) if escalate => Err(Error::Unsupported(VTAB_SELECT_WRITES)),
            PagerRef::Read(_) => Err(Error::Error(String::from(
                "attempt to write a readonly database",
            ))),
        }
    }
    /// Fail with [`VTAB_SELECT_WRITES`] when database `i_db` is read here
    /// by a SELECT that could run on the write path instead: a module about
    /// to write checks before it changes any state of its own (on a
    /// database that cannot be written, the write itself fails).
    pub fn require_writer(&mut self, i_db: i32) -> Result<()> {
        match self.writer(i_db) {
            Err(e @ Error::Unsupported(_)) => Err(e),
            _ => Ok(()),
        }
    }
    /// The number of databases (`db->nDb`).
    pub fn n_db(&self) -> i32 {
        (self.db_names.len() as i32).max(1 + self.env.aux.len() as i32)
    }
    /// `db->aDb[i_db].zDbSName`.
    pub fn db_name(&self, i_db: i32) -> &str {
        match self.db_names.get(i_db.max(0) as usize) {
            Some(n) => n,
            None if i_db == 1 => "temp",
            None => "main",
        }
    }
}

/// The implementation of an overloaded function (`xSFunc` + `pUserData` of
/// `xFindFunction`): called by `OP_Function` with the connection (the
/// databases the module reads), the arguments and the result register.
pub type VtabFuncImpl = Rc<dyn Fn(&mut VtabCtx<'_, '_>, &[Mem], &mut Mem) -> Result<()>>;

/// The result of `xFindFunction`: the function that replaces the
/// built-in one for this virtual table, and the return code (1, or
/// `SQLITE_INDEX_CONSTRAINT_FUNCTION`+ so that `xBestIndex` sees the call
/// as a constraint).
#[derive(Clone)]
pub struct VtabFunction {
    /// The overloading implementation.
    pub x_func: VtabFuncImpl,
    /// The return value of `xFindFunction`.
    pub rc: i32,
}

impl core::fmt::Debug for VtabFunction {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("VtabFunction")
            .field("rc", &self.rc)
            .finish()
    }
}

/// The overloading implementation attached to a `FuncDef`
/// ([`crate::vm::schema::FuncDef::vtab_func`]): compared by identity, as C
/// compares `xSFunc` pointers.
#[derive(Clone)]
pub struct VtabFuncRef(
    pub VtabFuncImpl,
    /// The table whose module overloads the function: the rows its nested
    /// statements change (FTS3's `optimize()`) count as changes.
    pub Option<Rc<VTable>>,
);

impl core::fmt::Debug for VtabFuncRef {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("VtabFuncRef(..)")
    }
}

impl PartialEq for VtabFuncRef {
    fn eq(&self, other: &Self) -> bool {
        core::ptr::addr_eq(Rc::as_ptr(&self.0), Rc::as_ptr(&other.0))
    }
}

/// `sqlite3VtabOverloadFunction` (vtab.c): when `e` (the argument that
/// controls overloading: the first, or the second of an infix
/// `LIKE`/`GLOB`/`REGEXP`/`MATCH`) is a column of a virtual table whose
/// module's `xFindFunction` overloads `def` for `n_arg` arguments, a copy
/// of `def` (same name and `nArg`) flagged `SQLITE_FUNC_EPHEM` that calls
/// the module's implementation; otherwise `def` itself.
pub fn sqlite3_vtab_overload_function(
    def: Rc<crate::vm::schema::FuncDef>,
    n_arg: i32,
    e: &Expr,
) -> Rc<crate::vm::schema::FuncDef> {
    if e.op != TK_COLUMN {
        return def;
    }
    let Some(tab) = e.y_tab.as_ref() else {
        return def;
    };
    let Some(vt) = tab.vtab.as_ref() else {
        return def;
    };
    // xFindFunction is called with the (lower-case) name of the definition.
    let f = match vt.module.find_function(n_arg, &def.name) {
        Some(f) if f.rc != 0 => f,
        _ => return def,
    };
    let mut new = (*def).clone();
    new.func_flags |= super::func::SQLITE_FUNC_EPHEM;
    new.vtab_func = Some(VtabFuncRef(f.x_func, Some(Rc::clone(vt))));
    Rc::new(new)
}

/// One connected virtual table (`sqlite3_vtab` with its `sqlite3_module`).
///
/// The methods are the module's; the cursor ones are on [`VtabCursor`].
/// `best_index` returns `Ok(true)` for `SQLITE_OK`, `Ok(false)` for
/// `SQLITE_CONSTRAINT` and an error (with the module's `zErrMsg`)
/// otherwise. The optional methods default to the module not having them
/// (a NULL entry of `sqlite3_module`).
pub trait VtabModule: core::fmt::Debug {
    /// `xBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool>;
    /// `xOpen`.
    fn open(&self) -> Result<Box<dyn VtabCursor>>;
    /// The `xCreate`-only work of the constructor (the shadow tables of a
    /// table being created), run by `OP_VCreate` once the instance is
    /// connected.
    fn create(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        Ok(())
    }
    /// `xDestroy` (the `xDisconnect` part is the instance being dropped).
    fn destroy(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        Ok(())
    }
    /// `xUpdate != 0`.
    fn has_update(&self) -> bool {
        false
    }
    /// `xUpdate`: `argv` is `[old rowid]` for a DELETE, or `[old rowid,
    /// new rowid, column values…]` (old rowid NULL for an INSERT). Returns
    /// the rowid of an inserted row (`*pRowid`).
    fn update(&self, _ctx: &mut VtabCtx<'_, '_>, _argv: &mut [Mem]) -> Result<i64> {
        Err(Error::Error(String::from("read-only virtual table")))
    }
    /// `xBegin`.
    fn begin(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        Ok(())
    }
    /// `xSync`.
    fn sync(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        Ok(())
    }
    /// `xRename != 0`.
    fn has_rename(&self) -> bool {
        false
    }
    /// `xRename`.
    fn rename(&self, _ctx: &mut VtabCtx<'_, '_>, _z_new: &str) -> Result<()> {
        Ok(())
    }
    /// `iVersion >= 4 && xIntegrity != 0`.
    fn has_integrity(&self) -> bool {
        false
    }
    /// `xIntegrity`: the problems found (`*pzErr`), if any.
    fn integrity(
        &self,
        _ctx: &mut VtabCtx<'_, '_>,
        _z_schema: &str,
        _z_tab: &str,
        _is_quick: bool,
    ) -> Result<Option<String>> {
        Ok(None)
    }
    /// `xFindFunction`: the overload of function `z_name` with `n_arg`
    /// arguments whose first argument is a column of this table.
    fn find_function(&self, _n_arg: i32, _z_name: &str) -> Option<VtabFunction> {
        None
    }
    // -- statistics and change counting (appended) --
    /// The rows the module's own statements on its shadow tables changed
    /// during the last `xCreate` / `xUpdate`, which SQLite counts in
    /// `sqlite3_total_changes()` (they run as statements); reset by the
    /// call.
    fn take_shadow_changes(&self) -> i64 {
        0
    }
    /// The instance as connected when `sqlite_stat1` holds `rows`, for a
    /// module whose constructor reads it (rtree's `rtreeQueryStat1`);
    /// `None` when the statistics do not change it.
    fn with_stat1(&self, _rows: &[crate::vm::schema::Stat1Row]) -> Option<Box<dyn VtabModule>> {
        None
    }
    /// Whether the table is part of the open transaction (`db->aVTrans`).
    fn in_transaction(&self) -> bool {
        false
    }
    /// `xCommit`.
    fn commit(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        Ok(())
    }
    /// `xRollback`.
    fn rollback(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        Ok(())
    }
    /// `xSavepoint`.
    fn savepoint(&self, _ctx: &mut VtabCtx<'_, '_>, _i_savepoint: i32) -> Result<()> {
        Ok(())
    }
    /// `xRelease`.
    fn release(&self, _ctx: &mut VtabCtx<'_, '_>, _i_savepoint: i32) -> Result<()> {
        Ok(())
    }
    /// `xRollbackTo`.
    fn rollback_to(&self, _ctx: &mut VtabCtx<'_, '_>, _i_savepoint: i32) -> Result<()> {
        Ok(())
    }
    /// `sqlite3_vtab_config(SQLITE_VTAB_CONSTRAINT_SUPPORT)` made by this
    /// instance's constructor (`None`: the module's default).
    fn constraint_support(&self) -> Option<bool> {
        None
    }
    /// The part of the module's constructor (`xConnect`) that runs when a
    /// statement being prepared first reaches the connected table
    /// (`sqlite3VtabCallConnect`, from `sqlite3ViewGetColumnNames`): the
    /// internal statements the C module prepares there, each consulting
    /// the authorizer among the outer statement's calls. Called on every
    /// compile that resolves the table; the instance does its part once.
    fn connect_prepare(&self, _env: &ConnectEnv<'_>) -> Result<()> {
        Ok(())
    }
    /// The instance as `Any` (for modules that find each other's tables,
    /// like fts5vocab).
    fn as_any(&self) -> Option<&dyn core::any::Any> {
        None
    }
}

/// An open cursor (`sqlite3_vtab_cursor`).
pub trait VtabCursor {
    /// `xFilter`: start a scan with plan `idx_num` / `idx_str` and the
    /// constraint values `argv`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()>;
    /// `xNext`.
    fn next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()>;
    /// `xEof`.
    fn eof(&self) -> bool;
    /// `xColumn`: column `i` of the current row into `out` (which arrives
    /// NULL).
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()>;
    /// `xRowid`.
    fn rowid(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<i64>;
}

/// `struct VTable` (`pTab->u.vtab.p`): a connected instance of a module.
#[derive(Debug)]
pub struct VTable {
    /// `pMod->zName`: the module name.
    pub z_mod_name: String,
    /// `pVtab` (+ `pVtab->pModule`).
    pub module: Box<dyn VtabModule>,
    /// `bAllSchemas`: the module reads every schema (`sqlite_dbpage`).
    pub b_all_schemas: bool,
    // -- non-eponymous virtual tables --
    /// `bConstraint` (`SQLITE_VTAB_CONSTRAINT_SUPPORT`).
    pub b_constraint: bool,
    /// `eVtabRisk`.
    pub e_vtab_risk: u8,
    /// The database of the table (`sqlite3SchemaToIndex`).
    pub i_db: i32,
    /// `pTab->zName`.
    pub z_tab_name: String,
}

/// What a statement being compiled offers a virtual table's constructor
/// ([`VtabModule::connect_prepare`]): the database of the table, the
/// connection's shared state, and `sqlite3_prepare` of internal
/// statements with the connection's authorizer.
pub struct ConnectEnv<'a> {
    p: &'a Parse,
    /// The database of the table.
    pub i_db: i32,
}

impl ConnectEnv<'_> {
    /// `db->aDb[i_db].zDbSName` of the table.
    pub fn db_name(&self) -> String {
        String::from(self.p.db_name(self.i_db))
    }

    /// The connection state shared with the code generator.
    pub fn conn_ext(&self) -> Option<&crate::vtab::vm_stmt::VmConnExt> {
        self.p.vars.conn_ext.as_deref()
    }

    /// Whether the connection has an authorizer (nothing to prepare
    /// otherwise: an internal statement's prepare is only seen by it).
    pub fn has_authorizer(&self) -> bool {
        self.p.auth.x_auth.is_some()
    }

    /// `sqlite3_prepare_v3` of the internal statement `sql` (`from_ddl`:
    /// with `SQLITE_PREPARE_FROM_DDL`) against the connection's schemas,
    /// for its authorizer calls; the program is dropped. An authorizer
    /// denial fails with the prepare's error; any other compile error is
    /// the module's concern, not the authorizer's, and is ignored. Returns
    /// the authorizer's answers (an `SQLITE_IGNORE` changes what the
    /// statement would do).
    pub fn prepare(&self, sql: &str, from_ddl: bool) -> Result<Vec<super::auth::AuthAnswer>> {
        use super::auth::{SQLITE_IGNORE, SQLITE_OK};
        let Some(auth) = &self.p.auth.x_auth else {
            return Ok(Vec::new());
        };
        let auth = auth.sibling();
        let stmt = crate::sql::parse_one(sql)?;
        let ddl = !matches!(
            stmt,
            ast::Statement::Select(_)
                | ast::Statement::Insert(_)
                | ast::Statement::Update(_)
                | ast::Statement::Delete(_)
        );
        let ctx = super::PrepareCtx {
            db_flags: super::resolve::SQLITE_DqsDML
                | super::resolve::SQLITE_DqsDDL
                | (self.p.trig.db_flags & SQLITE_TRUSTED_SCHEMA),
            from_ddl,
            auth: Some(auth.clone()),
            ddl: if ddl {
                super::ddl::DdlParse {
                    z_sql: Some(String::from(sql)),
                    objects: self.p.ddl.objects.clone(),
                    temp_open: self.p.ddl.temp_open,
                    aux_objects: self.p.ddl.aux_objects.clone(),
                    ..super::ddl::DdlParse::default()
                }
            } else {
                super::ddl::DdlParse::default()
            },
            a_db: self.p.a_db().to_vec(),
            conn_ext: self.p.vars.conn_ext.clone(),
            colls: self.p.vars.colls.clone(),
            ..super::PrepareCtx::default()
        };
        let r = super::sqlite3_prepare_ctx(&stmt, Rc::clone(&self.p.schema), ctx);
        let answers = auth.answers();
        let denied = answers
            .iter()
            .any(|a| a.4 != SQLITE_OK && a.4 != SQLITE_IGNORE);
        match r {
            Err(e) if denied => Err(e),
            _ => Ok(answers),
        }
    }
}

/// `sqlite3VtabCallConnect` of the virtual table `tab` a statement being
/// compiled has reached: its constructor's prepare-time part
/// ([`VtabModule::connect_prepare`]). The error is the constructor's
/// (`vtable constructor failed: %s` when the module gives none).
pub fn sqlite3_vtab_call_connect(p: &mut Parse, tab: &Table) -> Result<()> {
    let Some(vt) = &tab.vtab else {
        return Ok(());
    };
    if !p.auth.connect_hook || tab.tab_flags & TF_EPONYMOUS != 0 {
        return Ok(());
    }
    let env = ConnectEnv { p, i_db: vt.i_db };
    let r = vt.module.connect_prepare(&env);
    if r.is_err()
        && let Some(a) = &p.auth.x_auth
    {
        a.set_connect_failed();
    }
    match r {
        Ok(()) => Ok(()),
        Err(Error::Auth(m)) => {
            p.error_msg(m.clone());
            Err(Error::Auth(m))
        }
        Err(e) => {
            let msg = constructor_error(&vt.z_tab_name, e);
            p.error_msg(msg.clone());
            Err(Error::Error(msg))
        }
    }
}

/// What a module's `xConnect` produces: the declared schema
/// (`sqlite3_declare_vtab`) and the instance.
pub struct VtabConnect {
    /// The `CREATE TABLE x(...)` text given to `sqlite3_declare_vtab`.
    pub decl: String,
    /// The connected instance.
    pub module: Box<dyn VtabModule>,
    /// `sqlite3VtabUsesAllSchemas`.
    pub b_all_schemas: bool,
}

impl VtabConnect {
    /// A connection that reads only its own schema.
    pub fn new(decl: String, module: Box<dyn VtabModule>) -> VtabConnect {
        VtabConnect {
            decl,
            module,
            b_all_schemas: false,
        }
    }
}

/// The arguments of a module constructor (`argc` / `argv` of `xCreate` /
/// `xConnect`): `azArg[0]` the module, `azArg[2]` the table, `azArg[3..]`
/// the module arguments (`azArg[1]`, the database name, is the context's).
#[derive(Debug, Clone)]
pub struct VtabArgs<'a> {
    /// `argv[0]`: the module name.
    pub z_module: &'a str,
    /// `argv[2]`: the table name.
    pub z_tab: &'a str,
    /// `argv[3..]`.
    pub args: &'a [String],
    /// The database holding the table.
    pub i_db: i32,
    // -- FTS3 (added) --
    /// The catalog of the table's database, for a constructor that reads
    /// another table's columns (fts4 `content=`), when known.
    pub schema: Option<&'a crate::schema::Schema>,
}

/// A registered module that can back a `CREATE VIRTUAL TABLE` (`Module` +
/// `sqlite3_module` with `xCreate`): how to connect it, and the
/// `sqlite3_vtab_config` settings its constructor makes.
#[derive(Debug, Clone, Copy)]
pub struct VtabModuleDef {
    /// `zName`.
    pub name: &'static str,
    /// `xConnect` (and the instance half of `xCreate`).
    pub x_connect: fn(&VtabArgs<'_>) -> Result<VtabConnect>,
    /// `SQLITE_VTAB_CONSTRAINT_SUPPORT`.
    pub b_constraint: bool,
    /// `eVtabRisk` (`SQLITE_VTAB_INNOCUOUS` / `SQLITE_VTAB_DIRECTONLY`).
    pub e_vtab_risk: u8,
}

/// `sqlite3_declare_vtab` + the hidden-column scan of `vtabCallConstructor`:
/// the columns of the virtual table `z_name` from the module's declaration.
/// Column affinities come from the full declared type (`HIDDEN` included),
/// which is then stripped of the `hidden` word.
pub fn declare_vtab(z_name: &str, decl: &str) -> Result<Table> {
    // An error in the module's declaration is the constructor's (it runs
    // in OP_VCreate): no position in the user's statement.
    let stmt = crate::sql::parse_one(decl).map_err(|e| match e {
        Error::Parse(m) | Error::ParseAt(m, _) => Error::Error(m),
        e => e,
    })?;
    let ast::Statement::CreateTable(ct) = stmt else {
        return Err(Error::Error(format!("vtable constructor failed: {z_name}")));
    };
    let Some(new) = crate::vm::schema::start_table(&ct, 0) else {
        return Err(Error::Error(format!("vtable constructor failed: {z_name}")));
    };
    let mut tab = new;
    tab.name = z_name.to_string();
    tab.tnum = 0;
    tab.i_pkey = -1;
    tab.tab_flags &= TF_WITHOUT_ROWID | TF_NO_VISIBLE_ROWID;
    if tab.tab_flags & TF_WITHOUT_ROWID == 0 {
        tab.p_index.clear();
    }
    tab.checks.clear();
    tab.check_names.clear();
    tab.n_row_log_est = 0;
    let mut ooo_hidden = 0;
    for col in &mut tab.a_col {
        let Some(ty) = col.z_type.clone() else {
            tab.tab_flags |= ooo_hidden;
            continue;
        };
        let b = ty.as_bytes();
        let n = b.len();
        let mut i = 0;
        while i < n {
            if b.len() >= i + 6
                && b[i..i + 6].eq_ignore_ascii_case(b"hidden")
                && (i == 0 || b[i - 1] == b' ')
                && (i + 6 == n || b[i + 6] == b' ')
            {
                break;
            }
            i += 1;
        }
        if i < n {
            let n_del = 6 + usize::from(i + 6 < n);
            let mut z: Vec<u8> = b[..i].to_vec();
            z.extend_from_slice(&b[(i + n_del).min(n)..]);
            if i == z.len() && i > 0 {
                z.pop();
            }
            col.z_type = Some(String::from_utf8_lossy(&z).into_owned());
            col.col_flags |= COLFLAG_HIDDEN;
            tab.tab_flags |= TF_HAS_HIDDEN;
            ooo_hidden = TF_OOO_HIDDEN;
        } else {
            tab.tab_flags |= ooo_hidden;
        }
    }
    Ok(tab)
}

/// The `sqlite3_vtab_config` risk setting of an eponymous-only module's
/// constructor: `SQLITE_VTAB_INNOCUOUS` for json.c, series.c and
/// completion.c, `SQLITE_VTAB_DIRECTONLY` for fileio.c's `fsdir`, none
/// (normal) for the others (`pragma_*`, `bytecode`, `sqlite_stmt`,
/// `carray`).
fn eponymous_risk(lower: &str) -> u8 {
    match lower {
        "json_each" | "json_tree" | "jsonb_each" | "jsonb_tree" | "generate_series"
        | "completion" => SQLITE_VTABRISK_LOW,
        "fsdir" => SQLITE_VTABRISK_HIGH,
        _ => SQLITE_VTABRISK_NORMAL,
    }
}

/// `sqlite3VtabEponymousTableInit`: the table of the eponymous virtual table
/// `z_name` (a built-in module or a `pragma_*` function), or `None` when no
/// such module exists.
pub fn sqlite3_vtab_eponymous_table(
    z_name: &str,
    ext: Option<&crate::vtab::vm_stmt::VmConnExt>,
) -> Result<Option<Rc<Table>>> {
    // The `sqlite3` shell's modules exist on a connection that registered
    // them; `carray` is registered on first use (`sqlite3CarrayRegister`).
    let lower = z_name.to_ascii_lowercase();
    let registered = match lower.as_str() {
        "completion" => ext.is_some_and(|e| e.shell_modules.get()),
        "fsdir" | "zipfile" => ext.is_some_and(|e| e.shell_fsdir.get()),
        _ => true,
    };
    if !registered {
        return Ok(None);
    }
    let Some(c) = crate::vtab::vm_modules::connect_eponymous(z_name) else {
        return Ok(None);
    };
    if lower == "carray"
        && let Some(e) = ext
    {
        e.carray_registered.set(true);
    }
    let def = crate::vtab::vm_modules::find_module(z_name);
    let mut tab = declare_vtab(z_name, &c.decl)?;
    tab.tab_flags |= TF_EPONYMOUS;
    tab.i_db = 0;
    tab.vtab = Some(Rc::new(VTable {
        z_mod_name: z_name.to_ascii_lowercase(),
        module: c.module,
        b_all_schemas: c.b_all_schemas,
        b_constraint: def.is_some_and(|d| d.b_constraint),
        e_vtab_risk: def.map_or_else(|| eponymous_risk(&lower), |d| d.e_vtab_risk),
        i_db: 0,
        z_tab_name: String::from(z_name),
    }));
    Ok(Some(Rc::new(tab)))
}

/// `vtabCallConstructor` for the table `z_tab` of database `i_db`, declared
/// `CREATE VIRTUAL TABLE … USING <module>(<args>)` (as parsed): connect
/// the module (`xConnect`) and build the table from the schema it declares.
/// `Ok(None)` when the module is not one of the VM's.
pub fn sqlite3_vtab_connect(
    z_tab: &str,
    z_module: &str,
    args: &[String],
    i_db: i32,
) -> Result<Option<Table>> {
    sqlite3_vtab_connect_in(z_tab, z_module, args, i_db, None)
}

/// [`sqlite3_vtab_connect`] with the catalog of the table's database.
pub fn sqlite3_vtab_connect_in(
    z_tab: &str,
    z_module: &str,
    args: &[String],
    i_db: i32,
    schema: Option<&crate::schema::Schema>,
) -> Result<Option<Table>> {
    let Some(def) = crate::vtab::vm_modules::find_module(z_module) else {
        return Ok(None);
    };
    let c = (def.x_connect)(&VtabArgs {
        z_module,
        z_tab,
        args,
        i_db,
        schema,
    })?;
    let b_constraint = c.module.constraint_support().unwrap_or(def.b_constraint);
    let mut tab = declare_vtab(z_tab, &c.decl)?;
    tab.i_db = i_db;
    tab.vtab = Some(Rc::new(VTable {
        z_mod_name: String::from(def.name),
        module: c.module,
        b_all_schemas: c.b_all_schemas,
        b_constraint,
        e_vtab_risk: def.e_vtab_risk,
        i_db,
        z_tab_name: String::from(z_tab),
    }));
    Ok(Some(tab))
}

/// The message of a failed module constructor (`vtabCallConstructor`): the
/// module's `zErr`, else `vtable constructor failed: %s`.
pub fn constructor_error(z_tab: &str, e: Error) -> String {
    match e {
        Error::Error(m) | Error::ErrorAt(m, _) if !m.is_empty() => m,
        Error::Error(_) | Error::ErrorAt(..) => format!("vtable constructor failed: {z_tab}"),
        other => other.to_string(),
    }
}

/// The error of a virtual table of the schema that has no connected
/// instance (`sqlite3VtabCallConnect`'s `no such module: %s`, or the
/// constructor's), recorded on the parse; `None` when `z_name` in database
/// `i_db` is not such a table.
pub fn unconnected_vtab_error(p: &mut Parse, i_db: i32, z_name: &str) -> Option<Error> {
    let s = p.db_schema(i_db);
    let v = s.unconnected_vtab(z_name)?;
    let msg = crate::vm::schema::VmSchema::vtab_connect_error(v);
    p.error_msg(msg.clone());
    Some(Error::Error(msg))
}

/// `sqlite3LocateTable` for a name that may be a (non-eponymous) virtual
/// table: the table when the first object of that name in the search
/// order (`z_db`, else TEMP, main, then the attached databases) is a
/// virtual table the VM models.
pub fn sqlite3_locate_vtab(
    p: &Parse,
    z_db: Option<&str>,
    z_name: &str,
) -> Result<Option<Rc<Table>>> {
    let order: Vec<i32> = match (z_db, p.fixed_db()) {
        (Some(z), _) => p.find_db_name(z).into_iter().collect(),
        (None, Some(i)) => alloc::vec![i],
        (None, None) => p.db_search_order(None),
    };
    for i_db in order {
        let s = p.db_schema(i_db);
        if s.find_table(z_name).is_some() || s.find_view(z_name).is_some() {
            return Ok(None);
        }
        if let Some(t) = s.find_vtab(z_name) {
            return Ok(Some(Rc::clone(t)));
        }
        if s.has_unported(z_name) {
            return Ok(None);
        }
    }
    Ok(None)
}

/// [`super::build::sqlite3_src_list_single`] for the target of an INSERT,
/// UPDATE or DELETE, which may be a virtual table: `Some(list)` with the
/// cursor allocated as `sqlite3SrcListAssignCursors` does.
pub fn sqlite3_src_list_vtab(
    p: &mut Parse,
    name: &str,
    schema: Option<&str>,
    alias: Option<&str>,
    hint: Option<&ast::IndexHint>,
) -> Result<Option<SrcList>> {
    let tab = match sqlite3_locate_vtab(p, schema, name)? {
        Some(tab) => tab,
        None => {
            // An eponymous table (sqlite3LocateTable finds it whatever the
            // qualifier), unless a table or view of that name exists.
            if !matches!(
                super::build::sqlite3_locate_db(p, schema, name),
                Ok(super::build::Located::Missing(_))
            ) {
                return Ok(None);
            }
            match sqlite3_vtab_eponymous_table(name, p.vars.conn_ext.as_deref())? {
                Some(tab) => tab,
                None => return Ok(None),
            }
        }
    };
    let (not_indexed, z_indexed_by) = vtab_index_hint(p, &tab, hint)?;
    let i_cursor = p.n_tab;
    p.n_tab += 1;
    Ok(Some(SrcList {
        a: alloc::vec![SrcItem {
            z_name: name.to_string(),
            z_alias: alias.map(|a| a.to_string()),
            z_database: schema.map(|s| s.to_string()),
            p_tab: Some(tab),
            i_cursor,
            not_indexed,
            z_indexed_by,
            ..SrcItem::default()
        }],
    }))
}

/// The RETURNING trigger of a DELETE or UPDATE (`op`) on the virtual table
/// of `src` (sqlite3TriggersExist): `%s RETURNING is not available on
/// virtual tables`, unless `sqlite3IsReadOnly` (which runs next and
/// overwrites the message) finds the table read-only. Always an error.
pub fn returning_on_vtab_error(p: &mut Parse, src: &SrcList, op: &str) -> Result<()> {
    let tab = src.a[0].p_tab.clone().expect("table");
    sqlite3_vtab_is_read_only(p, &tab)?;
    let msg = format!("{op} RETURNING is not available on virtual tables");
    p.error_msg(msg.clone());
    Err(Error::Error(msg))
}

/// `SQLITE_TrustedSchema` (`PRAGMA trusted_schema`), as the connection passes
/// it in `db_flags`; off unless set (the `sqlite3` shell's default).
pub const SQLITE_TRUSTED_SCHEMA: u32 = 0x0000_0080;

/// `eVtabRisk > ((db->flags & SQLITE_TrustedSchema)!=0)`: a virtual table
/// that may not be used from the schema (a view or trigger body).
fn vtab_risky(p: &Parse, tab: &Table) -> bool {
    let trusted = u8::from(p.trig.db_flags & SQLITE_TRUSTED_SCHEMA != 0);
    tab.vtab.as_ref().is_some_and(|vt| vt.e_vtab_risk > trusted)
}

/// selectExpander's check of a virtual-table FROM term read from the
/// schema (`fromDDL`: the body of a view or trigger outside TEMP, which is
/// when the term's database is fixed): `unsafe use of virtual table "%s"`.
fn vtab_from_ddl_check(p: &mut Parse, tab: &Table) -> Result<()> {
    if (p.fixed_db().is_some() || p.prep_from_ddl) && vtab_risky(p, tab) {
        let msg = format!("unsafe use of virtual table \"{}\"", tab.name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(())
}

/// The INDEXED BY / NOT INDEXED clause of a virtual-table FROM term
/// (`sqlite3IndexedByLookup`, no error offset): a virtual table has no
/// index but the PRIMARY KEY of a WITHOUT ROWID declaration, so INDEXED BY
/// is `no such index: %s`; NOT INDEXED is recorded and has no effect (the
/// planner only consults it for b-tree indexes).
fn vtab_index_hint(
    p: &mut Parse,
    tab: &Table,
    hint: Option<&ast::IndexHint>,
) -> Result<(bool, Option<String>)> {
    match hint {
        None => Ok((false, None)),
        Some(ast::IndexHint::NotIndexed) => Ok((true, None)),
        Some(ast::IndexHint::IndexedBy(z)) => match tab
            .p_index
            .iter()
            .find(|ix| ix.name.eq_ignore_ascii_case(z))
        {
            Some(ix) => Ok((false, Some(ix.name.clone()))),
            None => {
                let msg = format!("no such index: {z}");
                p.error_msg(msg.clone());
                Err(Error::Error(msg))
            }
        },
    }
}

/// The virtual-table half of `sqlite3IsReadOnly` (`vtabIsReadOnly`): a
/// module without `xUpdate` cannot be written.
pub fn sqlite3_vtab_is_read_only(p: &mut Parse, tab: &Table) -> Result<()> {
    let vt = tab.vtab.as_ref().expect("virtual table");
    if !vt.module.has_update() {
        let msg = format!("table {} may not be modified", tab.name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    // Within triggers, a SQLITE_VTAB_DIRECTONLY table may not be written,
    // nor one that is not SQLITE_VTAB_INNOCUOUS unless the schema is
    // trusted (the message is recorded; coding goes on).
    if (p.trig.is_sub || p.prep_from_ddl) && vtab_risky(p, tab) {
        let msg = format!("unsafe use of virtual table \"{}\"", tab.name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(())
}

/// `sqlite3VtabMakeWritable`: the table gets an `OP_VBegin` at the start
/// of the program (`apVtabLock`, coded by `sqlite3FinishCoding`).
pub fn sqlite3_vtab_make_writable(p: &mut Parse, tab: &Table) {
    let vt = tab.vtab.as_ref().expect("virtual table");
    if !p.vtab_lock.iter().any(|v| Rc::ptr_eq(v, vt)) {
        p.vtab_lock.push(Rc::clone(vt));
    }
}

/// `CREATE VIRTUAL TABLE` (`sqlite3VtabBeginParse` +
/// `sqlite3VtabFinishParse`): reserve the `sqlite_schema` row
/// (`sqlite3StartTable` with `isVirtual`), fill it in, reparse it and run
/// the module's `xCreate` (`OP_VCreate`).
///
/// The module is the VM's own or one registered on the connection
/// (`crate::vtab::vm_app`); an unknown one fails in `OP_VCreate`.
pub fn sqlite3_create_virtual_table(p: &mut Parse, cvt: &ast::CreateVirtualTable) -> Result<()> {
    use super::auth::{action, auth_check};
    use super::ddl;
    use crate::vm::opcodes::*;
    // The module is looked up when OP_VCreate runs (`no such module: %s`
    // there); a module registered on the connection connects through the
    // program's copy of `db->aModule`.
    if crate::vtab::vm_modules::find_module(&cvt.module).is_none() {
        p.v.app_modules = p.vars.app_modules.clone();
    }
    // zipfile is the sqlite3 shell's, registered with its filesystem
    // modules (`Connection::register_shell_modules`).
    if cvt.module.eq_ignore_ascii_case("zipfile")
        && !p
            .vars
            .conn_ext
            .as_ref()
            .is_some_and(|e| e.shell_fsdir.get())
    {
        return Err(Error::Error(format!("no such module: {}", cvt.module)));
    }
    // sqlite3StartTable(pParse, pName1, pName2, 0, 0, 1, ifNotExists)
    let i_db = ddl::two_part_name(p, cvt.schema.as_deref())?;
    if p.nested == 0 {
        ddl::check_object_name(&cvt.name)?;
    }
    let z_db = String::from(p.db_name(i_db));
    // The parse goes on past sqlite3VtabBeginParse unless it failed: an
    // error in the arguments is raised then.
    let deferred = &cvt.deferred_error;
    if !auth_check(
        p,
        action::INSERT,
        Some(ddl::schema_table_name(i_db)),
        None,
        Some(&z_db),
    )? {
        return ddl::raise_deferred(deferred);
    }
    if let Some(o) = ddl::find_table_obj_in(p, i_db, &cvt.name) {
        if !cvt.if_not_exists {
            return Err(ddl::already_exists(p, o, "table"));
        }
        ddl::raise_deferred(deferred)?;
        p.code_verify_schema(i_db);
        ddl::sqlite3_force_not_read_only(p);
        return Ok(());
    }
    if ddl::find_index_obj_in(p, i_db, &cvt.name).is_some() {
        return Err(Error::Error(alloc::format!(
            "there is already an index named {}",
            cvt.name
        )));
    }
    p.begin_write_operation(true, i_db);
    p.v.add_op0(OP_VBegin);
    ddl::sqlite3_start_table_code(p, i_db, true);
    // sqlite3VtabBeginParse: the SQLITE_CREATE_VTABLE authorization.
    if !auth_check(
        p,
        action::CREATE_VTABLE,
        Some(&cvt.name),
        Some(&cvt.module),
        Some(&z_db),
    )? {
        return ddl::raise_deferred(deferred);
    }
    ddl::raise_deferred(deferred)?;
    // sqlite3VtabFinishParse
    p.may_abort();
    let z_stmt = format!(
        "CREATE VIRTUAL TABLE {}",
        ddl::name_to_end(ddl::z_sql(p)?, "table")?
    );
    ddl::stored_sql_parses(p, &cvt.name, &z_stmt)?;
    let sql = format!(
        "UPDATE {}.sqlite_master SET type='table', name={}, tbl_name={}, rootpage=0, sql={} WHERE rowid=#{}",
        ddl::db_prefix(p, i_db),
        ddl::quote_q(Some(&cvt.name)),
        ddl::quote_q(Some(&cvt.name)),
        ddl::quote_q(Some(&z_stmt)),
        p.ddl.reg_rowid
    );
    ddl::sqlite3_nested_parse(p, &sql)?;
    ddl::sqlite3_change_cookie(p, i_db);
    p.v.add_op0(OP_Expire);
    let z_where = format!(
        "name={} AND sql={}",
        ddl::quote_q(Some(&cvt.name)),
        ddl::quote_q(Some(&z_stmt))
    );
    ddl::sqlite3_vdbe_add_parse_schema_op(p, i_db, z_where, 0);
    let i_reg = p.alloc_mem();
    p.v.load_string(i_reg, &cvt.name);
    p.v.add_op2(OP_VCreate, i_db, i_reg);
    Ok(())
}

/// The eponymous-virtual-table branch of `sqlite3LocateTable` for one FROM
/// term (`FROM json_each(x)`, `FROM pragma_table_info`): `Some(item)` when
/// `t` names a virtual table of the schema, or a built-in eponymous module
/// that no table or view of that name shadows. The function arguments are
/// attached later, in source order, by [`src_item_func_args`].
pub fn src_item_vtab(p: &mut Parse, t: &ast::TableRef) -> Result<Option<SrcItem>> {
    if t.subquery.is_some() {
        return Ok(None);
    }
    let tab = match sqlite3_locate_vtab(p, t.schema.as_deref(), &t.name)? {
        Some(tab) => tab,
        None => {
            // An eponymous table: sqlite3LocateTable finds it whatever the
            // qualifier.
            match super::build::sqlite3_locate_db(p, t.schema.as_deref(), &t.name) {
                Ok(super::build::Located::Missing(_)) => {}
                _ => return Ok(None),
            }
            let Some(tab) = sqlite3_vtab_eponymous_table(&t.name, p.vars.conn_ext.as_deref())?
            else {
                return Ok(None);
            };
            tab
        }
    };
    vtab_from_ddl_check(p, &tab)?;
    let (not_indexed, z_indexed_by) = vtab_index_hint(p, &tab, t.index_hint.as_ref())?;
    Ok(Some(SrcItem {
        z_name: t.name.clone(),
        z_alias: t.alias.clone(),
        z_database: t.schema.clone(),
        p_tab: Some(tab),
        i_cursor: -1,
        not_indexed,
        z_indexed_by,
        // The arguments are converted by src_item_func_args.
        func_args: t.tvf_args.as_ref().map(|_| ExprList::default()),
        ..SrcItem::default()
    }))
}

/// `sqlite3SrcListFuncArgs`: convert the table-valued-function arguments of
/// FROM term `item` (parsed as `t`), in source order.
pub fn src_item_func_args(p: &mut Parse, t: &ast::TableRef, item: &mut SrcItem) -> Result<()> {
    if item.func_args.is_none() {
        return Ok(());
    }
    let mut l = ExprList::default();
    for a in t.tvf_args.as_deref().unwrap_or(&[]) {
        l.append(expr_from_ast(a, &mut p.vars)?);
    }
    item.func_args = Some(l);
    Ok(())
}

/// `sqlite3WhereTabFuncArgs`: each table-valued-function argument becomes a
/// `hidden_column = +arg` WHERE term.
pub fn sqlite3_where_tab_func_args(
    p: &mut Parse,
    item: &SrcItem,
    wc: &mut crate::vm::planner::WhereClause,
    n_uid: &mut u32,
) -> Result<()> {
    let Some(args) = item.func_args.clone() else {
        return Ok(());
    };
    let tab = item.p_tab.clone().expect("table");
    if !tab.is_virtual() {
        let msg = format!("'{}' is not a function", item.z_name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    let mut k = 0usize;
    for (j, arg) in args.a.iter().enumerate() {
        while k < tab.a_col.len() && tab.a_col[k].col_flags & COLFLAG_HIDDEN == 0 {
            k += 1;
        }
        if k >= tab.a_col.len() {
            let msg = format!("too many arguments on {}() - max {j}", tab.name);
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
        let mut col = Expr::leaf(TK_COLUMN);
        col.i_table = item.i_cursor;
        col.i_column = k as i16;
        col.y_tab = Some(Rc::clone(&tab));
        col.aff_expr = tab.a_col[k].affinity;
        k += 1;
        let rhs = Expr::pexpr(TK_UPLUS, Some(arg.p_expr.clone()), None);
        let mut term = Expr::pexpr(TK_EQ, Some(col), Some(rhs));
        let join_type = if item.jointype & (JT_LEFT | JT_RIGHT) != 0 {
            EP_OuterON
        } else {
            EP_InnerON
        };
        super::from::sqlite3_set_join_expr(&mut term, item.i_cursor, join_type);
        crate::vm::planner::whereexpr::where_clause_insert(wc, n_uid, term, 0x0001);
    }
    Ok(())
}

/// `whereAddLimitExpr`.
fn where_add_limit_expr(
    p: &mut Parse,
    wc: &mut crate::vm::planner::WhereClause,
    n_uid: &mut u32,
    i_reg: i32,
    e: &Expr,
    i_csr: i32,
    e_match_op: u8,
) {
    let val = match super::select::expr_is_integer(e, false) {
        Some(v) if v >= 0 => Expr::int(v),
        _ => {
            let mut r = Expr::leaf(TK_REGISTER);
            r.i_table = i_reg;
            r
        }
    };
    let _ = p;
    let new = Expr::pexpr(TK_MATCH, None, Some(val));
    let idx = crate::vm::planner::whereexpr::where_clause_insert(
        wc,
        n_uid,
        new,
        crate::vm::planner::TERM_DYNAMIC | crate::vm::planner::TERM_VIRTUAL,
    );
    let t = &mut wc.a[idx];
    t.left_cursor = i_csr;
    t.e_operator = crate::vm::planner::WO_AUX;
    t.e_match_op = e_match_op;
}

/// `TK_MATCH`.
pub const TK_MATCH: u8 = 47;

/// `sqlite3WhereAddLimit`: pass the LIMIT / OFFSET of a single-virtual-table
/// SELECT to `xBestIndex` as `WO_AUX` terms. `src` is the SELECT's FROM
/// clause (`p->pSrc`).
pub fn sqlite3_where_add_limit(
    p: &mut Parse,
    wc: &mut crate::vm::planner::WhereClause,
    n_uid: &mut u32,
    sel: &Select,
    src: &SrcList,
) {
    use crate::vm::planner::{KEYINFO_ORDER_BIGNULL, TERM_CODED};
    let Some((l, o)) = &sel.p_limit else { return };
    let (i_limit, i_offset) = (sel.i_limit, sel.i_offset);
    let order_by = sel.p_order_by.as_ref();
    if sel.p_group_by.is_some()
        || sel.sel_flags & (SF_Distinct | SF_Aggregate) != 0
        || src.a.len() != 1
        || !src.a[0].p_tab.as_ref().is_some_and(|t| t.is_virtual())
    {
        return;
    }
    let i_csr = src.a[0].i_cursor;
    for ii in 0..wc.a.len() {
        let t = &wc.a[ii];
        if t.wt_flags & TERM_CODED != 0 {
            continue;
        }
        if t.n_child != 0 {
            continue;
        }
        if t.left_cursor == i_csr && t.prereq_right == 0 {
            continue;
        }
        if t.i_parent >= 0 {
            let parent = &wc.a[t.i_parent as usize];
            if parent.left_cursor == i_csr && parent.prereq_right == 0 && parent.n_child == 1 {
                continue;
            }
        }
        return;
    }
    if let Some(ob) = order_by {
        for it in &ob.a {
            let e = &it.p_expr;
            if e.op != TK_COLUMN || e.i_table != i_csr {
                return;
            }
            if it.sort_flags & KEYINFO_ORDER_BIGNULL != 0 {
                return;
            }
        }
    }
    let compound = sel.sel_flags & super::select::SF_Compound != 0;
    if i_offset != 0
        && !compound
        && let Some(o) = o
    {
        where_add_limit_expr(
            p,
            wc,
            n_uid,
            i_offset,
            o,
            i_csr,
            SQLITE_INDEX_CONSTRAINT_OFFSET,
        );
    }
    if i_offset == 0 || !compound {
        where_add_limit_expr(
            p,
            wc,
            n_uid,
            i_limit,
            l,
            i_csr,
            SQLITE_INDEX_CONSTRAINT_LIMIT,
        );
    }
}

/// Remember the virtual table an `OP_VDestroy` drops: the opcode finds it
/// by name (`sqlite3FindTable` in `sqlite3VtabCallDestroy`), after the
/// program has already deleted its `sqlite_schema` row.
pub fn sqlite3_vtab_note_destroy(p: &mut Parse, vt: &Rc<VTable>) {
    p.vtab_destroy.push(Rc::clone(vt));
}

/// The virtual-table part of `sqlite3VdbeMakeReady`: a program that uses a
/// virtual table (or calls a function a virtual table overloads) keeps the database names (`db->aDb[].zDbSName`, which the
/// modules resolve schema arguments with) and the tables its `OP_VDestroy`
/// drops.
pub fn sqlite3_vtab_finish(p: &mut Parse) {
    use crate::vm::opcodes::*;
    let uses_vtab = p.v.a_op.iter().any(|o| {
        matches!(
            o.opcode,
            OP_VBegin
                | OP_VCreate
                | OP_VDestroy
                | OP_VOpen
                | OP_VCheck
                | OP_VInitIn
                | OP_VColumn
                | OP_VRename
                | OP_VFilter
                | OP_VUpdate
                | OP_VNext
        ) || (matches!(o.opcode, OP_Function | OP_PureFunc)
            && matches!(&o.p4, crate::vm::vdbe::P4::FuncCtx(d, _)
                if d.vtab_func.is_some() || d.name == "rtreecheck"))
    });
    if uses_vtab {
        p.v.vtab_db_names = (0..p.n_db()).map(|i| String::from(p.db_name(i))).collect();
        p.v.vtab_db_flags = p.trig.db_flags;
        p.v.vtab_destroy = core::mem::take(&mut p.vtab_destroy);
    }
}

/// `sqlite3VtabUsesAllSchemas`: a module that may read (and write) any
/// database (`sqlite_dbpage`) makes the statement verify every schema, and
/// a writing statement write every database.
pub fn sqlite3_vtab_uses_all_schemas(p: &mut Parse) {
    let n_db = p.n_db();
    for i in 0..n_db {
        p.code_verify_schema(i);
    }
    if p.write_mask != 0 {
        for i in 0..n_db {
            p.begin_write_operation(false, i);
        }
    }
}

/// `updateVirtualTable` (update.c): an UPDATE of a virtual table, without
/// a FROM clause. Every row the WHERE scan visits is handed to `xUpdate`
/// (`OP_VUpdate`) with its old rowid, new rowid and new column values; the
/// unchanged columns are read with `OP_VColumn` + `OPFLAG_NOCHNG`
/// (`sqlite3_vtab_nochange`). Unless the scan visits at most one row, the
/// rows are first collected in an ephemeral table.
#[allow(clippy::too_many_arguments)]
pub fn update_virtual_table(
    p: &mut Parse,
    src: &SrcList,
    tab: &Rc<Table>,
    changes: &[(String, Expr)],
    p_rowid: Option<&Expr>,
    a_x_ref: &[i32],
    p_where: Option<&Expr>,
    on_error: u8,
) -> Result<()> {
    use crate::vm::opcodes::*;
    use crate::vm::planner::{
        ONEPASS_OFF, WHERE_ONEPASS_DESIRED, sqlite3_where_begin, sqlite3_where_end,
    };
    use crate::vm::schema::{OE_ABORT, OE_DEFAULT};
    use crate::vm::vdbe::P4;
    let vt = tab.vtab.clone().expect("virtual table");
    let n_arg = 2 + tab.n_col();
    let i_csr = src.a[0].i_cursor;
    let eph_tab = p.n_tab;
    p.n_tab += 1;
    let addr = p.v.add_op2(OP_OpenEphemeral, eph_tab, n_arg);
    let reg_arg = p.n_mem + 1;
    p.n_mem += n_arg;
    let mut wi = None;
    let e_one_pass;
    if src.a.len() > 1 {
        // UPDATE … FROM: the FROM query writes the VUpdate argument rows
        // (the old rowid, the new one, every column) into the ephemeral
        // table (updateFromSelect).
        let pk = (!tab.has_rowid())
            .then(|| without_rowid_pk(tab))
            .transpose()?;
        let mut list: Vec<(String, Expr)> = Vec::with_capacity(n_arg as usize - 1);
        let row = match &pk {
            None => match p_rowid {
                Some(e) => e.clone(),
                None => Expr::pexpr(super::update::TK_ROW, None, None),
            },
            Some(k) => {
                let i_pk = k.ai_column[0] as usize;
                if a_x_ref[i_pk] >= 0 {
                    changes[a_x_ref[i_pk] as usize].1.clone()
                } else {
                    super::update::expr_row_column(i_pk as i32)
                }
            }
        };
        list.push((String::new(), row));
        for i in 0..tab.n_col() as usize {
            if a_x_ref[i] >= 0 {
                list.push((String::new(), changes[a_x_ref[i] as usize].1.clone()));
            } else {
                let mut e = super::update::expr_row_column(i as i32);
                e.op2 = crate::vm::vdbe::exec_vtab::OPFLAG_NOCHNG as u8;
                list.push((String::new(), e));
            }
        }
        super::update::update_from_select(p, eph_tab, pk.as_deref(), &list, src, p_where)?;
        e_one_pass = ONEPASS_OFF;
    } else {
        p.n_mem += 1;
        let reg_rec = p.n_mem;
        p.n_mem += 1;
        let reg_rowid = p.n_mem;

        // Start scanning the virtual table.
        let w = sqlite3_where_begin(p, src, p_where, None, None, None, WHERE_ONEPASS_DESIRED, 0)?;
        // Populate the argument registers.
        for i in 0..tab.n_col() as usize {
            if a_x_ref[i] >= 0 {
                let e = changes[a_x_ref[i] as usize].1.clone();
                super::expr::sqlite3_expr_code(p, &e, reg_arg + 2 + i as i32)?;
            } else {
                p.v.add_op3(OP_VColumn, i_csr, i as i32, reg_arg + 2 + i as i32);
                p.v.change_p5(crate::vm::vdbe::exec_vtab::OPFLAG_NOCHNG);
            }
        }
        if tab.has_rowid() {
            p.v.add_op2(OP_Rowid, i_csr, reg_arg);
            match p_rowid {
                Some(e) => {
                    let e = e.clone();
                    super::expr::sqlite3_expr_code(p, &e, reg_arg + 1)?;
                }
                None => {
                    p.v.add_op2(OP_Rowid, i_csr, reg_arg + 1);
                }
            }
        } else {
            // The PRIMARY KEY column stands for the rowid.
            let i_pk = without_rowid_pk(tab)?.ai_column[0] as i32;
            p.v.add_op3(OP_VColumn, i_csr, i_pk, reg_arg);
            p.v.add_op2(OP_SCopy, reg_arg + 2 + i_pk, reg_arg + 1);
        }
        e_one_pass = w.ok_one_pass().0;
        if e_one_pass != ONEPASS_OFF {
            // No-op the OP_OpenEphemeral coded above.
            p.v.change_to_noop(addr);
            p.v.add_op1(OP_Close, i_csr);
        } else {
            // Collect the argument rows in the ephemeral table.
            p.multi_write();
            p.v.add_op3(OP_MakeRecord, reg_arg, n_arg, reg_rec);
            p.v.add_op2(OP_NewRowid, eph_tab, reg_rowid);
            p.v.add_op3(OP_Insert, eph_tab, reg_rec, reg_rowid);
        }
        wi = Some(w);
    }
    let mut addr_rewind = 0;
    if e_one_pass == ONEPASS_OFF {
        // End the virtual table scan.
        if let Some(w) = wi.take() {
            sqlite3_where_end(p, w)?;
        }
        addr_rewind = p.v.add_op1(OP_Rewind, eph_tab);
        for i in 0..n_arg {
            p.v.add_op3(OP_Column, eph_tab, i, reg_arg + i);
        }
    }
    sqlite3_vtab_make_writable(p, tab);
    p.v.add_op4(OP_VUpdate, 0, n_arg, reg_arg, P4::Vtab(vt));
    p.v.change_p5(if on_error == OE_DEFAULT {
        OE_ABORT
    } else {
        on_error
    } as u16);
    p.may_abort();
    match wi {
        Some(wi) => sqlite3_where_end(p, wi)?,
        None => {
            p.v.add_op2(OP_Next, eph_tab, addr_rewind + 1);
            p.v.jump_here(addr_rewind);
            p.v.add_op2(OP_Close, eph_tab, 0);
        }
    }
    Ok(())
}

/// The PRIMARY KEY of a writable WITHOUT ROWID virtual table: a single
/// column (`sqlite3_declare_vtab` rejects any other declaration of a module
/// with `xUpdate`).
fn without_rowid_pk(tab: &Table) -> Result<Rc<crate::vm::schema::Index>> {
    tab.pk_index()
        .filter(|k| k.n_key_col == 1)
        .cloned()
        .ok_or_else(|| super::internal_error("WITHOUT ROWID virtual table key"))
}

/// Compile a statement a module runs on its own database (the nested
/// `sqlite3_prepare_v3` of a module method): the program is compiled
/// against the current catalog of `src`, which it addresses as `main`.
pub fn sqlite3_vtab_nested_prepare(
    src: &dyn crate::pager::PageSource,
    sql: &str,
) -> Result<crate::vm::vdbe::Vdbe> {
    let schema = crate::schema::Schema::read(src)?;
    let cookie = src.header().schema_cookie;
    let vs = crate::vm::schema::VmSchema::of(&schema, cookie)?;
    let stmt = crate::sql::parse_one(sql)?;
    super::sqlite3_prepare(&stmt, vs)
}

/// [`sqlite3_vtab_nested_prepare`] with `SQLITE_PREPARE_FROM_DDL` (as
/// FTS3/FTS4 and FTS5 prepare their statements since 3.55): a risky
/// virtual table or function in it is an `unsafe use of …` unless the
/// calling statement's `db_flags` trust the schema.
pub fn sqlite3_vtab_nested_prepare_from_ddl(
    src: &dyn crate::pager::PageSource,
    sql: &str,
    db_flags: u32,
) -> Result<crate::vm::vdbe::Vdbe> {
    sqlite3_vtab_nested_prepare_auth(src, sql, db_flags, None)
}

/// [`sqlite3_vtab_nested_prepare_from_ddl`] compiled with the authorizer
/// `auth` (the answers the module's statement got at its prepare, see
/// `crate::vtab::vm_internal::replay_ignores`).
pub fn sqlite3_vtab_nested_prepare_auth(
    src: &dyn crate::pager::PageSource,
    sql: &str,
    db_flags: u32,
    auth: Option<super::auth::Authorizer>,
) -> Result<crate::vm::vdbe::Vdbe> {
    let schema = crate::schema::Schema::read(src)?;
    let cookie = src.header().schema_cookie;
    let vs = crate::vm::schema::VmSchema::of(&schema, cookie)?;
    let stmt = crate::sql::parse_one(sql)?;
    let ctx = super::PrepareCtx {
        db_flags: super::resolve::SQLITE_DqsDML
            | super::resolve::SQLITE_DqsDDL
            | (db_flags & SQLITE_TRUSTED_SCHEMA),
        from_ddl: true,
        auth,
        ..super::PrepareCtx::default()
    };
    super::sqlite3_prepare_ctx(&stmt, vs, ctx)
}

/// Run a program compiled by [`sqlite3_vtab_nested_prepare`] on database
/// `i_db` of the module call's connection, with parameters `vars`: the
/// result rows (at most `limit`).
pub fn sqlite3_vtab_nested_run(
    ctx: &mut VtabCtx<'_, '_>,
    i_db: i32,
    prog: &crate::vm::vdbe::Vdbe,
    vars: &[crate::value::Value],
    limit: Option<usize>,
) -> Result<Vec<Vec<crate::value::Value>>> {
    use crate::vm::vdbe::exec::{PagerRef, StepResult, VdbeExec};
    let env = &mut *ctx.env;
    let last = env.last_insert_rowid;
    let host = env.func_host;
    let main = match env.db_mut(i_db) {
        PagerRef::Read(p) => PagerRef::Read(*p),
        PagerRef::Write(w) => PagerRef::Write(w),
    };
    let mut sub = VdbeEnv {
        main,
        vars,
        last_insert_rowid: last,
        func_host: host,
        row_changes: None,
        aux: Vec::new(),
    };
    let mut exec = VdbeExec::new(prog);
    let mut rows = Vec::new();
    loop {
        if limit.is_some_and(|n| rows.len() >= n) {
            break;
        }
        match exec.step(&mut sub)? {
            StepResult::Row => rows.push(exec.result_row().iter().map(Mem::to_value).collect()),
            StepResult::Done => break,
        }
    }
    Ok(rows)
}
