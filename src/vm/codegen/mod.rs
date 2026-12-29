//! The code generator: [`Parse`] (sqliteInt.h) and the statement compilers.
//!
//! [`sqlite3_prepare`] is the entry point: it turns one parsed statement into
//! a ready [`Vdbe`] program (`sqlite3RunParser` → `sqlite3FinishCoding` →
//! `sqlite3VdbeMakeReady`), or returns [`Error::Unsupported`] when some part
//! of the statement is not ported yet (the statement's error).

pub mod aggregate;
pub mod alter;
pub mod analyze;
pub mod attach;
pub mod auth;
pub mod autoinc;
pub mod build;
pub mod cte;
pub mod ddl;
pub mod delete;
pub mod expr;
pub mod fkey;
pub mod from;
pub mod func;
pub mod generated;
pub mod insert;
pub mod pragma;
pub mod resolve;
pub mod returning;
pub mod select;
pub mod subquery;
pub mod tree;
pub mod trigger;
pub mod txn;
pub mod update;
pub mod upsert;
pub mod vacuum;
pub mod vtab;
pub mod window;

use crate::error::{Error, Result};
use crate::sql::ast::Statement;
use crate::vm::opcodes::*;
use crate::vm::schema::VmSchema;
use crate::vm::vdbe::Vdbe;
use crate::vm::vdbe::vdbeaux::Labels;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use tree::{ExprList, VarList};

/// `sqlite3IsRowid`: whether `z` is one of the rowid aliases.
pub fn is_rowid_name(z: &str) -> bool {
    z.eq_ignore_ascii_case("_rowid_")
        || z.eq_ignore_ascii_case("rowid")
        || z.eq_ignore_ascii_case("oid")
}

/// The code-generation context (`struct Parse`).
pub struct Parse {
    /// `pVdbe`: the program under construction.
    pub v: Vdbe,
    /// `nLabel`/`aLabel`.
    pub labels: Labels,
    /// `nMem`: registers used so far.
    pub n_mem: i32,
    /// `nTab`: cursors used so far.
    pub n_tab: i32,
    /// `nTempReg` / `aTempReg[8]`: the temporary-register cache.
    pub a_temp_reg: Vec<i32>,
    /// `nRangeReg`.
    pub n_range_reg: i32,
    /// `iRangeReg`.
    pub i_range_reg: i32,
    /// `okConstFactor`.
    pub ok_const_factor: bool,
    /// `pConstExpr`: constant expressions coded in the prologue.
    pub p_const_expr: Option<ExprList>,
    /// `cookieMask`.
    pub cookie_mask: u32,
    /// `writeMask`.
    pub write_mask: u32,
    /// `isMultiWrite`.
    pub is_multi_write: bool,
    /// `mayAbort`.
    pub may_abort: bool,
    /// `iSelfTab`.
    pub i_self_tab: i32,
    /// `nQueryLoop`: estimated number of iterations of the outer loop.
    pub n_query_loop: i16,
    /// Variables (`nVar` / `pVList`).
    pub vars: VarList,
    /// The main database's schema objects.
    pub schema: Rc<VmSchema>,
    /// `nErr` + `zErrMsg`.
    pub z_err_msg: Option<String>,
    /// INSERT package: AUTOINCREMENT and RETURNING state (`pAinc`,
    /// `u1.d.pReturning`).
    pub ins: insert::InsertParse,
    /// Aggregates area: the `AggInfo` objects, the `NC_UEList` result set
    /// and `nSelect`.
    pub agg: aggregate::AggParse,
    // --- planner package (EXPLAIN QUERY PLAN) ---
    /// `explain`: 2 while coding for `EXPLAIN QUERY PLAN`.
    pub explain: u8,
    /// `sqlite3ParseToplevel(pParse)->explain`: the `explain` of the
    /// top-level parse (a trigger's sub-parse keeps its own `explain` 0, but
    /// its WHERE loops still code their `OP_Explain`).
    pub explain_top: u8,
    /// `codeInteger`'s "hex literal too big" of the last too-big hex literal
    /// coded, with its byte offset (raised once coding ends).
    pub hex_err: Option<(String, usize)>,
    /// `addrExplain`: address of the current (parent) `OP_Explain`.
    pub addr_explain: i32,
    /// DML package 2: the transient `COLFLAG_NOTAVAIL`/`COLFLAG_BUSY` bits
    /// of generated columns being coded.
    pub gen_cols: generated::GenParse,
    /// DML package 2: `db->flags & SQLITE_IgnoreChecks` (`PRAGMA
    /// ignore_check_constraints`): CHECK constraints are not coded.
    pub ignore_checks: bool,
    /// `pParse->prepFlags & SQLITE_PREPARE_FROM_DDL`: a statement a module
    /// prepares for itself (FTS3/FTS4, FTS5), which may use risky virtual
    /// tables and functions only as a view or trigger could.
    pub prep_from_ddl: bool,
    /// Subqueries area: WITH stack, enclosing name contexts, IN-RHS
    /// subroutine signatures.
    pub sq: subquery::SubqueryParse,
    /// Triggers/FK area: trigger sub-program state (`pTriggerTab`,
    /// `pTriggerPrg`, `oldmask`/`newmask`, `db->flags`, …).
    pub trig: trigger::TriggerParse,
    /// DDL area: `nested` (the `sqlite3NestedParse` depth; 0 = top level).
    pub nested: u8,
    /// DDL area: the statement text and connection facts the DDL compilers
    /// read (`sNameToken`, `u1.cr`, `db->flags`, …).
    pub ddl: ddl::DdlParse,
    /// Planner package 2: `pIdxEpr`, `pIdxPartExpr` and the resolved
    /// expressions of the partial / expression indexes being planned.
    pub wh: crate::vm::planner::WhereParse,
    /// Shared-cache table locks (`nTableLock` / `aTableLock`).
    pub table_locks: build::TableLocks,
    /// `db->xPreUpdateCallback != 0` (a session is recording): DELETE
    /// does not use the truncate optimization.
    pub pre_update_hook: bool,
    /// Error offsets: `db->errByteOffset` for the error in `z_err_msg`
    /// (`sqlite3RecordErrorOffsetOfExpr`), reported as `sqlite3_error_offset`.
    pub err_offset: resolve::ErrOffset,
    /// A select stopped at a `pParse->nErr` check after an error recorded
    /// while coding (`sqlite3WhereBegin` returning 0): the
    /// `sqlite3Select` of a subquery failed, and its caller goes on coding.
    pub select_abort: bool,
    /// UPDATE: the subqueries of `SET (a, b) = (SELECT …)`.
    pub upd: update::UpdateParse,
    /// The authorizer (`db->xAuth`) and `zAuthContext`.
    pub auth: auth::AuthParse,
    // -- virtual-table area --
    /// `apVtabLock`: the virtual tables written by the statement, each
    /// given an `OP_VBegin` by `sqlite3FinishCoding`.
    pub vtab_lock: Vec<Rc<vtab::VTable>>,
    /// The virtual tables an `OP_VDestroy` of the program drops (the
    /// in-memory `Table` the opcode finds by name).
    pub vtab_destroy: Vec<Rc<vtab::VTable>>,
}

/// The offset of an error SQLite raises with no message of its own
/// (`sqlite3Error(db, rc)`, which leaves `db->errByteOffset` alone): the
/// connection reports the offset of the previous statement's failed
/// prepare, if that is the last thing that set it.
pub const PRIOR_ERR_OFFSET: usize = usize::MAX - 1;

/// `db->aDb[i]` (`struct Db`) of a database other than `main`.
#[derive(Debug, Clone)]
pub struct VmDb {
    /// `zDbSName`: `temp`, or the `ATTACH … AS` name.
    pub z_db_s_name: String,
    /// `pSchema`.
    pub schema: Rc<VmSchema>,
    /// `sqlite3BtreeIsReadonly(pBt)`.
    pub readonly: bool,
}

impl Parse {
    /// `ENC(db)`: the text encoding of the main database (1 UTF-8, 2
    /// UTF-16le, 3 UTF-16be).
    pub fn enc(&self) -> u8 {
        self.schema.enc.max(1)
    }

    /// `sqlite3LocateCollSeq(pParse, zName)`: the connection's collating
    /// sequence `name` for `ENC(db)` (asking the collation-needed callback
    /// if it is missing), or `None`.
    pub fn locate_coll_seq(&self, name: &str) -> Option<crate::vm::schema::CollSeq> {
        crate::vm::schema::sqlite3_locate_coll_seq(self.vars.colls.as_deref(), self.enc(), name)
    }

    /// `db->aDb[1..]` (schema-shapes area): TEMP, then the attached
    /// databases; empty for an empty TEMP only. Kept in the parser state
    /// ([`VarList::a_db`]) so that sub-parses see it.
    pub fn a_db(&self) -> &[VmDb] {
        self.vars.a_db.as_deref().map_or(&[], |v| &v[..])
    }

    /// The database a view or trigger program being coded is fixed to
    /// ([`VarList::fixed_db`]).
    pub fn fixed_db(&self) -> Option<i32> {
        self.vars.fixed_db
    }

    /// `db->nDb`.
    pub fn n_db(&self) -> i32 {
        1 + (self.a_db().len() as i32).max(1)
    }

    /// `db->aDb[i_db].pSchema`.
    pub fn db_schema(&self, i_db: i32) -> Rc<VmSchema> {
        if i_db <= 0 {
            return Rc::clone(&self.schema);
        }
        match self.a_db().get(i_db as usize - 1) {
            Some(d) => Rc::clone(&d.schema),
            None => VmSchema::empty(i_db),
        }
    }

    /// `db->aDb[i_db].zDbSName`.
    pub fn db_name(&self, i_db: i32) -> &str {
        if i_db <= 0 {
            return "main";
        }
        self.a_db()
            .get(i_db as usize - 1)
            .map_or("temp", |d| d.z_db_s_name.as_str())
    }

    /// `sqlite3FindDbName`: the index of the database named `z_name`
    /// (`main` also matches database 0).
    pub fn find_db_name(&self, z_name: &str) -> Option<i32> {
        for i in (0..self.n_db()).rev() {
            if self.db_name(i).eq_ignore_ascii_case(z_name) {
                return Some(i);
            }
            if i == 0 && z_name.eq_ignore_ascii_case("main") {
                return Some(0);
            }
        }
        None
    }

    /// The databases `sqlite3FindTable` searches for `z_db`: the named one,
    /// or TEMP, main, then the attached databases in order.
    pub fn db_search_order(&self, z_db: Option<&str>) -> Vec<i32> {
        match z_db {
            Some(z) => self.find_db_name(z).into_iter().collect(),
            None => (0..self.n_db())
                .map(|i| if i < 2 { i ^ 1 } else { i })
                .collect(),
        }
    }
}

impl Parse {
    /// A fresh context; `sqlite3GetVdbe` → `sqlite3VdbeCreate` adds `OP_Init`.
    pub fn new(schema: Rc<VmSchema>) -> Parse {
        let mut p = Parse {
            v: Vdbe::default(),
            labels: Labels::default(),
            n_mem: 0,
            n_tab: 0,
            a_temp_reg: Vec::new(),
            n_range_reg: 0,
            i_range_reg: 0,
            ok_const_factor: true,
            p_const_expr: None,
            cookie_mask: 0,
            write_mask: 0,
            is_multi_write: false,
            may_abort: false,
            i_self_tab: 0,
            n_query_loop: 0,
            vars: VarList::default(),
            schema,
            z_err_msg: None,
            ins: insert::InsertParse::default(),
            agg: aggregate::AggParse::default(),
            explain: 0,
            explain_top: 0,
            hex_err: None,
            addr_explain: 0,
            gen_cols: generated::GenParse::default(),
            ignore_checks: false,
            prep_from_ddl: false,
            sq: subquery::SubqueryParse::default(),
            trig: trigger::TriggerParse::default(),
            nested: 0,
            ddl: ddl::DdlParse::default(),
            wh: crate::vm::planner::WhereParse::default(),
            table_locks: build::TableLocks::default(),
            pre_update_hook: false,
            err_offset: resolve::ErrOffset::Unknown,
            select_abort: false,
            upd: update::UpdateParse::default(),
            auth: auth::AuthParse::default(),
            vtab_lock: Vec::new(),
            vtab_destroy: Vec::new(),
        };
        p.vars.schema = Some(p.schema.clone());
        // The default `db->flags` the code generators read: DQS on.
        p.trig.db_flags = resolve::SQLITE_DqsDML | resolve::SQLITE_DqsDDL;
        p.v.add_op2(OP_Init, 0, 1);
        p
    }

    /// `pParse->nErr > 0` while coding: an error is recorded (by
    /// `sqlite3ErrorMsg`, coding going on).
    pub fn has_error(&self) -> bool {
        self.z_err_msg.is_some() || self.hex_err.is_some()
    }

    /// `sqlite3ErrorMsg`: record an error (the first one wins).
    pub fn error_msg(&mut self, msg: String) {
        if self.z_err_msg.is_none() {
            self.z_err_msg = Some(msg);
        }
    }

    /// The result of the `sqlite3Select` of a subquery: `Ok(false)` when it
    /// failed at a `pParse->nErr` check after an error recorded while
    /// coding (the caller goes on coding; the statement fails in
    /// [`finish_coding`](Self::finish_coding)).
    pub fn subquery_select_result(&mut self, r: Result<()>) -> Result<bool> {
        match r {
            Ok(()) => Ok(true),
            Err(Error::Error(_)) if self.select_abort && self.z_err_msg.is_some() => {
                self.select_abort = false;
                Ok(false)
            }
            Err(e) => Err(e),
        }
    }

    /// `sqlite3VdbeMakeLabel`.
    pub fn make_label(&mut self) -> i32 {
        self.labels.make_label()
    }
    /// `sqlite3VdbeResolveLabel`.
    pub fn resolve_label(&mut self, x: i32) {
        let addr = self.v.current_addr();
        self.labels.resolve_label(x, addr);
    }

    /// `sqlite3GetTempReg`.
    pub fn get_temp_reg(&mut self) -> i32 {
        match self.a_temp_reg.pop() {
            Some(r) => r,
            None => {
                self.n_mem += 1;
                self.n_mem
            }
        }
    }
    /// `sqlite3ReleaseTempReg`.
    pub fn release_temp_reg(&mut self, i_reg: i32) {
        if i_reg != 0 && self.a_temp_reg.len() < 8 {
            self.a_temp_reg.push(i_reg);
        }
    }
    /// `sqlite3GetTempRange`.
    pub fn get_temp_range(&mut self, n_reg: i32) -> i32 {
        if n_reg == 1 {
            return self.get_temp_reg();
        }
        let i = self.i_range_reg;
        let n = self.n_range_reg;
        if n_reg <= n {
            self.i_range_reg += n_reg;
            self.n_range_reg -= n_reg;
            i
        } else {
            let i = self.n_mem + 1;
            self.n_mem += n_reg;
            i
        }
    }
    /// `sqlite3ReleaseTempRange`.
    pub fn release_temp_range(&mut self, i_reg: i32, n_reg: i32) {
        if n_reg == 1 {
            self.release_temp_reg(i_reg);
            return;
        }
        if n_reg > self.n_range_reg {
            self.n_range_reg = n_reg;
            self.i_range_reg = i_reg;
        }
    }
    /// `sqlite3ClearTempRegCache`.
    pub fn clear_temp_reg_cache(&mut self) {
        self.a_temp_reg.clear();
        self.n_range_reg = 0;
    }
    /// `sqlite3TouchRegister`.
    pub fn touch_register(&mut self, i_reg: i32) {
        if self.n_mem < i_reg {
            self.n_mem = i_reg;
        }
    }
    /// `++pParse->nMem`.
    pub fn alloc_mem(&mut self) -> i32 {
        self.n_mem += 1;
        self.n_mem
    }
    /// `sqlite3VdbeEndCoroutine`.
    pub fn end_coroutine(&mut self, reg_yield: i32) {
        self.v.end_coroutine_op(reg_yield);
        self.clear_temp_reg_cache();
    }

    /// `sqlite3CodeVerifySchema`.
    pub fn code_verify_schema(&mut self, i_db: i32) {
        // sqlite3OpenTempDatabase, the first time TEMP is named: under
        // EXPLAIN only a nested statement (whose `pParse->explain` is 0)
        // opens it; otherwise the run does.
        if i_db == 1 && self.cookie_mask & 2 == 0 && self.nested > 0 && !self.ddl.temp_open {
            self.ddl.temp_opened.set(true);
        }
        self.cookie_mask |= 1 << i_db;
    }
    /// `sqlite3BeginWriteOperation`.
    pub fn begin_write_operation(&mut self, set_statement: bool, i_db: i32) {
        self.code_verify_schema(i_db);
        self.write_mask |= 1 << i_db;
        self.is_multi_write |= set_statement;
    }
    /// `sqlite3MultiWrite`.
    pub fn multi_write(&mut self) {
        self.is_multi_write = true;
    }
    /// `sqlite3MayAbort`.
    pub fn may_abort(&mut self) {
        self.may_abort = true;
    }

    /// The error a code generator recorded without stopping (SQLite's
    /// `pParse->nErr` after a `sqlite3ErrorMsg` while coding), if any.
    pub fn pending_coding_error(&self) -> Option<Error> {
        if let Some(m) = &self.z_err_msg {
            return Some(Error::Error(m.clone()));
        }
        self.hex_err
            .as_ref()
            .map(|(m, o)| Error::ParseAt(m.clone(), *o))
    }

    /// `sqlite3FinishCoding` (main database only) + `sqlite3VdbeMakeReady`.
    pub fn finish_coding(mut self) -> Result<Vdbe> {
        if let Some(m) = self.z_err_msg.clone() {
            // With the offset its `%#T` recorded, if any.
            return Err(resolve::error_with_offset(&self, Error::Error(m)));
        }
        returning::sqlite3_finish_returning_rows(&mut self);
        self.v.add_op0(OP_Halt);
        self.v.jump_here(0);
        // Every database the statement uses (an unopened TEMP database has
        // schema cookie 0), with its `iGeneration`.
        for i_db in 0..self.n_db() {
            if self.cookie_mask & (1 << i_db) == 0 {
                continue;
            }
            let cookie = self.db_schema(i_db).schema_cookie as i32;
            let generation = self.db_schema(i_db).generation as i32;
            let w = ((self.write_mask >> i_db) & 1) as i32;
            self.v
                .add_op4_int(OP_Transaction, i_db, w, cookie, generation);
            self.v.change_p5(1);
            let sj = self.may_abort && self.is_multi_write;
            self.v
                .comment(alloc::format!("usesStmtJournal={}", i32::from(sj)));
            self.v.uses_stmt_journal = sj;
        }
        for vt in core::mem::take(&mut self.vtab_lock) {
            self.v
                .add_op4(OP_VBegin, 0, 0, 0, crate::vm::vdbe::P4::Vtab(vt));
        }
        build::code_table_locks(&mut self);
        autoinc::sqlite3_autoincrement_begin(&mut self);
        if let Some(list) = self.p_const_expr.take() {
            self.ok_const_factor = false;
            for item in &list.a {
                expr::sqlite3_expr_code(&mut self, &item.p_expr, item.i_const_expr_reg)?;
            }
        }
        returning::sqlite3_finish_returning_open(&mut self);
        self.v.goto(1);
        if let Some(m) = self.z_err_msg.clone() {
            // With the offset its `%#T` recorded, if any.
            return Err(resolve::error_with_offset(&self, Error::Error(m)));
        }
        // (Reported like the parser's errors, as it used to raise it.)
        if let Some((m, ofs)) = self.hex_err.take() {
            return Err(Error::ParseAt(m, ofs));
        }
        // sqlite3VdbeMakeReady
        self.v.n_mem = self.n_mem + 1;
        self.v.n_cursor = self.n_tab;
        self.v.n_var = self.vars.n_var;
        self.v.az_var = self.vars.names.clone();
        self.v.resolve_p2_values(&self.labels);
        trigger::sqlite3_finish_triggers(&mut self)?;
        vtab::sqlite3_vtab_finish(&mut self);
        let enc = self.enc();
        if enc > 1 {
            apply_enc(&mut self.v, enc);
        }
        // The instruction counters exist whenever the scan status is
        // compiled in, with or without a loop to report.
        if crate::vm::planner::where_::is_stmt_scanstatus(&self) {
            self.v.scan = Some(Rc::new(crate::vm::vdbe::scanstatus::ScanState::build(
                &self.v.a_op,
                &self.v.a_sub,
                &self.v.a_scan,
            )));
        }
        Ok(self.v)
    }
}

/// `ENC(db)` of a UTF-16 database in a finished program: the BINARY
/// collating sequences (registered for every encoding, so
/// `sqlite3FindCollSeq(db, ENC(db), …)` finds the UTF-16 one) and the
/// `KeyInfo`s (`pKeyInfo->enc = ENC(db)`) of the program and its trigger
/// sub-programs. The other built-in sequences exist for UTF-8 only and
/// stay `-8`, like SQLite's `synthCollSeq`.
fn apply_enc(v: &mut crate::vm::vdbe::Vdbe, enc: u8) {
    use crate::vm::vdbe::P4;
    let fix = |ops: &mut [crate::vm::vdbe::VdbeOp]| {
        for op in ops {
            match &mut op.p4 {
                P4::CollSeq(c) if c.coll.is_binary() => c.enc = enc,
                // The bodies on the registers read and write UTF-8.
                P4::FuncCtx(_, call) => call.native = None,
                P4::KeyInfo(k) => {
                    let k = Rc::make_mut(k);
                    k.enc = enc;
                    for c in k.a_coll.iter_mut().flatten() {
                        if c.coll.is_binary() {
                            c.enc = enc;
                        }
                    }
                }
                _ => {}
            }
        }
    };
    fix(&mut v.a_op);
    for sub in &mut v.a_sub {
        fix(&mut sub.a_op);
    }
    v.enc = enc;
}

/// Compile one statement into a VDBE program (`sqlite3_prepare`).
///
/// `schema` is the main database's catalog. Returns `Unsupported` for any
/// statement (or part of one) not yet ported.
pub fn sqlite3_prepare(stmt: &Statement, schema: Rc<VmSchema>) -> Result<Vdbe> {
    let ctx = PrepareCtx {
        db_flags: resolve::SQLITE_DqsDML | resolve::SQLITE_DqsDDL,
        ..PrepareCtx::default()
    };
    sqlite3_prepare_ctx(stmt, schema, ctx)
}

/// The connection state that changes the generated code (the parts of
/// `sqlite3 *db` the code generators read).
#[derive(Debug, Clone, Default)]
pub struct PrepareCtx {
    /// `db->flags & SQLITE_IgnoreChecks` (`PRAGMA ignore_check_constraints`):
    /// CHECK constraints are not coded.
    pub ignore_checks: bool,
    /// DDL area: the statement text and the catalog / connection facts the
    /// schema-changing statements need.
    pub ddl: ddl::DdlParse,
    /// Triggers/FK area: the `db->flags` bits the trigger and foreign-key
    /// code generators read (`trigger::SQLITE_RecTriggers`,
    /// `SQLITE_ForeignKeys`, `SQLITE_DeferFKs`).
    pub db_flags: u32,
    /// `sqlite3BtreeSharable` of the main database: the connection is on a
    /// shared cache, so statements take table locks (`OP_TableLock`).
    pub sharable: bool,
    /// `db->xPreUpdateCallback != 0`.
    pub pre_update_hook: bool,
    /// (schema-shapes area) `db->aDb[1..]`: TEMP then the attached
    /// databases; empty for a connection with neither (an empty TEMP).
    pub a_db: Vec<VmDb>,
    /// `db->xAuth`: the authorizer consulted while the statement is
    /// prepared.
    pub auth: Option<auth::Authorizer>,
    /// Functions area: the application-defined scalar functions of the
    /// connection (lowercased names; see `VarList::app_funcs`).
    pub app_funcs: Vec<String>,
    /// `pParse->explain` (misc modules, appended): 1 while compiling for
    /// `EXPLAIN`, 2 for `EXPLAIN QUERY PLAN` (unknown functions are allowed:
    /// `SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION`).
    pub explain: u8,
    /// The connection's settings for the misc modules (appended).
    pub conn_ext: Option<Rc<crate::vtab::vm_stmt::VmConnExt>>,
    // like-registration (appended field):
    /// `Some(case_sensitive)` once `PRAGMA case_sensitive_like` (either
    /// value) re-registered `like` on the connection.
    pub like_case: Option<bool>,
    // registered modules (appended field):
    /// The connection's registered virtual-table modules (`db->aModule`
    /// for the modules of `crate::vtab::VTabModule`).
    pub app_modules: Option<Rc<crate::vtab::vm_app::AppModules>>,
    /// The aggregate functions registered on the connection (lowercased
    /// names; see `VarList::app_aggs`).
    pub app_aggs: Vec<String>,
    // collation registry (appended field):
    /// The connection's collating sequences and collation-needed callback
    /// (`db->aCollSeq`, `db->xCollNeeded`); `None`: the built-ins only.
    pub colls: Option<Rc<crate::collation::Collations>>,
    /// `SQLITE_PREPARE_FROM_DDL` (see `Parse::prep_from_ddl`).
    pub from_ddl: bool,
    /// See [`auth::AuthParse::connect_hook`].
    pub connect_vtabs: bool,
}

/// [`sqlite3_prepare`] with the connection state of `ctx`.
pub fn sqlite3_prepare_ctx(
    stmt: &Statement,
    schema: Rc<VmSchema>,
    mut ctx: PrepareCtx,
) -> Result<Vdbe> {
    // The virtual tables of the modules registered on the connection
    // (`sqlite3VtabCallConnect` through `db->aModule`).
    let schema = match &ctx.app_modules {
        Some(mods) => {
            for d in &mut ctx.a_db {
                d.schema = d.schema.with_app_vtabs(mods);
            }
            schema.with_app_vtabs(mods)
        }
        None => schema,
    };
    // sqlite3LockAndPrepare: an index deactivated by a missing collating
    // sequence (`bNoQuery`, set by sqlite3KeyInfoOfIndex on the catalog's
    // copy) makes the prepare retry without it.
    let mut n_retry = 0;
    loop {
        let before = n_no_query_indexes(&schema, &ctx.a_db);
        let r = sqlite3_prepare_once(stmt, Rc::clone(&schema), ctx.clone());
        match r {
            Err(Error::Error(_) | Error::ErrorAt(..))
                if n_retry < 25 && n_no_query_indexes(&schema, &ctx.a_db) != before =>
            {
                n_retry += 1;
            }
            r => return r,
        }
    }
}

/// The number of deactivated (`bNoQuery`) indexes of the catalogs.
fn n_no_query_indexes(schema: &VmSchema, a_db: &[VmDb]) -> usize {
    core::iter::once(schema)
        .chain(a_db.iter().map(|d| &*d.schema))
        .flat_map(|s| s.tables.iter())
        .flat_map(|t| t.p_index.iter())
        .filter(|ix| ix.b_no_query.get())
        .count()
}

/// One attempt of [`sqlite3_prepare_ctx`] (`sqlite3Prepare`).
fn sqlite3_prepare_once(stmt: &Statement, schema: Rc<VmSchema>, ctx: PrepareCtx) -> Result<Vdbe> {
    let mut p = Parse::new(schema);
    p.ignore_checks = ctx.ignore_checks;
    p.prep_from_ddl = ctx.from_ddl;
    p.trig.db_flags = ctx.db_flags;
    p.ddl = ctx.ddl;
    p.table_locks.sharable = ctx.sharable;
    p.pre_update_hook = ctx.pre_update_hook;
    p.auth.x_auth = ctx.auth;
    p.auth.connect_hook = ctx.connect_vtabs;
    if !ctx.a_db.is_empty() {
        p.vars.a_db = Some(Rc::new(ctx.a_db));
    }
    if !ctx.app_funcs.is_empty() {
        p.vars.app_funcs = Some(Rc::new(ctx.app_funcs));
    }
    p.explain = ctx.explain;
    p.explain_top = ctx.explain;
    p.vars.conn_ext = ctx.conn_ext;
    p.vars.like_case = ctx.like_case;
    p.vars.app_modules = ctx.app_modules;
    if !ctx.app_aggs.is_empty() {
        p.vars.app_aggs = Some(Rc::new(ctx.app_aggs));
    }
    p.vars.colls = ctx.colls;
    let r = match stmt {
        Statement::Select(s) => select::sqlite3_select_stmt(&mut p, s),
        Statement::Insert(i) => insert::sqlite3_insert(&mut p, i),
        Statement::Delete(d) => delete::sqlite3_delete_from(&mut p, d),
        Statement::Update(u) => update::sqlite3_update(&mut p, u),
        _ => ddl::sqlite3_prepare_ddl(&mut p, stmt),
    };
    if let Err(e) = r {
        return Err(resolve::error_with_offset(&p, e));
    }
    p.finish_coding()
}

/// An internal invariant of the code generator was broken (SQLite's
/// `SQLITE_INTERNAL`-class bugs): never reached by any SQL input.
pub(crate) fn internal_error(what: &'static str) -> crate::Error {
    crate::Error::Error(alloc::format!("internal error: {what}"))
}
