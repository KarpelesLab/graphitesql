//! Running statements on the SQLite-port VM (`crate::vm`): preparing
//! (`sqlite3_prepare`, with the connection's program cache), binding and
//! stepping the programs of queries and INSERT / UPDATE / DELETE.
//!
//! The VM is the only engine. A code-generator branch that is not ported
//! yet reports [`Error::Unsupported`](crate::error::Error::Unsupported),
//! which is the statement's error.

use super::{Backend, Connection, Params};
use crate::error::Result;
use crate::sql::ast::{Select, Statement};
use crate::sql::parser::ParseLimits;
use crate::value::{Text, Value};
use crate::vm;
use crate::vm::vdbe::Vdbe;
#[cfg(feature = "capi")]
use crate::vm::vdbe::cursor::{CACHE_STALE, CURTYPE_BTREE};
use crate::vm::vdbe::exec::{
    PagerRef, SQLITE_INSERT, SQLITE_UPDATE, StepResult, VdbeEnv, VdbeExec, VdbeScratch,
};
use crate::vm::vdbe::mem::{MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, Mem};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use super::QueryResult;

/// A program cache entry by statement.
type StmtEntry = (Box<Statement>, Rc<Vdbe>);

/// Programs by SQL text, most recently used first.
type TextList = core::cell::RefCell<Vec<(String, TextKey, Rc<Vdbe>)>>;

/// The connection's prepared VM programs (the `sqlite3_stmt` reuse of
/// `sqlite3_prepare` + `sqlite3_reset`): statements recently compiled on the
/// VM, most recent first, with their programs.
///
/// The cache lives in the schema's memo table, so any schema change (a new
/// catalog read) drops every program, exactly like the schema-cookie check of
/// `OP_Transaction` forcing `sqlite3Reprepare`; a program that still meets a
/// stale cookie at run time reports "database schema has changed" before it
/// has touched anything, and the statement is then prepared again against
/// the reloaded schema and rerun (`sqlite3Reprepare`).
///
/// `SELECT` programs that ran are also indexed by their SQL text (with the
/// parse limits it was parsed under), so re-running the same text skips
/// parsing altogether ([`Connection::vm_open_fast`]).
#[derive(Default)]
pub(super) struct VmStmtCache {
    entries: core::cell::RefCell<Vec<StmtEntry>>,
    texts: TextList,
    /// Run-time allocations of finished executions (registers, cursors),
    /// reused by the next ones — `sqlite3_reset` keeping a statement's
    /// memory. Any program can take any entry.
    scratch: core::cell::RefCell<Vec<VdbeScratch>>,
    /// INSERT / UPDATE / DELETE programs that ran as top-level statements on
    /// `main`, by SQL text ([`Connection::vm_dml_fast`]).
    dml_texts: TextList,
    /// Bumped whenever `dml_texts` gains or replaces a program, so a
    /// [`DmlHint`] taken from it is known to still be what a lookup of its
    /// text would find.
    dml_gen: core::cell::Cell<u64>,
}

/// What, besides the catalog, the cached programs depend on (see
/// [`Connection::vm_stmt_cache`]): the header's schema cookie, `PRAGMA
/// ignore_check_constraints`, the `db->flags` the code generator reads,
/// shared-cache mode, whether a pre-update hook is installed, and the
/// other databases ([`AuxKey`]), and the `like` PRAGMA case_sensitive_like registered.
type CacheKey = (u32, bool, u32, bool, bool, AuxKey, Option<bool>);

/// The TEMP and attached databases a program was compiled against: the
/// attach generation (`Connection::vm_aux_gen`) and the schema cookie of
/// TEMP (`u32::MAX` while it does not exist) and of each attached database
/// (`OP_Transaction` checks the cookies of the databases it opens).
type AuxKey = (u64, Vec<u32>);

/// `a == b` for two [`CacheKey`]s, without a `memcmp` of the (usually
/// empty) cookie lists: comparing two empty `Vec`s calls `bcmp` on their
/// dangling pointers, whose masked vector load takes a slow microcode assist
/// on some CPUs — enough to show on every statement.
#[inline]
fn cache_key_eq(a: &CacheKey, b: &CacheKey) -> bool {
    let (x, y) = (&a.5.1, &b.5.1);
    a.0 == b.0
        && a.1 == b.1
        && a.2 == b.2
        && a.3 == b.3
        && a.4 == b.4
        && a.5.0 == b.5.0
        && a.6 == b.6
        && x.len() == y.len()
        && (x.is_empty() || x == y)
}

/// The program caches of one catalog, one per [`CacheKey`].
#[derive(Default)]
struct VmStmtCaches(core::cell::RefCell<Vec<(CacheKey, Rc<VmStmtCache>)>>);

impl VmStmtCaches {
    /// The cache for `key`, made on first use. The one found last is kept
    /// first: the connection's settings rarely change, so the lookup is
    /// usually one comparison.
    #[inline(always)]
    fn get(&self, key: CacheKey) -> Rc<VmStmtCache> {
        if let Some((k, c)) = self.0.borrow().first()
            && cache_key_eq(k, &key)
        {
            return Rc::clone(c);
        }
        self.get_slow(key)
    }

    #[inline(never)]
    fn get_slow(&self, key: CacheKey) -> Rc<VmStmtCache> {
        let mut v = self.0.borrow_mut();
        let i = match v.iter().position(|(k, _)| cache_key_eq(k, &key)) {
            Some(i) => i,
            None => {
                v.push((key, Rc::new(VmStmtCache::default())));
                v.len() - 1
            }
        };
        v[..=i].rotate_right(1);
        Rc::clone(&v[0].1)
    }
}

/// [`Connection::vm_text_key`].
type TextKey = (ParseLimits, i32);

impl VmStmtCache {
    /// Programs kept: a workload's hot statements.
    const CAPACITY: usize = 32;
    /// Longer texts are not indexed.
    const MAX_TEXT: usize = 4096;

    /// Scratch entries kept.
    const SCRATCH: usize = 4;

    /// A start state for running `prog`: the statement's own scratch
    /// (`own`, what its previous run left) when it has one, else one from
    /// the scratch pool.
    #[inline]
    fn exec<'v>(&self, prog: &'v Vdbe, own: Option<&mut Option<VdbeScratch>>) -> VdbeExec<'v> {
        let s = match own.and_then(Option::take) {
            Some(s) => s,
            None => self.scratch.borrow_mut().pop().unwrap_or_default(),
        };
        VdbeExec::with_scratch(prog, s)
    }

    /// Keep a finished execution's state for the statement's next run
    /// (`own`), or return it to the pool.
    #[inline]
    fn recycle(&self, exec: VdbeExec, own: Option<&mut Option<VdbeScratch>>) {
        if let Some(s) = exec.into_scratch() {
            match own {
                Some(o) => *o = Some(s),
                None => {
                    let mut pool = self.scratch.borrow_mut();
                    if pool.len() < Self::SCRATCH {
                        pool.push(s);
                    }
                }
            }
        }
    }

    fn lookup_text(&self, sql: &str, limits: TextKey) -> Option<Rc<Vdbe>> {
        Self::lookup_in(&self.texts, sql, limits)
    }

    fn insert_text(&self, sql: &str, limits: TextKey, prog: &Rc<Vdbe>) {
        Self::insert_in(&self.texts, sql, limits, prog);
    }

    fn lookup_dml_text(&self, sql: &str, limits: TextKey) -> Option<Rc<Vdbe>> {
        Self::lookup_in(&self.dml_texts, sql, limits)
    }

    fn insert_dml_text(&self, sql: &str, limits: TextKey, prog: &Rc<Vdbe>) {
        self.dml_gen.set(self.dml_gen.get() + 1);
        Self::insert_in(&self.dml_texts, sql, limits, prog);
    }

    /// A program by SQL text (most recently used first).
    fn lookup_in(list: &TextList, sql: &str, limits: TextKey) -> Option<Rc<Vdbe>> {
        let mut e = list.borrow_mut();
        let i = e
            .iter()
            .position(|(s, l, _)| s.len() == sql.len() && s == sql && *l == limits)?;
        if i != 0 {
            e[..=i].rotate_right(1);
        }
        Some(Rc::clone(&e[0].2))
    }

    fn insert_in(list: &TextList, sql: &str, limits: TextKey, prog: &Rc<Vdbe>) {
        let mut e = list.borrow_mut();
        if let Some(i) = e.iter().position(|(s, l, _)| s == sql && *l == limits) {
            e[i].2 = Rc::clone(prog);
            return;
        }
        e.truncate(Self::CAPACITY - 1);
        e.insert(0, (String::from(sql), limits, Rc::clone(prog)));
    }

    fn lookup(&self, matches: &impl Fn(&Statement) -> bool) -> Option<Rc<Vdbe>> {
        let mut e = self.entries.borrow_mut();
        let i = e.iter().position(|(s, _)| matches(s))?;
        if i != 0 {
            e[..=i].rotate_right(1);
        }
        Some(e[0].1.clone())
    }

    fn insert(&self, stmt: Statement, prog: Rc<Vdbe>) {
        let mut e = self.entries.borrow_mut();
        e.truncate(Self::CAPACITY - 1);
        e.insert(0, (Box::new(stmt), prog));
    }
}

/// The eight-column `EXPLAIN` listing of `prog` (`sqlite3VdbeList`).
pub(super) fn explain_listing(prog: &Vdbe) -> QueryResult {
    let rows = prog
        .list()
        .into_iter()
        .map(|r| {
            alloc::vec![
                Value::Integer(r.addr),
                Value::Text(r.opcode.into()),
                Value::Integer(r.p1),
                Value::Integer(r.p2),
                Value::Integer(r.p3),
                r.p4.map_or(Value::Null, |s| Value::Text(Text::from_bytes(s))),
                Value::Integer(r.p5),
                r.comment
                    .map_or(Value::Null, |s| Value::Text(Text::from_bytes(s))),
            ]
        })
        .collect();
    QueryResult {
        columns: ["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"]
            .iter()
            .map(|s| String::from(*s))
            .collect(),
        rows,
    }
}

/// Convert a result register to a [`Value`].
pub(crate) fn mem_to_value(m: &Mem) -> Value {
    let f = m.flags;
    if f & MEM_NULL != 0 {
        Value::Null
    } else if f & MEM_INT != 0 {
        Value::Integer(m.i)
    } else if f & MEM_INTREAL != 0 {
        // An integer held for a REAL column (`sqlite3_value_type`: FLOAT).
        Value::Real(m.i as f64)
    } else if f & MEM_REAL != 0 {
        Value::Real(m.r)
    } else if f & MEM_STR != 0 {
        Value::Text(Text::from_bytes(m.z.clone()))
    } else if f & MEM_BLOB != 0 {
        let mut z = m.z.clone();
        if f & crate::vm::vdbe::mem::MEM_ZERO != 0 {
            z.resize(z.len() + m.i.max(0) as usize, 0);
        }
        Value::Blob(z)
    } else {
        Value::Null
    }
}

/// `SQLITE_MAX_SCHEMA_RETRY`: how many times a statement that keeps meeting
/// a stale schema is prepared again before `SQLITE_SCHEMA` is reported.
const SQLITE_MAX_SCHEMA_RETRY: usize = 50;

/// The error of a statement that kept meeting a stale schema.
fn schema_changed() -> crate::Error {
    crate::Error::Error(String::from("database schema has changed"))
}

/// A write through a read-only connection.
fn readonly() -> crate::Error {
    crate::Error::Error(String::from("attempt to write a readonly database"))
}

/// `SQLITE_SCHEMA` from `OP_Transaction`'s cookie check: the program was
/// compiled against a stale schema and has done nothing yet.
fn is_schema_changed(e: &crate::Error) -> bool {
    matches!(e, crate::Error::Error(m) if m == "database schema has changed")
}

impl Connection {
    /// Formerly chose between the VM and the legacy executor. The VM is
    /// now the only engine, so this does nothing.
    #[deprecated(note = "the VM is the only engine; this is a no-op")]
    pub fn set_use_vm(&self, on: bool) {
        let _ = on;
    }

    /// Formerly whether statements were routed to the VM. The VM is now the
    /// only engine, so this is always `true`.
    #[deprecated(note = "the VM is the only engine; always true")]
    pub fn use_vm(&self) -> bool {
        true
    }

    /// `SQLITE_SCHEMA` of a program compiled against the stale main schema
    /// (`vm_stale_main`) that checks the main schema cookie: its
    /// `OP_Transaction` would fail, so `sqlite3ResetOneSchema` and the
    /// reload of `sqlite3Reprepare` happen now. Returns whether the program
    /// must be compiled again.
    pub(super) fn vm_stale_reset(&self, prog: &Vdbe) -> bool {
        if !self.vm_stale_main.get()
            || !prog
                .a_op
                .iter()
                .any(|op| op.opcode == vm::opcodes::OP_Transaction && op.p1 == 0 && op.p5 != 0)
        {
            return false;
        }
        self.vm_stale_main.set(false);
        self.vm_bump_generation("main", false);
        match crate::schema::Schema::read(self.backend.source()) {
            Ok(s) => self.schema.supersede(s),
            Err(_) => return false,
        }
        true
    }

    /// The connection's registered virtual-table modules, as the VM sees
    /// them (`db->aModule`).
    pub(super) fn vm_app_modules(&self) -> Option<Rc<crate::vtab::vm_app::AppModules>> {
        if self.vtab_registry.is_empty() {
            return None;
        }
        Some(Rc::new(self.vtab_registry.snapshot()))
    }

    /// Make the catalog current with the file before compiling (the schema
    /// reload of `sqlite3Reprepare` / `sqlite3Init` after another connection
    /// changed the schema).
    pub(super) fn vm_sync_schema(&self) -> Result<()> {
        if self.misc.prep_no_sync.get() {
            return Ok(());
        }
        if self.shared_cache.is_none() {
            // The page-1 schema-cookie check of `schema_reload` (also run at
            // every statement start); replacing the catalog drops its
            // program cache.
            return self.check_schema_cookie();
        }
        let source = self.backend.source();
        if !self.schema.is_current(source) {
            self.schema.supersede(crate::schema::Schema::read(source)?);
        }
        Ok(())
    }

    /// `sqlite3ReadSchema` at the prepare of `stmt`, for a schema whose
    /// text is corrupt ([`VmSchema::corrupt`](vm::schema::VmSchema)): the
    /// `malformed database schema (…)` error the statement fails with,
    /// unless `PRAGMA writable_schema` (`SQLITE_NoSchemaError`) loads the
    /// partial schema. Transaction control and the pragmas without
    /// `PragFlg_NeedSchema` read no schema; a `SELECT` reads it at its
    /// prepare only until a schema load fixed the encoding
    /// (`DBFLAG_EncodingFixed`), later as it locates a table.
    pub(super) fn vm_read_schema(
        &self,
        stmt: &Statement,
        main: &vm::schema::VmSchema,
        a_db: &[vm::codegen::VmDb],
    ) -> Result<()> {
        use vm::codegen::pragma::db_flags::SQLITE_NoSchemaError;
        if !super::lazy_open::reads_schema(stmt) {
            return Ok(());
        }
        let mut x = self.vm_pragma.borrow_mut();
        let no_schema_error = x.flags & SQLITE_NoSchemaError != 0;
        let fixed = core::mem::replace(&mut x.encoding_fixed, true);
        drop(x);
        let mut inner = stmt;
        while let Statement::Explain { stmt, .. } = inner {
            inner = stmt;
        }
        if fixed && !no_schema_error && matches!(inner, Statement::Select(_)) {
            return Ok(());
        }
        main.check_loaded(no_schema_error)?;
        for d in a_db {
            d.schema.check_loaded(no_schema_error)?;
        }
        Ok(())
    }

    /// Compile `stmt` with the VM code generator (`sqlite3_prepare`).
    pub(super) fn vm_compile(&self, stmt: &Statement) -> Result<Vdbe> {
        // `sqlite3ReadSchema`: a deferred open of `main` happens now.
        self.ensure_open()?;
        // The program's `OP_Transaction` cookie must be the cookie of the
        // catalog it is compiled from.
        self.vm_sync_schema()?;
        let cookie = self.backend.source().header().schema_cookie;
        let schema = vm::schema::VmSchema::of(&self.schema, cookie)?;
        let a_db = self.vm_a_db()?;
        self.vm_read_schema(stmt, &schema, &a_db)?;
        let schema = self.vm_with_stats(schema);
        let ctx = vm::codegen::PrepareCtx {
            ignore_checks: self.ignore_check_constraints,
            db_flags: self.vm_db_flags(),
            sharable: self.shared_cache.is_some(),
            pre_update_hook: self.session.borrow().is_some(),
            a_db,
            auth: self.vm_auth_replay(),
            connect_vtabs: self.vm_connect_vtabs(),
            app_funcs: self
                .functions
                .keys()
                .chain(self.conn_functions.keys())
                .cloned()
                .collect(),
            explain: self.misc.explain.get(),
            conn_ext: Some(Rc::clone(&self.misc.ext)),
            like_case: self.vm_like_case(),
            app_modules: self.vm_app_modules(),
            app_aggs: self.aggregates.keys().cloned().collect(),
            colls: Some(self.vm_collations()),
            ..Default::default()
        };
        let prog = vm::codegen::sqlite3_prepare_ctx(stmt, Rc::clone(&schema), ctx)?;
        if self.vm_stale_reset(&prog) {
            return self.vm_compile(stmt);
        }
        // `sqlite3CodeVerifySchema` of TEMP opens it at compile time
        // (`sqlite3OpenTempDatabase`, not under EXPLAIN): `PRAGMA
        // integrity_check` verifies every database.
        if self.misc.explain.get() == 0
            && !self.temp_open()
            && prog
                .a_op
                .iter()
                .any(|op| op.opcode == vm::opcodes::OP_Transaction && op.p1 == 1)
        {
            self.vm_note_temp_opened();
        }
        Ok(prog)
    }

    /// The prepared program of `stmt` (`sqlite3_prepare` once, then
    /// reused). A compile error is never cached: the next execution reports
    /// it again, like a failed `sqlite3_prepare`. `matches` tells whether a
    /// cached statement is `stmt`; `make` builds the owned statement on a
    /// miss. See [`VmStmtCache`].
    pub(super) fn vm_prepare_cached(
        &self,
        matches: impl Fn(&Statement) -> bool,
        make: impl FnOnce() -> Statement,
    ) -> Result<Rc<Vdbe>> {
        self.vm_sync_schema()?;
        // A program compiled with `SQLITE_IGNORE` answers replayed is
        // compiled afresh; so is one compiled against a stale schema.
        if self.auth_ignored.get() || self.vm_stale_main.get() {
            return self.vm_compile(&make()).map(Rc::new);
        }
        let cache = self.vm_stmt_cache();
        if let Some(hit) = cache.lookup(&matches) {
            return Ok(hit);
        }
        let stmt = make();
        let prog = Rc::new(self.vm_compile(&stmt)?);
        cache.insert(stmt, Rc::clone(&prog));
        Ok(prog)
    }

    /// The program cache of the current catalog. Keyed by the header's
    /// schema cookie too, which the cached programs' `OP_Transaction` checks:
    /// the pager's header can catch up with the file (at the next write lock)
    /// after the catalog was already reloaded from page 1, and programs
    /// compiled against the older header cookie must then be prepared again.
    pub(super) fn vm_stmt_cache(&self) -> Rc<VmStmtCache> {
        let (pragma, like_registered) = {
            let p = self.vm_pragma.borrow();
            (p.flags, p.like_registered)
        };
        let key: CacheKey = (
            self.backend.source().header().schema_cookie,
            // SQLITE_IgnoreChecks changes the programs (DML package 2).
            self.ignore_check_constraints,
            // Triggers/FK area: the db->flags the programs depend on.
            self.vm_db_flags_with(pragma),
            // Shared-cache programs carry OP_TableLock.
            self.shared_cache.is_some(),
            // DELETE skips the truncate optimization under a pre-update hook.
            self.session.borrow().is_some(),
            // TEMP and the attached databases (VM-cache).
            self.vm_aux_key(),
            // PRAGMA case_sensitive_like's `like` (sqlite3CreateFunc expires
            // the prepared statements).
            like_registered.then_some(self.case_sensitive_like),
        );
        self.schema.memo_slot_ref(VmStmtCaches::default).get(key)
    }

    /// [`AuxKey`] of the connection's TEMP and attached databases.
    fn vm_aux_key(&self) -> AuxKey {
        if !self.vm_has_aux_dbs() {
            return (self.vm_aux_gen.get(), Vec::new());
        }
        let cookie = |d: &super::AttachedDb| d.backend.source().header().schema_cookie;
        let cookies = core::iter::once(self.temp_db.as_ref().map_or(u32::MAX, cookie))
            .chain(self.attached.iter().map(cookie))
            .collect();
        (self.vm_aux_gen.get(), cookies)
    }

    /// planner package: ANALYZE ran, so reload the statistics and drop the VM
    /// programs planned with the old ones (`OP_LoadAnalysis` and the
    /// statement expiry that follows it). Like SQLite, a direct write to
    /// `sqlite_stat1` is not seen until then (or the next schema load).
    ///
    /// `before` is [`vm_stat1_loaded`](Self::vm_stat1_loaded) from before
    /// ANALYZE ran: each load starts from the in-memory estimates the previous
    /// one left (`sqlite3AnalysisLoad` does not reset `nRowLogEst`).
    pub(super) fn vm_stats_changed(&self, before: &[Vec<vm::schema::Stat1Row>]) {
        let mut loads = before.to_vec();
        loads.push(self.vm_stat1_rows());
        let cookie = self.backend.source().header().schema_cookie;
        *self.vm_stat_loads.borrow_mut() = Some((cookie, Rc::new(loads)));
        self.schema.clear_memo();
    }

    /// planner package: the `sqlite_stat1` loads (`sqlite3AnalysisLoad`, at
    /// schema load and on every ANALYZE) oldest first. A schema change made
    /// elsewhere (a new cookie) reloads the schema, and with it the
    /// statistics, from scratch.
    pub(super) fn vm_stat1_loaded(&self) -> Rc<Vec<Vec<vm::schema::Stat1Row>>> {
        let cookie = self.backend.source().header().schema_cookie;
        if let Some((c, loads)) = &*self.vm_stat_loads.borrow()
            && *c == cookie
        {
            return Rc::clone(loads);
        }
        let loads = Rc::new(alloc::vec![self.vm_stat1_rows()]);
        *self.vm_stat_loads.borrow_mut() = Some((cookie, Rc::clone(&loads)));
        loads
    }

    /// planner package: `schema` with the statistics loaded into it.
    fn vm_with_stats(&self, schema: Rc<vm::schema::VmSchema>) -> Rc<vm::schema::VmSchema> {
        // ... at the main schema's generation (`iGeneration`).
        let schema = self.vm_stamp_generation(schema, "main");
        if !schema.has_stat {
            return schema;
        }
        let loads = self.vm_stat1_loaded();
        let mut loads = loads.iter();
        let Some(first) = loads.next() else {
            return schema;
        };
        let mut s = schema.with_stat1(first);
        for rows in loads {
            s = s.with_stat1(rows);
        }
        Rc::new(s)
    }

    /// planner package: the `(tbl, idx, stat)` rows of `sqlite_stat1`
    /// (`sqlite3AnalysisLoad` reads them on every schema load).
    fn vm_stat1_rows(&self) -> Vec<vm::schema::Stat1Row> {
        let text = |v: Option<&Value>| match v {
            Some(Value::Text(t)) => Some(String::from_utf8_lossy(t.as_bytes()).into_owned()),
            Some(Value::Integer(i)) => Some(alloc::format!("{i}")),
            _ => None,
        };
        if self.schema.table("sqlite_stat1").is_none() {
            return Vec::new();
        }
        let Ok(meta) = self.table_meta("sqlite_stat1") else {
            return Vec::new();
        };
        let Ok(rows) = self.scan_table(&meta) else {
            return Vec::new();
        };
        rows.iter()
            .map(|(_, v)| (text(v.first()), text(v.get(1)), text(v.get(2))))
            .collect()
    }

    /// Triggers/FK area: the `db->flags` bits the code generator reads.
    /// `Some(case_sensitive)` once PRAGMA case_sensitive_like re-registered
    /// `like` on the connection ([`PrepareCtx::like_case`](vm::codegen::PrepareCtx)).
    pub(super) fn vm_like_case(&self) -> Option<bool> {
        self.vm_pragma
            .borrow()
            .like_registered
            .then_some(self.case_sensitive_like)
    }

    pub(super) fn vm_db_flags(&self) -> u32 {
        self.vm_db_flags_with(self.vm_pragma.borrow().flags)
    }

    /// [`vm_db_flags`](Self::vm_db_flags) given the pragma flags.
    fn vm_db_flags_with(&self, pragma: u64) -> u32 {
        use vm::codegen::pragma::db_flags::{
            SQLITE_CountRows, SQLITE_ReverseOrder, SQLITE_TrustedSchema,
        };
        use vm::codegen::trigger::{SQLITE_DeferFKs, SQLITE_ForeignKeys, SQLITE_RecTriggers};
        let mut f = 0;
        if self.recursive_triggers {
            f |= SQLITE_RecTriggers;
        }
        if self.foreign_keys {
            f |= SQLITE_ForeignKeys;
        }
        if self.fk_no_action.get() {
            f |= vm::codegen::trigger::SQLITE_FkNoAction;
        }
        // SQLite clears SQLITE_DeferFKs at every commit: it only acts inside
        // a transaction.
        if self.defer_foreign_keys.get() && (self.in_tx || self.open_savepoints > 0) {
            f |= SQLITE_DeferFKs;
        }
        if self.dqs_dml() {
            f |= vm::codegen::resolve::SQLITE_DqsDML;
        }
        if self.dqs_ddl() {
            f |= vm::codegen::resolve::SQLITE_DqsDDL;
        }
        // `PRAGMA count_changes` (`SQLITE_CountRows`, kept in the pragma
        // flags).
        if pragma & SQLITE_CountRows != 0 {
            f |= vm::codegen::trigger::SQLITE_CountRows;
        }
        // `PRAGMA reverse_unordered_selects` (whereReverseScanOrder).
        if pragma & SQLITE_ReverseOrder != 0 {
            f |= vm::codegen::trigger::SQLITE_ReverseOrder;
        }
        // `PRAGMA trusted_schema` (the risky virtual tables and functions a
        // view or trigger may use).
        if pragma & SQLITE_TrustedSchema != 0 {
            f |= vm::codegen::vtab::SQLITE_TRUSTED_SCHEMA;
        }
        // Virtual-table area: `sqlite_dbpage` is read-only in defensive mode.
        if self.defensive.get() {
            f |= vm::codegen::vtab::SQLITE_DEFENSIVE;
        } else if pragma & vm::codegen::pragma::db_flags::SQLITE_WriteSchema != 0 {
            // `sqlite3WritableSchema`: the schema table may be written.
            f |= vm::codegen::build::SQLITE_WriteSchema;
        }
        if self.misc.scan_status.get() {
            f |= vm::planner::where_::SQLITE_StmtScanStatus;
        }
        // `PRAGMA full_column_names` / `short_column_names` (result-column
        // naming, `sqlite3GenerateColumnNames`).
        {
            use vm::codegen::select::{SQLITE_FullColNames, SQLITE_ShortColNames};
            let names = u64::from(SQLITE_FullColNames | SQLITE_ShortColNames);
            f |= (pragma & names) as u32;
        }
        f
    }

    /// Whether `sql` compiles on the VM. Testing aid for the parity suites.
    #[doc(hidden)]
    pub fn vm_compiles(&self, sql: &str) -> bool {
        self.vm_compile_error(sql).is_ok()
    }

    /// What the VM code generator says about `sql`: `Ok(())` when it
    /// compiles, else its error (`Unsupported(<reason>)` for an unported
    /// branch). Testing / debugging aid.
    #[doc(hidden)]
    pub fn vm_compile_error(&self, sql: &str) -> Result<()> {
        self.ensure_open()?;
        let stmt = crate::sql::parse_one(sql)?;
        if super::vm_route_ddl::is_ddl_kind(&stmt) {
            // (A probe: the TEMP database a compile of it opens stays
            // closed.)
            let pending = self.temp_pending.get();
            let r = self.vm_compile_ddl(&stmt, sql, false).map(|_| ());
            self.temp_pending.set(pending);
            return r;
        }
        let cookie = self.backend.source().header().schema_cookie;
        let schema = vm::schema::VmSchema::of(&self.schema, cookie)?;
        self.vm_read_schema(&stmt, &schema, &self.vm_a_db().unwrap_or_default())?;
        let schema = self.vm_with_stats(schema);
        let ctx = vm::codegen::PrepareCtx {
            ignore_checks: self.ignore_check_constraints,
            db_flags: self.vm_db_flags(),
            sharable: self.shared_cache.is_some(),
            pre_update_hook: self.session.borrow().is_some(),
            like_case: self.vm_like_case(),
            app_modules: self.vm_app_modules(),
            app_funcs: self
                .functions
                .keys()
                .chain(self.conn_functions.keys())
                .cloned()
                .collect(),
            app_aggs: self.aggregates.keys().cloned().collect(),
            a_db: self.vm_a_db().unwrap_or_default(),
            colls: Some(self.vm_collations()),
            ..Default::default()
        };
        vm::codegen::sqlite3_prepare_ctx(&stmt, schema, ctx).map(|_| ())
    }

    /// planner package: whether `EXPLAIN QUERY PLAN sql` compiles on the VM.
    /// Testing aid for the parity suites.
    #[doc(hidden)]
    pub fn vm_eqp_compiles(&self, sql: &str) -> bool {
        crate::sql::parse_one(sql).is_ok_and(|s| self.vm_explain_query_plan(&s, sql).is_ok())
    }

    /// planner package: the VM's `EXPLAIN QUERY PLAN` of `stmt`. An error
    /// is the statement's compile error (SQLite's `EXPLAIN` of it fails with
    /// it).
    pub(super) fn vm_explain_query_plan(&self, stmt: &Statement, sql: &str) -> Result<QueryResult> {
        // DDL (compiled with its context): the plan lines are the
        // OP_Explain of its program (CREATE TABLE … AS SELECT plans its
        // SELECT; most DDL has none).
        if super::vm_route_ddl::is_ddl_kind(stmt) {
            return self.vm_eqp_ddl(stmt, sql);
        }
        self.vm_explain_compile(stmt)?;
        let cookie = self.backend.source().header().schema_cookie;
        let mut schema = self.vm_with_stats(vm::schema::VmSchema::of(&self.schema, cookie)?);
        let mut a_db = self.vm_a_db()?;
        // The virtual tables of the connection's registered modules.
        if let Some(mods) = self.vm_app_modules() {
            schema = schema.with_app_vtabs(&mods);
            for d in &mut a_db {
                d.schema = d.schema.with_app_vtabs(&mods);
            }
        }
        // Compiled like the statement itself (the `db->flags` decide, e.g.,
        // whether the foreign-key child scans are coded), with explain = 2.
        let ctx = vm::codegen::PrepareCtx {
            ignore_checks: self.ignore_check_constraints,
            db_flags: self.vm_db_flags(),
            sharable: self.shared_cache.is_some(),
            pre_update_hook: self.session.borrow().is_some(),
            a_db,
            app_funcs: self
                .functions
                .keys()
                .chain(self.conn_functions.keys())
                .cloned()
                .collect(),
            explain: 2,
            conn_ext: Some(Rc::clone(&self.misc.ext)),
            like_case: self.vm_like_case(),
            app_aggs: self.aggregates.keys().cloned().collect(),
            colls: Some(self.vm_collations()),
            ..Default::default()
        };
        let prog = vm::codegen::sqlite3_prepare_ctx(stmt, schema, ctx)?;
        Ok(self.eqp_listing(&prog))
    }

    /// The `EXPLAIN QUERY PLAN` rows of `prog` (compiled with
    /// `explain == 2`), as `sqlite3VdbeList` lists them: its `OP_Explain`s,
    /// and with `SQLITE_DBCONFIG_TRIGGER_EQP` those of its trigger programs,
    /// each introduced by its `OP_Init`.
    pub(super) fn eqp_listing(&self, prog: &Vdbe) -> QueryResult {
        // (Its scan status, never run, is what `.scanstats` shows.)
        self.vm_note_scan(prog);
        let triggers = self.misc.trigger_eqp.get();
        let rows = if triggers {
            prog.list()
                .into_iter()
                .enumerate()
                .filter(|(i, r)| r.opcode == "Explain" || (r.opcode == "Init" && *i > 0))
                .map(|(_, r)| {
                    let z = r.p4.unwrap_or_default();
                    alloc::vec![
                        Value::Integer(r.p1),
                        Value::Integer(r.p2),
                        Value::Integer(r.p3),
                        Value::Text(Text::from_bytes(z)),
                    ]
                })
                .collect()
        } else {
            vm::planner::explain::eqp_rows(prog)
                .into_iter()
                .map(|(id, parent, notused, detail)| {
                    alloc::vec![
                        Value::Integer(id.into()),
                        Value::Integer(parent.into()),
                        Value::Integer(notused.into()),
                        Value::Text(detail.as_str().into()),
                    ]
                })
                .collect()
        };
        QueryResult {
            columns: ["id", "parent", "notused", "detail"]
                .iter()
                .map(|s| String::from(*s))
                .collect(),
            rows,
        }
    }

    /// Install `hook`, called each time a statement run on the write path
    /// (a `SELECT` whose virtual table writes, such as FTS3's
    /// `optimize()`, or a `RETURNING`) yields a result row — before the next
    /// step, so the callbacks of that step (the authorizer's, say) come
    /// after it, as with `sqlite3_step`. The rows themselves are returned
    /// when the statement is done. `None` removes it.
    #[doc(hidden)]
    pub fn set_row_hook(&self, hook: Option<alloc::boxed::Box<dyn FnMut()>>) {
        *self.misc.row_hook.0.borrow_mut() = hook;
    }

    /// `sqlite3_db_config(SQLITE_DBCONFIG_TRIGGER_EQP)`: whether `EXPLAIN
    /// QUERY PLAN` also lists the plans of the trigger programs.
    #[doc(hidden)]
    pub fn set_trigger_eqp(&self, on: bool) {
        self.misc.trigger_eqp.set(on);
    }

    /// The `SQLITE_DBCONFIG_TRIGGER_EQP` setting.
    #[doc(hidden)]
    pub fn trigger_eqp(&self) -> bool {
        self.misc.trigger_eqp.get()
    }

    /// `sqlite3_db_config(SQLITE_DBCONFIG_STMT_SCANSTATUS)`: the statements
    /// prepared from now on keep `sqlite3_stmt_scanstatus_v2()` counters
    /// (see [`Statement::scan_status`](super::stmt::Statement::scan_status)
    /// and [`last_scan_status`](Self::last_scan_status)).
    pub fn set_stmt_scanstatus(&self, on: bool) {
        self.misc.scan_status.set(on);
    }

    /// The `SQLITE_DBCONFIG_STMT_SCANSTATUS` setting.
    pub fn stmt_scanstatus(&self) -> bool {
        self.misc.scan_status.get()
    }

    /// The scan status of the last statement compiled with
    /// [`set_stmt_scanstatus`](Self::set_stmt_scanstatus) on that ran
    /// (whichever way it was run), as `sqlite3_stmt_scanstatus_v2` would
    /// report it for that statement: every entry (`SQLITE_SCANSTAT_COMPLEX`)
    /// and the statement's total cycles. `None` if there is none.
    pub fn last_scan_status(&self) -> Option<crate::ScanStatusReport> {
        self.misc
            .last_scan
            .borrow()
            .as_deref()
            .map(crate::ScanStatusReport::of)
    }

    /// Forget the [`last_scan_status`](Self::last_scan_status).
    pub fn clear_last_scan_status(&self) {
        self.misc.last_scan.borrow_mut().take();
    }

    /// Note that `prog` runs (its scan status becomes the last one).
    pub(super) fn vm_note_scan(&self, prog: &Vdbe) {
        if let Some(s) = &prog.scan {
            *self.misc.last_scan.borrow_mut() = Some(Rc::clone(s));
        }
    }

    /// [`vm_compile`](Self::vm_compile) for an `EXPLAIN` (`pParse->explain`).
    pub(super) fn vm_explain_compile(&self, stmt: &Statement) -> Result<Vdbe> {
        let saved = self.misc.explain.replace(1);
        let r = self.vm_compile(stmt);
        self.misc.explain.set(saved);
        r
    }

    /// The `EXPLAIN` listing of `sql` compiled for `EXPLAIN QUERY PLAN`
    /// (`pParse->explain == 2`, so with its `OP_Explain` opcodes): what the
    /// shell's `.eqp full` shows, as `sqlite3_stmt_explain(pStmt, 2)` then
    /// `sqlite3_stmt_explain(pStmt, 1)` lists the EQP program without
    /// preparing it again.
    #[doc(hidden)]
    pub fn explain_eqp_program(&self, sql: &str) -> Result<QueryResult> {
        let stmt = crate::sql::parse_one(sql)?;
        let prog = if super::vm_route_ddl::is_ddl_kind(&stmt) {
            self.ensure_open()?;
            self.vm_compile_ddl_eqp(&stmt, sql)?
        } else {
            let saved = self.misc.explain.replace(2);
            let r = self.vm_compile(&stmt);
            self.misc.explain.set(saved);
            r?
        };
        Ok(explain_listing(&prog))
    }

    /// The VM's `EXPLAIN` listing of `stmt` (not DDL: see `vm_explain_ddl`);
    /// an error is the statement's compile error (SQLite's `EXPLAIN` then
    /// fails with it).
    pub(super) fn vm_explain(&self, stmt: &Statement) -> Result<QueryResult> {
        let prog = self.vm_explain_compile(stmt)?;
        Ok(explain_listing(&prog))
    }

    /// [`vm_bind`](Self::vm_bind) without copying when no name lookup is
    /// needed: the positional values are the variables then (`OP_Variable`
    /// reads a missing one as NULL).
    fn vm_bind_ref<'p>(prog: &Vdbe, params: &'p Params, buf: &'p mut Vec<Value>) -> &'p [Value] {
        if params.named.is_empty() || prog.az_var.iter().all(Option::is_none) {
            return &params.positional;
        }
        *buf = Self::vm_bind(prog, params);
        buf
    }

    /// Bind `params` to the program's variables (`sqlite3_bind_*` by number;
    /// a named variable takes its named value, else the positional one).
    fn vm_bind(prog: &Vdbe, params: &Params) -> Vec<Value> {
        (0..prog.n_var as usize)
            .map(|i| {
                let named = prog.az_var.get(i).and_then(|n| n.as_deref()).and_then(|n| {
                    params
                        .named
                        .iter()
                        .find(|(k, _)| k == n)
                        .map(|(_, v)| v.clone())
                });
                named
                    .or_else(|| params.positional.get(i).cloned())
                    .unwrap_or(Value::Null)
            })
            .collect()
    }

    /// What, besides the text, decides whether a statement parses and passes
    /// its pre-execution checks: the parse limits and the CTE limit.
    fn vm_text_key(&self) -> TextKey {
        (self.parse_limits(), self.limit_value(crate::limits::CTES))
    }

    /// The value of `expr` (a column DEFAULT or a generated column's
    /// expression) over the row whose columns `names` hold `values`,
    /// computed by the VM: `SELECT expr FROM (SELECT ?1 AS name1, …)`.
    pub(super) fn vm_eval_row_expr(
        &self,
        expr: &crate::sql::ast::Expr,
        names: &[&str],
        values: &[Value],
    ) -> Result<Value> {
        let mut sql = alloc::format!("SELECT {}", crate::sql::print::expr(expr));
        if !names.is_empty() {
            let cols: Vec<String> = names
                .iter()
                .enumerate()
                .map(|(i, n)| alloc::format!("?{} AS {}", i + 1, crate::sql::print::ident(n)))
                .collect();
            sql.push_str(&alloc::format!(" FROM (SELECT {})", cols.join(", ")));
        }
        let Statement::Select(sel) = crate::sql::parse_one(&sql)? else {
            return Err(crate::error::Error::Error(String::from("not a query")));
        };
        let prog = self.vm_compile(&Statement::Select(sel))?;
        let params = Params {
            positional: values.to_vec(),
            named: Vec::new(),
        };
        let r = self
            .vm_run_select(&prog, &params, None)
            .unwrap_or_else(|| {
                Err(crate::error::Error::Error(String::from(
                    "database schema has changed",
                )))
            })?;
        Ok(r.rows
            .into_iter()
            .next()
            .and_then(|r| r.into_iter().next())
            .unwrap_or(Value::Null))
    }

    /// Run a prepared `SELECT` program to completion. `None` on
    /// `SQLITE_SCHEMA` (nothing ran; the catalog has been reloaded).
    fn vm_run_select(
        &self,
        prog: &Vdbe,
        params: &Params,
        cache: Option<&VmStmtCache>,
    ) -> Option<Result<QueryResult>> {
        let mut bound = Vec::new();
        let vars = Self::vm_bind_ref(prog, params, &mut bound);
        let pager = match &*self.backend {
            Backend::Write(w) => PagerRef::Read(w.as_ref()),
            Backend::Read(r) => PagerRef::Read(r.as_ref()),
        };
        let mut env = VdbeEnv {
            main: pager,
            vars,
            last_insert_rowid: &self.last_insert_rowid,
            func_host: Some(self),
            row_changes: None,
            aux: self.vm_aux_read(),
        };
        self.vm_note_scan(prog);
        let mut exec = match cache {
            Some(c) => c.exec(prog, None),
            None => VdbeExec::new(prog),
        };
        let mut rows = Vec::new();
        let r = loop {
            match exec.step(&mut env) {
                Ok(StepResult::Row) => {
                    rows.push(exec.result_row().iter().map(mem_to_value).collect());
                }
                Ok(StepResult::Done) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        if let Some(c) = cache {
            c.recycle(exec, None);
        }
        if let Err(e) = &r
            && is_schema_changed(e)
        {
            // `SQLITE_SCHEMA` before the program did anything: reload the
            // catalog; the caller prepares the statement again.
            let _ = self.vm_sync_schema();
            return None;
        }
        Some(r.map(|()| QueryResult {
            columns: prog.a_col_name.clone(),
            rows,
        }))
    }

    /// Run an INSERT / UPDATE / DELETE on the VM. Returns the number of
    /// changed rows. A program that meets a stale schema cookie before doing
    /// anything (`SQLITE_SCHEMA`) is prepared again and rerun
    /// (`sqlite3Reprepare`).
    pub(super) fn vm_dml(
        &mut self,
        stmt: &Statement,
        sql: Option<&str>,
        params: &Params,
    ) -> Result<usize> {
        // UPDATE OR <conflict>: OR FAIL / OR ROLLBACK are honoured through
        // the halting OP_Halt's P2 below (update/delete package); RETURNING
        // rows are collected from the program's OP_ResultRow below.
        if !matches!(
            stmt,
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
        ) && !(matches!(stmt, Statement::Select(_)) && self.misc.select_writes.get())
        {
            return Err(crate::error::Error::Unsupported("vm: not a DML statement"));
        }
        if !matches!(*self.backend, Backend::Write(_)) {
            return Err(readonly());
        }
        for _ in 0..=SQLITE_MAX_SCHEMA_RETRY {
            let prog = self.vm_prepare_cached(|s| s == stmt, || stmt.clone())?;
            let cache = self.vm_stmt_cache();
            let Some(r) = self.vm_dml_run(&prog, params, Some(cache), None) else {
                self.reopen_stmt_savepoint()?;
                continue;
            };
            // A top-level DML statement on `main`: let the next execution of
            // the same text skip parsing (`vm_dml_fast`).
            if r.is_ok()
                && let Some(sql) = sql
                && sql.len() <= VmStmtCache::MAX_TEXT
                && self.exec_depth.get() == 1
                && self.swap_active.get().is_none()
                && self.write_target.get() == super::DbRef::Main
                && !self.auth_ignored.get()
                && !self.has_authorizer()
                && match stmt {
                    Statement::Insert(s) => s.returning.is_empty(),
                    Statement::Update(s) => s.returning.is_empty(),
                    Statement::Delete(s) => s.returning.is_empty(),
                    _ => false,
                }
            {
                self.vm_stmt_cache()
                    .insert_dml_text(sql, self.vm_text_key(), &prog);
            }
            return r;
        }
        Err(schema_changed())
    }

    /// The fast path of [`execute_params`](Self::execute_params) for an
    /// INSERT / UPDATE / DELETE text whose VM program is already prepared (an
    /// `sqlite3_stmt` re-run after `sqlite3_reset`): no parse, no statement
    /// lookup. Only taken when every per-statement check the general path
    /// makes on the parsed statement is a no-op (no authorizer, defensive
    /// mode, `query_only`, session, shared cache; a `main` target recorded
    /// when the text last ran); it then makes the same calls in the same
    /// order (schema-cookie checks, write lock, statement savepoint, commit).
    /// `None` means "use the general path" (nothing has run).
    ///
    /// `live` is the statement's `sqlite_stmt` registration: `None` until
    /// it is registered ([`ConnMisc::stmt_begin`](crate::vtab::vm_stmt::ConnMisc::stmt_begin)),
    /// which a run of a program that cannot see the connection's running
    /// statements (see [`prog_quiet`]) skips.
    pub(super) fn vm_dml_fast(
        &mut self,
        sql: &str,
        params: &Params,
        hint: Option<&mut Option<DmlHint>>,
        live: &mut Option<Option<u64>>,
    ) -> Option<Result<usize>> {
        if self.exec_depth.get() != 1
            || self.open_pending()
            || self.shared_cache.is_some()
            || self.has_authorizer()
            || self.auth_prepared.borrow().is_some()
            || self.defensive.get()
            || self.query_only
            || self.session.borrow().is_some()
            || !matches!(*self.backend, Backend::Write(_))
        {
            return None;
        }
        let cache = self.vm_stmt_cache();
        let key = self.vm_text_key();
        // The statement's own execution state (`sqlite3_reset` keeps it),
        // when it runs through a `Statement`.
        let current = matches!(&hint, Some(Some(h))
            if h.hit.key == key
                && h.generation == cache.dml_gen.get()
                && Rc::ptr_eq(&h.hit.cache, &cache));
        let (prog, scratch, quiet) = match hint {
            Some(Some(h)) if current => (Rc::clone(&h.hit.prog), Some(&mut h.scratch), h.hit.quiet),
            Some(h) => {
                let prog = cache.lookup_dml_text(sql, key)?;
                let kept = h.take().and_then(|h| h.scratch);
                let hit = TextHit::new(Rc::clone(&prog), Rc::clone(&cache), key);
                let quiet = hit.quiet;
                let h = h.insert(DmlHint {
                    hit,
                    generation: cache.dml_gen.get(),
                    scratch: kept,
                });
                (prog, Some(&mut h.scratch), quiet)
            }
            None => (cache.lookup_dml_text(sql, key)?, None, false),
        };
        if !quiet && live.is_none() {
            *live = Some(self.misc.stmt_begin(sql));
        }
        // `run_authorizer` without an authorizer.
        self.auth_noop.set(false);
        self.auth_ignored.set(false);
        // The catalog (and with it the program cache) is replaced only when
        // the schema cookie moves: the program found is current as long as
        // the cookies are those it was found under.
        let sig = |c: &Self| (c.backend.source().header().schema_cookie, c.schema.cookie());
        let sig0 = sig(self);
        // `execute_parsed_stmt`: the statement-boundary checks.
        self.revalidate_read_caches();
        if let Err(e) = self.check_schema_cookie_mut() {
            return Some(Err(e));
        }
        let prev_write = self.write_target.replace(super::DbRef::Main);
        // `exec_parsed`: the write lock, then the cookie check again (unless
        // the lock was held through the check above already: nothing could
        // change since).
        let r = (|| {
            let w = self.backend.writer()?;
            if w.holds_write_lock() {
                return Ok(());
            }
            w.begin_write()?;
            self.check_schema_cookie_mut()
        })();
        if let Err(e) = r {
            self.write_target.set(prev_write);
            return Some(Err(e));
        }
        if sig(self) != sig0 {
            self.write_target.set(prev_write);
            return None;
        }
        self.stmt_keep_partial.set(false);
        self.stmt_rollback_tx.set(false);
        let r = self.run_dml_atomic_with(prog.uses_stmt_journal, |c| {
            match c.vm_dml_run(&prog, params, Some(cache), scratch) {
                Some(r) => r,
                // `SQLITE_SCHEMA` before the program did anything: prepare the
                // statement again, as on the general path.
                None => {
                    if live.is_none() {
                        *live = Some(c.misc.stmt_begin(sql));
                    }
                    c.reopen_stmt_savepoint()?;
                    let stmt = c.parse_cached(sql)?;
                    c.vm_dml(&stmt, Some(sql), params)
                }
            }
        });
        self.write_target.set(prev_write);
        Some(r)
    }

    /// Run a prepared INSERT / UPDATE / DELETE program (the part of
    /// [`vm_dml`](Self::vm_dml) after the program is known). `None` on
    /// `SQLITE_SCHEMA` (nothing ran; the catalog has been reloaded).
    fn vm_dml_run(
        &mut self,
        prog: &Rc<Vdbe>,
        params: &Params,
        cache: Option<Rc<VmStmtCache>>,
        scratch: Option<&mut Option<VdbeScratch>>,
    ) -> Option<Result<usize>> {
        // A RETURNING statement stepped by `Rows` / `sqlite3_step`: its rows
        // are handed out before its halt commits (see `WriteStmts`).
        let defer = self.write_stmts.defer.replace(false);
        let r = self.vm_dml_run_inner(prog, params, cache, scratch, defer);
        match &r {
            // (Prepared again and rerun: the rerun defers.)
            None => self.write_stmts.defer.set(defer),
            Some(_) if defer => self.write_stmts.deferred.set(true),
            Some(_) => {}
        }
        r
    }

    /// [`vm_dml_run`](Self::vm_dml_run), `defer` taken.
    fn vm_dml_run_inner(
        &mut self,
        prog: &Rc<Vdbe>,
        params: &Params,
        cache: Option<Rc<VmStmtCache>>,
        mut scratch: Option<&mut Option<VdbeScratch>>,
        defer: bool,
    ) -> Option<Result<usize>> {
        let prog = Rc::clone(prog);
        self.stmt_keep_partial.set(false);
        self.stmt_rollback_tx.set(false);
        if !prog.uses_stmt_journal {
            self.skip_stmt_savepoint();
        }
        let stmt_journal = prog.uses_stmt_journal;
        if matches!(*self.backend, Backend::Write(_))
            && let Err(e) = self.vm_vtab_stmt_begin(stmt_journal, Some(super::STMT_SP))
        {
            return Some(Err(e));
        }
        let mut bound = Vec::new();
        let vars = Self::vm_bind_ref(&prog, params, &mut bound);
        // Row changes are recorded for the update hook and open blob handles
        // and reported once the program stops (the hook cannot reach the
        // connection while the program holds it).
        let mut changes = Vec::new();
        let record = self.update_hook.borrow().is_some() || self.blobs_open();
        let last = &self.last_insert_rowid;
        // The pager is borrowed mutably: SQL functions get the connection
        // services through a field-wise view of the connection instead.
        let udfs = ConnUdfCalls {
            functions: &self.conn_functions,
            call: core::cell::RefCell::new(None),
            result: core::cell::RefCell::new(None),
        };
        let host = DmlFuncHost {
            last_insert_rowid: last,
            changes: &self.changes,
            total_changes: &self.total_changes,
            rng_state: &self.rng_state,
            case_sensitive_like: self.case_sensitive_like,
            functions: &self.functions,
            shared_cache: self.shared_cache.as_ref(),
            read_uncommitted: self.read_uncommitted.get(),
            // (Whether the halt commits: not while another statement that
            // writes is running, nor when the halt is deferred.)
            autocommit: self.autocommit_due() && !defer,
            savepoint_depth: self.open_savepoints as i32,
            conn_udfs: Some(&udfs),
            misc: Some(&self.misc),
            ddl_calls: None,
            aggregates: Some(&self.aggregates),
            data_version: None,
            authorizer: Some(&self.authorizer),
        };
        if !matches!(*self.backend, Backend::Write(_)) {
            return Some(Err(readonly()));
        }
        self.vm_note_scan(&prog);
        let mut exec = match &cache {
            Some(c) => c.exec(&prog, scratch.as_deref_mut()),
            None => VdbeExec::new(&prog),
        };
        // Triggers/FK area: deferred keys are checked at the end of an
        // autocommit statement (COMMIT re-checks them otherwise).
        // (A deferred halt checks them: `write_stmt_halt`.)
        exec.s.prog.autocommit = !self.in_tx && self.open_savepoints == 0 && !defer;
        exec.s.prog.defer_fks = self.defer_foreign_keys.get() && !exec.s.prog.autocommit;
        (exec.s.prog.n_deferred_cons, exec.s.prog.n_deferred_imm_cons) =
            self.fk_counters_for_statement();
        if self.session.borrow().is_some() {
            exec.s.hook.pre_update = Some(Vec::new());
        }
        let mut ret_rows: Vec<Vec<Value>> = Vec::new();
        let r = loop {
            let step = {
                let Backend::Write(w) = &mut *self.backend else {
                    unreachable!("write backend")
                };
                let mut env = VdbeEnv {
                    main: PagerRef::Write(w.as_mut()),
                    vars,
                    last_insert_rowid: last,
                    func_host: Some(&host),
                    row_changes: record.then_some(&mut changes),
                    aux: if self.temp_db.is_none() && self.attached.is_empty() {
                        Vec::new()
                    } else {
                        super::vm_route_ddl::vm_aux_write(&mut self.temp_db, &mut self.attached)
                    },
                };
                exec.step(&mut env)
            };
            // A function registered with a connection argument: the
            // program is suspended on its OP_Function; call it with the
            // connection, then resume.
            if let Err(crate::error::Error::Unsupported(m)) = &step
                && *m == vm::vdbe::exec::UDF_SUSPEND
                && let Some((name, args)) = udfs.call.borrow_mut().take()
            {
                let r = match self.conn_functions.get(&name) {
                    Some(f) => f(self, &args),
                    None => Err(crate::error::Error::Error(alloc::format!(
                        "no such function: {name}"
                    ))),
                };
                *udfs.result.borrow_mut() = Some(r);
                continue;
            }
            match step {
                // RETURNING rows (insert package).
                Ok(StepResult::Row) => {
                    ret_rows.push(exec.result_row().iter().map(mem_to_value).collect());
                    self.misc.row_hook_fire();
                }
                Ok(StepResult::Done) => break Ok(exec.n_change as usize),
                Err(mut e) => {
                    // sqlite3VdbeHalt: an OR FAIL error still checks the
                    // immediate foreign keys (sqlite3VdbeCheckFk(p, 0)); a
                    // violation replaces it and aborts the statement.
                    // (In autocommit the deferred ones too: `sqlite3VdbeCheckFk(p, 1)`
                    // before the commit.)
                    if exec.error_action == vm::schema::OE_FAIL
                        && (exec.n_fk_constraint > 0
                            || (exec.s.prog.autocommit
                                && exec.s.prog.n_deferred_cons + exec.s.prog.n_deferred_imm_cons
                                    > 0))
                    {
                        e = crate::error::Error::ConstraintCode(
                            "FOREIGN KEY constraint failed".into(),
                            19 | (3 << 8),
                        );
                        exec.error_action = vm::schema::OE_ABORT;
                    }
                    // OP_Halt's P2 (`OE_*`) picks the statement-failure policy.
                    match exec.error_action {
                        vm::schema::OE_FAIL => {
                            self.stmt_keep_partial.set(true);
                            self.stmt_fail_changes.set(exec.n_change);
                        }
                        vm::schema::OE_ROLLBACK => self.stmt_rollback_tx.set(true),
                        _ => {}
                    }
                    break Err(e);
                }
            }
        };
        // Triggers/FK area: rows changed by trigger sub-programs count in
        // total_changes() (sqlite3VdbeSetChanges on each frame return).
        self.total_changes
            .set(self.total_changes.get() + exec.s.prog.n_sub_change);
        let counters = (exec.s.prog.n_deferred_cons, exec.s.prog.n_deferred_imm_cons);
        if defer && r.is_ok() {
            // Checked by the deferred halt.
            self.fk_deferred.set(counters);
        } else {
            self.fk_counters_after_statement(
                counters,
                r.is_err(),
                exec.error_action,
                prog.uses_stmt_journal,
            );
        }
        let op = super::halt_op(r.as_ref().err(), exec.error_action, stmt_journal);
        self.vm_vtab_stmt_end(stmt_journal, op);
        let pre_updates = exec.s.hook.pre_update.take();
        match &cache {
            Some(c) => c.recycle(exec, scratch),
            None => drop(exec),
        }
        if let Some(calls) = pre_updates {
            self.vm_session_record(calls);
        }
        for (code, tab, rowid) in changes {
            self.expire_blobs(&tab.name, rowid);
            let op = match code {
                SQLITE_INSERT => super::UpdateOp::Insert,
                SQLITE_UPDATE => super::UpdateOp::Update,
                _ => super::UpdateOp::Delete,
            };
            self.fire_update_hook(op, &tab.name, rowid);
        }
        if let Err(e) = &r
            && is_schema_changed(e)
        {
            // `SQLITE_SCHEMA` before the program did anything: reload the
            // catalog; the caller prepares the statement again.
            let _ = self.vm_sync_schema();
            return None;
        }
        // RETURNING rows are only kept when the statement succeeded.
        if r.is_ok() && !ret_rows.is_empty() {
            self.returning_rows.borrow_mut().extend(ret_rows);
        }
        if r.is_ok() && !prog.a_col_name.is_empty() {
            *self.returning_cols.borrow_mut() = prog.a_col_name.clone();
        }
        Some(r)
    }

    /// Deliver the VM's pre-update hook calls to the session recorder
    /// (`sessionPreupdateHook`): the old and new rows are decoded in full
    /// (defaults for columns added later, the INTEGER PRIMARY KEY from the
    /// rowid, generated columns),
    /// and a call made from a trigger or foreign-key action program
    /// (`sqlite3_preupdate_depth() > 0`) is an indirect change.
    pub(super) fn vm_session_record(&self, calls: Vec<vm::vdbe::exec_hook::PreUpdate>) {
        use crate::session::ChangeOp;
        let encoding = self.backend.source().header().text_encoding;
        for c in calls {
            // `db->aDb[iDb].zDbSName`: the database the row is in.
            let db: &str = match c.i_db {
                0 => "main",
                1 => "temp",
                i => match self.attached.get(i as usize - 2) {
                    Some(d) => &d.name,
                    None => continue,
                },
            };
            // A table the program itself created (`sqlite_stat1`, by
            // ANALYZE) is not in the catalog yet: read it from the file.
            let fresh;
            let (schema, meta) = match self.session_meta(db, &c.tab.name) {
                Some(x) => x,
                None => {
                    let Ok(r) = self.resolve_db(Some(db)) else {
                        continue;
                    };
                    if r == super::DbRef::Temp && self.temp_db.is_none() {
                        continue;
                    }
                    let Ok(s) = crate::schema::Schema::read(self.db_parts(r).1.source()) else {
                        continue;
                    };
                    fresh = s;
                    let Ok(m) = self.table_meta_in(&fresh, &c.tab.name) else {
                        continue;
                    };
                    (&fresh, m)
                }
            };
            let decode = |key: i64, rec: &Option<Vec<u8>>| {
                rec.as_deref()
                    .and_then(|r| self.decode_full_row(&meta, key, r, encoding).ok())
            };
            let mut old = decode(c.key1, &c.old);
            let mut new = decode(c.key2, &c.new);
            // A WITHOUT ROWID table reports the PRIMARY KEY index entry
            // (`sqlite3_preupdate_old`, and `_new` of an INSERT map the
            // columns through sqlite3TableColumnToIndex): back to table
            // column order.
            if !c.tab.has_rowid()
                && let Some(pk) = c.tab.pk_index()
            {
                let reorder = |row: &mut Option<Vec<Value>>| {
                    if let Some(r) = row.as_mut() {
                        let mut out = alloc::vec![Value::Null; c.tab.a_col.len()];
                        for (k, &j) in pk.ai_column.iter().enumerate() {
                            if let (Some(v), Ok(j)) = (r.get_mut(k), usize::try_from(j))
                                && j < out.len()
                            {
                                out[j] = core::mem::take(v);
                            }
                        }
                        *r = out;
                    }
                };
                reorder(&mut old);
                if c.op == SQLITE_INSERT {
                    reorder(&mut new);
                }
            }
            let op = match c.op {
                SQLITE_INSERT => ChangeOp::Insert,
                SQLITE_UPDATE => ChangeOp::Update,
                _ => ChangeOp::Delete,
            };
            self.session_record_row(
                db,
                schema,
                &c.tab.name,
                &meta,
                op,
                (c.key1, c.key2),
                old.as_deref(),
                new.as_deref(),
                c.depth > 0,
            );
        }
    }

    #[cfg(feature = "capi")]
    /// What a write through this connection changes: compared between the
    /// steps of a [`VmStream`] to notice that another statement wrote while
    /// the stream's cursors were parked.
    fn vm_write_sig(&self) -> VmWriteSig {
        let sig = |b: &Backend| {
            let src = b.source();
            let h = src.header();
            let dirty = match b {
                Backend::Write(w) => w.resident_dirty_pages(),
                Backend::Read(_) => 0,
            };
            let token = src.commit_token();
            let cc = (token ^ (token >> 32)) as u32;
            (h.schema_cookie, cc, src.page_count(), dirty)
        };
        let (cookie, cc, pages, dirty) = sig(&self.backend);
        // TEMP and the attached databases: one more of the same, folded.
        let aux = self
            .temp_db
            .iter()
            .chain(self.attached.iter())
            .map(|d| sig(&d.backend))
            .fold(self.vm_aux_gen.get(), |acc, (a, b, c, d)| {
                let mut h = acc;
                for x in [u64::from(a), u64::from(b), u64::from(c), d as u64] {
                    h = h.wrapping_mul(0x0100_0000_01b3) ^ x;
                }
                h
            });
        (self.total_changes.get(), cookie, cc, pages, dirty, aux)
    }

    #[cfg(feature = "capi")]
    /// Start a `SELECT` on the VM for row-at-a-time stepping (the C API's
    /// `sqlite3_step`): `None` when the VM is off or the statement does not
    /// run there (the caller then uses the materialising path, which also
    /// reports any error). Takes the same locks as [`query`](Self::query)
    /// and keeps them until [`vm_stream_end`](Self::vm_stream_end).
    pub(crate) fn vm_stream_start(
        &self,
        sql: &str,
        params: &Params,
        prev: Option<&VmStream>,
    ) -> Option<Result<VmStream>> {
        // On a shared cache: the schema lock and another connection's schema
        // change, as the materialising path checks them.
        if self.shared_cache.is_some()
            && let Err(e) = self
                .shared_cache_schema_check()
                .and_then(|()| self.shared_cache_refresh_ref())
        {
            return Some(Err(e));
        }
        // A reset statement reruns its program unless the schema changed
        // since it was prepared (its program cache is gone then).
        let sel = if prev.is_some() {
            None
        } else {
            let Ok(Statement::Select(sel)) = self.parse_cached(sql) else {
                return None;
            };
            if self.check_cte_limit(&sel).is_err() {
                return None;
            }
            // `sqlite3_prepare` consults the authorizer (a reset statement
            // is not authorized again); without the VM's calls the
            // materialising path authorizes it.
            self.auth_prepared.take();
            // Authorized by the C API's `sqlite3_prepare` already.
            if !self.preauth_replay(sql) && self.has_authorizer() {
                let stmt = Statement::Select(sel.clone());
                self.auth_noop.set(false);
                match self.vm_authorize(&stmt, sql) {
                    Ok(()) => *self.auth_prepared.borrow_mut() = Some(String::from(sql)),
                    Err(e) => return Some(Err(e)),
                }
            }
            Some(sel)
        };
        let took_transient = if !self.in_tx
            && self.open_savepoints == 0
            && let Backend::Write(w) = &*self.backend
        {
            match self.with_busy_retry(|| w.begin_autocommit_read()) {
                Ok(t) => t,
                Err(e) => return Some(Err(e)),
            }
        } else {
            false
        };
        let mut stream = VmStream {
            prog: Rc::new(Vdbe::default()),
            cache: None,
            vars: Vec::new(),
            took_transient,
            sig: (0, 0, 0, 0, 0, 0),
            shared: self.shared_cache_stream_begin(),
        };
        self.revalidate_read_caches();
        if let Err(e) = self.ensure_read_txn_lock() {
            self.vm_stream_end(&mut stream);
            return Some(Err(e));
        }
        let cache = self.vm_sync_schema().ok().map(|()| self.vm_stmt_cache());
        let reuse = prev.filter(|p| match (&p.cache, &cache) {
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            _ => false,
        });
        let prog = match (reuse, sel) {
            (Some(p), _) => Some(Rc::clone(&p.prog)),
            // A compile error is reported by the materialising path.
            (None, Some(sel)) => self
                .vm_prepare_cached(
                    |s| matches!(s, Statement::Select(c) if *c == sel),
                    || Statement::Select(sel.clone()),
                )
                .ok(),
            (None, None) => {
                // Prepared against an older schema: start over.
                self.vm_stream_end(&mut stream);
                return self.vm_stream_start(sql, params, None);
            }
        };
        let Some(prog) = prog else {
            self.vm_stream_end(&mut stream);
            return None;
        };
        // Runs on the VM: nothing left for the materialising path.
        self.auth_prepared.take();
        stream.vars = Self::vm_bind(&prog, params);
        stream.prog = prog;
        stream.cache = cache;
        stream.sig = self.vm_write_sig();
        Some(Ok(stream))
    }

    #[cfg(feature = "capi")]
    /// One `sqlite3_step` of a [`VmStream`]'s program. If anything wrote to
    /// the database since the previous step (another statement of this
    /// connection), every b-tree cursor of the program first saves its
    /// position and re-seeks lazily — `saveAllCursors` across statements.
    pub(crate) fn vm_stream_step(
        &self,
        stream: &mut VmStream,
        exec: &mut VdbeExec,
    ) -> Result<StepResult> {
        let sig = self.vm_write_sig();
        let pager: &dyn crate::pager::PageSource = match &*self.backend {
            Backend::Write(w) => w.as_ref(),
            Backend::Read(r) => r.as_ref(),
        };
        if sig != stream.sig {
            stream.sig = sig;
            for c in exec.cursors.iter_mut().flatten() {
                if c.e_cur_type == CURTYPE_BTREE && c.eph.is_none() {
                    // The cursor's own database (`iDb`).
                    let pg = match c.i_db {
                        i if i <= 0 => Some(pager),
                        1 => self.temp_db.as_ref().map(|d| d.backend.source()),
                        i => self
                            .attached
                            .get(i as usize - 2)
                            .map(|d| d.backend.source()),
                    };
                    if let Some(pg) = pg {
                        c.bt.save_position(pg)?;
                    }
                    c.row.page = None;
                    c.cache_status = CACHE_STALE;
                }
            }
        }
        let mut env = VdbeEnv {
            main: PagerRef::Read(pager),
            vars: &stream.vars,
            last_insert_rowid: &self.last_insert_rowid,
            func_host: Some(self),
            row_changes: None,
            aux: self.vm_aux_read(),
        };
        exec.step(&mut env)
    }

    #[cfg(feature = "capi")]
    /// Release what [`vm_stream_start`](Self::vm_stream_start) took
    /// (`sqlite3_reset` / `sqlite3_finalize` / the program halting).
    /// Idempotent.
    pub(crate) fn vm_stream_end(&self, stream: &mut VmStream) {
        if core::mem::take(&mut stream.took_transient)
            && let Backend::Write(w) = &*self.backend
        {
            w.end_autocommit_read();
        }
        if core::mem::take(&mut stream.shared) {
            self.shared_cache_stream_end();
        }
    }
}

#[cfg(feature = "capi")]
/// [`Connection::vm_write_sig`]: total changes, schema cookie, change
/// counter, page count, dirty pages, and a digest of the same of TEMP and
/// the attached databases.
type VmWriteSig = (i64, u32, u32, u32, usize, u64);

#[cfg(feature = "capi")]
/// A `SELECT` stepped one row at a time on the VM (see
/// [`Connection::vm_stream_start`]). The caller runs `prog` with a
/// `VdbeExec` of its own and passes it to every
/// [`Connection::vm_stream_step`].
pub(crate) struct VmStream {
    /// The prepared program (shared with the connection's program cache).
    pub(crate) prog: Rc<Vdbe>,
    /// The program cache `prog` came from: a different one means the
    /// schema changed and the program must be prepared again.
    cache: Option<Rc<VmStmtCache>>,
    /// Bound parameter values (`Vdbe.aVar`).
    pub(crate) vars: Vec<Value>,
    /// Whether the transient autocommit read lock is held.
    took_transient: bool,
    /// [`Connection::vm_write_sig`] at the previous step.
    sig: VmWriteSig,
    /// Whether it holds a shared cache's table locks
    /// ([`Connection::shared_cache_stream_begin`]).
    shared: bool,
}

/// The connection services SQL functions need while a write program runs
/// (functions area): a field-wise view of the [`Connection`], whose pager is
/// mutably borrowed by the program at the same time.
pub(super) struct DmlFuncHost<'a> {
    pub(super) last_insert_rowid: &'a core::cell::Cell<i64>,
    pub(super) changes: &'a core::cell::Cell<i64>,
    pub(super) total_changes: &'a core::cell::Cell<i64>,
    pub(super) rng_state: &'a core::cell::Cell<u64>,
    pub(super) case_sensitive_like: bool,
    pub(super) functions: &'a alloc::collections::BTreeMap<String, super::ScalarFunction>,
    /// `OP_TableLock`: the shared cache, `PRAGMA read_uncommitted`, and
    /// whether the connection is in autocommit mode.
    pub(super) shared_cache: Option<&'a super::shared_cache::Member>,
    pub(super) read_uncommitted: bool,
    pub(super) autocommit: bool,
    /// `db->nSavepoint`: the open SAVEPOINTs (`sqlite3VtabBegin` opens as
    /// many on a virtual table that joins the transaction).
    pub(super) savepoint_depth: i32,
    // VM-parity-tails (appended field):
    /// The functions registered with a connection argument, which the
    /// program calls by suspending (see [`ConnUdfCalls`]); `None`: they are
    /// unknown here.
    pub(super) conn_udfs: Option<&'a ConnUdfCalls<'a>>,
    // Misc modules (appended field):
    /// The connection's statements and `carray` bindings (`sqlite_stmt`,
    /// `carray`).
    pub(super) misc: Option<&'a crate::vtab::vm_stmt::ConnMisc>,
    // DDL nested statements (appended field):
    /// The statements a schema-changing program prepares while it runs
    /// (`pragma_quick_check`'s `PRAGMA`, `sqlite_check_type`'s `SELECT`),
    /// which the program suspends on (see [`DdlHostCalls`]); `None`: they
    /// are not available.
    pub(super) ddl_calls: Option<&'a DdlHostCalls>,
    // Registered aggregates (appended field):
    /// The aggregate functions registered on the connection.
    pub(super) aggregates:
        Option<&'a alloc::collections::BTreeMap<String, super::AggregateFactory>>,
    /// `PRAGMA data_version` of the main database, when the program may
    /// read it.
    pub(super) data_version: Option<i64>,
    /// The connection's authorizer, lent to the virtual tables preparing
    /// their internal statements.
    pub(super) authorizer: Option<&'a super::auth::AuthSlot>,
}

/// A statement a running schema-changing program prepares against the
/// schema its `OP_ParseSchema` reloaded (`sqlite3_prepare` inside
/// `pragmaVtabFilter` / `checkTypeFunc`).
#[derive(Debug, Clone)]
pub(super) enum DdlHostCall {
    /// `PRAGMA [schema.]name[=arg]` (`pragmaVtabFilter`).
    Pragma {
        schema: Option<String>,
        name: String,
        arg: Option<Value>,
    },
    /// A query, whose rows are the result.
    Query(String),
}

/// The calls of [`DdlHostCall`] while a schema-changing program runs: the
/// connection's pager is borrowed by the program, so the call suspends it
/// (reported as [`vm::vdbe::exec::UDF_SUSPEND`], the instruction is
/// re-executed); the caller reloads the catalog from the pager, runs the
/// statement with the connection and stores its rows for the
/// re-execution.
#[derive(Default)]
pub(super) struct DdlHostCalls {
    /// The call the program is suspended on.
    pub(super) call: core::cell::RefCell<Option<DdlHostCall>>,
    /// The rows of that call, for the re-executed instruction.
    pub(super) result: core::cell::RefCell<Option<Result<Vec<Vec<Value>>>>>,
}

impl DdlHostCalls {
    /// The rows of `call`: the stored result of the suspended call, or a
    /// suspension.
    fn rows(&self, call: DdlHostCall) -> Result<Vec<Vec<Value>>> {
        if let Some(r) = self.result.borrow_mut().take() {
            return r;
        }
        *self.call.borrow_mut() = Some(call);
        Err(crate::error::Error::Unsupported(
            vm::vdbe::exec::UDF_SUSPEND,
        ))
    }
}

/// `checkTypeFunc` (alter.c), `sqlite_check_type(DB, TAB, COL, TYPE)`: 1
/// when the first row of `DB.TAB` has a value of `COL` whose `typeof()` is
/// not `TYPE`, else NULL.
fn check_type_func(calls: &DdlHostCalls, args: &[Value]) -> Result<Value> {
    let text = |i: usize| match args.get(i) {
        None | Some(Value::Null) => None,
        Some(v) => Some(crate::func::ops::to_text(v)),
    };
    let (Some(z_db), Some(z_tab), Some(z_col), Some(z_type)) = (text(0), text(1), text(2), text(3))
    else {
        return Ok(Value::Null);
    };
    let w = |z: &str| z.replace('"', "\"\"");
    let rows = calls.rows(DdlHostCall::Query(alloc::format!(
        "SELECT typeof(\"{}\") FROM \"{}\".\"{}\" LIMIT 1",
        w(&z_col),
        w(&z_db),
        w(&z_tab)
    )))?;
    Ok(match rows.first().and_then(|r| r.first()) {
        Some(v) if !crate::func::ops::to_text(v).eq_ignore_ascii_case(&z_type) => Value::Integer(1),
        _ => Value::Null,
    })
}

/// The functions registered with a connection argument
/// ([`Connection::register_function_with_conn`]) while a write program
/// runs: the connection is borrowed by the program, so a call suspends it
/// (`OP_Function` reports [`vm::vdbe::exec::UDF_SUSPEND`] and is
/// re-executed); the caller makes the call with the connection and
/// stores the result for the re-execution.
pub(super) struct ConnUdfCalls<'a> {
    pub(super) functions: &'a alloc::collections::BTreeMap<String, super::ConnScalarFunction>,
    /// The call the program is suspended on: `(name, arguments)`.
    pub(super) call: core::cell::RefCell<Option<(String, Vec<Value>)>>,
    /// The result of that call, for the re-executed `OP_Function`.
    pub(super) result: core::cell::RefCell<Option<Result<Value>>>,
}

impl crate::vm::vdbe::host::FuncHost for DmlFuncHost<'_> {
    fn data_version(&self, i_db: i32) -> Option<i64> {
        if i_db == 0 {
            self.data_version
        } else {
            Some(1)
        }
    }
    fn vtab_live_stmts(&self) -> Option<Vec<crate::vtab::vm_stmt::LiveStmt>> {
        Some(self.misc?.stmts.borrow().clone())
    }
    fn vtab_carray(&self, var: i64) -> Option<Rc<crate::vtab::vm_carray::CArray>> {
        self.misc?.carray(var)
    }
    fn vm_pointer_param(&self, var: i32) -> bool {
        self.misc
            .is_some_and(|m| m.carray(i64::from(var)).is_some())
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
        // Same generator as `Connection::next_random` (SplitMix64).
        let s = self.rng_state.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.rng_state.set(s);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        z as i64
    }
    fn new_app_aggregate(&self, name: &str) -> Option<Box<dyn super::AggregateFunction>> {
        self.aggregates?.get(name).map(|f| f())
    }
    fn call_udf(&self, name: &str, args: &[Value]) -> Option<Result<Value>> {
        if let Some(f) = self.functions.get(name) {
            return Some(f(args));
        }
        if name == "sqlite_check_type"
            && let Some(calls) = self.ddl_calls
        {
            return Some(check_type_func(calls, args));
        }
        let udfs = self.conn_udfs?;
        if !udfs.functions.contains_key(name) {
            return None;
        }
        if let Some(r) = udfs.result.borrow_mut().take() {
            return Some(r);
        }
        *udfs.call.borrow_mut() = Some((String::from(name), args.to_vec()));
        Some(Err(crate::error::Error::Unsupported(
            vm::vdbe::exec::UDF_SUSPEND,
        )))
    }
    fn vtab_pragma_rows(
        &self,
        schema: Option<&str>,
        name: &str,
        arg: Option<&Value>,
    ) -> Option<Result<Vec<Vec<Value>>>> {
        let calls = self.ddl_calls?;
        Some(calls.rows(DdlHostCall::Pragma {
            schema: schema.map(String::from),
            name: String::from(name),
            arg: arg.cloned(),
        }))
    }
    fn vm_autocommit(&self) -> bool {
        self.autocommit
    }
    fn vm_savepoint_depth(&self) -> i32 {
        self.savepoint_depth
    }
    fn vm_write_stmt_active(&self) -> bool {
        self.misc.is_some_and(|m| !m.select_writes.get())
    }
    fn vtab_auth_take(&self) -> Option<Box<crate::vm::codegen::auth::AuthFn>> {
        super::auth::auth_lend(self.authorizer?, self.misc?)
    }
    fn vtab_auth_restore(&self, cb: Box<crate::vm::codegen::auth::AuthFn>) {
        if let (Some(slot), Some(misc)) = (self.authorizer, self.misc) {
            super::auth::auth_unlend(slot, misc, cb);
        }
    }
    fn vtab_stmt_epoch(&self) -> u64 {
        self.misc.map_or(0, |m| m.stmt_epoch.get())
    }
    fn vtab_conn_ext(&self) -> Option<Rc<crate::vtab::vm_stmt::VmConnExt>> {
        self.misc.map(|m| Rc::clone(&m.ext))
    }
    fn table_lock(&self, table: &str, write: bool) -> Result<()> {
        match self.shared_cache {
            Some(m) => m.lock_table(table, write, self.read_uncommitted, self.autocommit),
            None => Ok(()),
        }
    }
}

/// Storage a running `SELECT` borrows from its caller: the prepared program
/// and the bound variables, which the run's [`VdbeExec`] and [`VdbeEnv`]
/// point into (a [`Statement`](super::stmt::Statement) keeps it between
/// runs; [`Connection::query`] keeps it on its stack).
#[derive(Default)]
pub(crate) struct RunSlot {
    prog: Option<Rc<Vdbe>>,
    bound: Vec<Value>,
    /// The program a re-run starts from without looking it up by its text
    /// (set by [`Connection::prepare`](super::Connection::prepare) and by a
    /// run started on the fast path).
    pub(super) hint: Option<TextHit>,
    /// The same for an INSERT / UPDATE / DELETE.
    pub(super) dml_hint: Option<DmlHint>,
    /// The execution state the last `SELECT` run in this slot left, for the
    /// next run (`sqlite3_reset` keeps a statement's registers and
    /// cursors).
    scratch: Option<VdbeScratch>,
}

/// The INSERT / UPDATE / DELETE program a [`Statement`](super::stmt::Statement)
/// last ran on the fast path ([`Connection::vm_dml_fast`]), reused by its
/// next run without looking its text up while the program cache and its
/// DML index are unchanged.
pub(crate) struct DmlHint {
    hit: TextHit,
    generation: u64,
    /// The execution state its last run left (`sqlite3_reset` keeps a
    /// statement's registers and cursors).
    scratch: Option<VdbeScratch>,
}

/// Whether nothing a run of `prog` (or of its trigger programs) does can
/// see the connection's running statements (`sqlite_stmt`,
/// `db->nVdbeActive`): no virtual table, no SQL function (a function
/// registered with a connection argument can run any SQL), no nested SQL.
/// Such a run need not be registered in `sqlite_stmt`, as nothing can list
/// it while it runs.
#[allow(non_upper_case_globals)]
fn prog_quiet(prog: &Vdbe) -> bool {
    use vm::opcodes::*;
    let quiet = |ops: &[vm::vdbe::VdbeOp]| {
        !ops.iter().any(|op| {
            matches!(
                op.opcode,
                OP_Function
                    | OP_PureFunc
                    | OP_AggStep
                    | OP_AggStep1
                    | OP_AggInverse
                    | OP_AggValue
                    | OP_AggFinal
                    | OP_SqlExec
                    | OP_ParseSchema
                    | OP_VBegin
                    | OP_VCheck
                    | OP_VColumn
                    | OP_VCreate
                    | OP_VDestroy
                    | OP_VFilter
                    | OP_VInitIn
                    | OP_VNext
                    | OP_VOpen
                    | OP_VRename
                    | OP_VUpdate
            )
        })
    };
    quiet(&prog.a_op) && prog.a_sub.iter().all(|s| quiet(&s.a_op))
}

/// A program found by its SQL text: the program, its cache and the
/// [`TextKey`] it was found under.
#[derive(Clone)]
pub(crate) struct TextHit {
    prog: Rc<Vdbe>,
    cache: Rc<VmStmtCache>,
    key: TextKey,
    /// [`prog_quiet`] of the program.
    quiet: bool,
}

impl RunSlot {
    /// The program of the last run started in this slot.
    pub(super) fn prog_rc(&self) -> Option<&Rc<Vdbe>> {
        self.prog.as_ref()
    }
}

impl TextHit {
    /// A program found under `key` in `cache`.
    fn new(prog: Rc<Vdbe>, cache: Rc<VmStmtCache>, key: TextKey) -> TextHit {
        let quiet = prog_quiet(&prog);
        TextHit {
            prog,
            cache,
            key,
            quiet,
        }
    }

    /// The program.
    pub(super) fn prog_rc(&self) -> &Rc<Vdbe> {
        &self.prog
    }
}

/// A `SELECT` program started on the VM and stepped one row at a time (the
/// streaming form of [`Connection::vm_run_select`]). It holds the statement's
/// locks until [`Connection::select_run_finish`].
pub(crate) struct SelectRun<'s> {
    /// The program, owned by the caller's [`RunSlot`].
    prog: &'s Rc<Vdbe>,
    exec: VdbeExec<'s>,
    env: VdbeEnv<'s>,
    /// The program cache the run's allocations go back to (unless the
    /// slot keeps them: `home`).
    cache: Rc<VmStmtCache>,
    /// The caller's slot for the execution state, for its next run.
    home: &'s mut Option<VdbeScratch>,
    /// Whether the transient autocommit read lock is held.
    took_transient: bool,
    /// Whether a run that completes indexes the program by its SQL text.
    cache_text: bool,
    /// Whether the program has been stepped.
    pub(crate) started: bool,
    /// Whether a row of no columns is skipped (a `PRAGMA`'s: `PRAGMA
    /// incremental_vacuum` returns such rows, which are not results).
    skip_empty: bool,
    /// Whether it runs on a shared cache, holding its table locks until it
    /// ends ([`Connection::shared_cache_stream_begin`]).
    shared: bool,
}

/// What [`Connection::vm_open_fast`] found: the program, its cache, and
/// whether it took the transient read lock.
pub(crate) struct FastStart {
    hit: TextHit,
    took_transient: bool,
}

impl FastStart {
    /// The program found.
    pub(super) fn prog(&self) -> &Vdbe {
        &self.hit.prog
    }

    /// Whether nothing the program runs can see the connection's running
    /// statements ([`prog_quiet`]): it needs no `sqlite_stmt` entry, and
    /// it opens no virtual table.
    pub(super) fn quiet(&self) -> bool {
        self.hit.quiet
    }

    /// Give up the start, releasing the transient read lock it took.
    pub(super) fn cancel(self, conn: &Connection) {
        if self.took_transient
            && let Backend::Write(w) = &*conn.backend
        {
            w.end_autocommit_read();
        }
    }

    /// Start the program.
    pub(super) fn start<'s>(
        self,
        conn: &'s Connection,
        params: &'s Params,
        slot: &'s mut RunSlot,
    ) -> SelectRun<'s> {
        let TextHit { prog, cache, .. } = self.hit.clone();
        slot.hint = Some(self.hit);
        conn.select_run_start(prog, params, slot, cache, self.took_transient, false)
    }
}

impl<'s> SelectRun<'s> {
    /// The result column names.
    pub(crate) fn columns(&self) -> &'s [String] {
        let prog: &'s Vdbe = self.prog;
        &prog.a_col_name
    }

    /// The current result row (after a step returned a row).
    pub(crate) fn row(&self) -> &[Mem] {
        self.exec.result_row()
    }
}

impl Connection {
    /// The prepared program of a `SELECT` text that ran before.
    pub(super) fn vm_text_hit(&self, sql: &str) -> Option<TextHit> {
        let key = self.vm_text_key();
        let cache = self.vm_stmt_cache();
        let prog = cache.lookup_text(sql, key)?;
        Some(TextHit::new(prog, cache, key))
    }

    /// Find the prepared program of a `SELECT` text that ran before and take
    /// its locks (the fast path of [`query`](Self::query): an `sqlite3_stmt`
    /// re-run after `sqlite3_reset`, with no parse and no statement lookup), for
    /// [`select_run_start`](Self::select_run_start): `None` means "use the
    /// general path" (nothing has run, no lock is held).
    ///
    /// `hint` is the program an earlier run of the same text found, used
    /// when the text key still matches (the program cache is checked below).
    pub(super) fn vm_open_fast(
        &self,
        sql: &str,
        hint: Option<&TextHit>,
    ) -> Option<Result<FastStart>> {
        if self.shared_cache.is_some() || self.authorizer.borrow().is_some() || self.open_pending()
        {
            return None;
        }
        let key = self.vm_text_key();
        let hit = match hint {
            Some(h) if h.key == key => h.clone(),
            _ => {
                let cache = self.vm_stmt_cache();
                let prog = cache.lookup_text(sql, key)?;
                TextHit::new(prog, cache, key)
            }
        };
        let took_transient = if !self.in_tx
            && self.open_savepoints == 0
            && let Backend::Write(w) = &*self.backend
        {
            match self.with_busy_retry(|| w.begin_autocommit_read()) {
                Ok(t) => t,
                Err(e) => return Some(Err(e)),
            }
        } else {
            false
        };
        let release = || {
            if took_transient && let Backend::Write(w) = &*self.backend {
                w.end_autocommit_read();
            }
        };
        self.revalidate_read_caches();
        if let Err(e) = self.ensure_read_txn_lock() {
            release();
            return Some(Err(e));
        }
        // A foreign schema change since the program was cached: start over.
        if self.vm_sync_schema().is_err() || !Rc::ptr_eq(&self.vm_stmt_cache(), &hit.cache) {
            release();
            return None;
        }
        Some(Ok(FastStart {
            hit,
            took_transient,
        }))
    }

    /// Prepare a `SELECT` on the VM and start it, to be stepped one row at
    /// a time ([`SelectRun`]); the caller holds the transient read
    /// lock `took_transient` says it took, which the run now owns.
    pub(super) fn vm_open_select<'s>(
        &'s self,
        sql: &str,
        sel: &Select,
        params: &'s Params,
        slot: &'s mut RunSlot,
        took_transient: bool,
    ) -> Result<SelectRun<'s>> {
        // (On a shared cache its table locks are held until it ends.)
        let shared = self.shared_cache_stream_begin();
        let prog = self.vm_prepare_cached(
            |s| matches!(s, Statement::Select(c) if c == sel),
            || Statement::Select(sel.clone()),
        );
        let prog = match prog {
            Ok(p) => p,
            Err(e) => {
                if took_transient && let Backend::Write(w) = &*self.backend {
                    w.end_autocommit_read();
                }
                if shared {
                    self.shared_cache_stream_end();
                }
                return Err(e);
            }
        };
        let cache = self.vm_stmt_cache();
        let cache_text = sql.len() <= VmStmtCache::MAX_TEXT;
        let mut run = self.select_run_start(prog, params, slot, cache, took_transient, cache_text);
        run.shared = shared;
        Ok(run)
    }

    /// Start `prog` (see [`SelectRun`]).
    fn select_run_start<'s>(
        &'s self,
        prog: Rc<Vdbe>,
        params: &'s Params,
        slot: &'s mut RunSlot,
        cache: Rc<VmStmtCache>,
        took_transient: bool,
        cache_text: bool,
    ) -> SelectRun<'s> {
        let RunSlot {
            prog: p,
            bound,
            scratch: home,
            ..
        } = slot;
        let prog: &'s Rc<Vdbe> = p.insert(prog);
        let vars = Self::vm_bind_ref(prog, params, bound);
        let pager = match &*self.backend {
            Backend::Write(w) => PagerRef::Read(w.as_ref()),
            Backend::Read(r) => PagerRef::Read(r.as_ref()),
        };
        let env = VdbeEnv {
            main: pager,
            vars,
            last_insert_rowid: &self.last_insert_rowid,
            func_host: Some(self),
            row_changes: None,
            aux: self.vm_aux_read(),
        };
        self.vm_note_scan(prog);
        SelectRun {
            prog,
            exec: cache.exec(prog, Some(&mut *home)),
            home,
            env,
            cache,
            took_transient,
            cache_text,
            started: false,
            skip_empty: false,
            shared: false,
        }
    }

    /// Start a `PRAGMA` program (see [`Connection::vm_open_pragma`]):
    /// `setup` prepares its run-time state.
    pub(super) fn pragma_run_start<'s>(
        &'s self,
        prog: Rc<Vdbe>,
        params: &'s Params,
        slot: &'s mut RunSlot,
        setup: impl FnOnce(&mut VdbeExec<'s>),
    ) -> SelectRun<'s> {
        let cache = self.vm_stmt_cache();
        let mut run = self.select_run_start(prog, params, slot, cache, false, false);
        run.skip_empty = true;
        setup(&mut run.exec);
        run
    }

    /// Run `run` to its next result row (`true`) or to its end (`false`).
    #[inline]
    pub(crate) fn select_run_step(&self, run: &mut SelectRun) -> Result<bool> {
        run.started = true;
        loop {
            return match run.exec.step(&mut run.env)? {
                StepResult::Row if run.skip_empty && run.exec.result_row().is_empty() => continue,
                StepResult::Row => Ok(true),
                StepResult::Done => Ok(false),
            };
        }
    }

    /// Release what `run` holds. `completed`: it ran to its end without an
    /// error (its program is then indexed by `sql` for the next run).
    pub(crate) fn select_run_finish(&self, run: SelectRun, sql: &str, completed: bool) {
        let SelectRun {
            prog,
            exec,
            env,
            cache,
            home,
            took_transient,
            cache_text,
            shared,
            ..
        } = run;
        drop(env);
        cache.recycle(exec, Some(home));
        if took_transient && let Backend::Write(w) = &*self.backend {
            w.end_autocommit_read();
        }
        if shared {
            self.shared_cache_stream_end();
        }
        if completed && cache_text && !self.auth_ignored.get() {
            self.vm_stmt_cache()
                .insert_text(sql, self.vm_text_key(), prog);
        }
    }

    /// The result-column names and declared types of `stmt`, from its
    /// prepared program (`sqlite3_column_name` / `sqlite3_column_decltype`
    /// before the statement runs); `None` when it does not compile. Only a
    /// statement whose compilation has no effect is compiled: a `SELECT`,
    /// an `INSERT` / `UPDATE` / `DELETE` (columns only with `RETURNING` or
    /// `PRAGMA count_changes`), a `PRAGMA` (its effects are recorded in the
    /// program, not applied) and an `EXPLAIN`; anything else has no columns.
    pub(super) fn vm_stmt_columns(
        &self,
        stmt: &Statement,
    ) -> Option<(Vec<String>, Vec<Option<String>>)> {
        let names = |n: &[&str]| n.iter().map(|s| String::from(*s)).collect();
        match stmt {
            Statement::Select(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_) => {
                let prog = self
                    .vm_prepare_cached(|s| s == stmt, || stmt.clone())
                    .ok()?;
                Some((prog.a_col_name.clone(), prog.a_col_decltype.clone()))
            }
            Statement::Pragma(_) => {
                let prog = self.vm_compile_ddl(stmt, "", false).ok()?;
                Some((prog.a_col_name, Vec::new()))
            }
            Statement::Explain {
                query_plan: true, ..
            } => Some((names(&["id", "parent", "notused", "detail"]), Vec::new())),
            Statement::Explain { .. } => Some((
                names(&["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"]),
                Vec::new(),
            )),
            _ => Some((Vec::new(), Vec::new())),
        }
    }

    /// Whether the `SELECT` `sql` would move to the write path because a
    /// virtual table it reads writes (see
    /// [`VTAB_SELECT_WRITES`](vm::codegen::vtab::VTAB_SELECT_WRITES)): it
    /// calls FTS3's `optimize()`, or reads an `fts5vocab` table inside a
    /// transaction (where its FTS5 table may have pending terms to flush).
    /// Judged from the compiled program, which is cached for the run.
    pub(super) fn select_writes_vtab(&self, sql: &str) -> bool {
        if self.shared_cache.is_some() {
            return false;
        }
        let Ok(stmt) = self.parse_cached(sql) else {
            return false;
        };
        if !matches!(stmt, Statement::Select(_)) {
            return false;
        }
        let Ok(prog) = self.vm_prepare_cached(|s| *s == stmt, || stmt.clone()) else {
            return false;
        };
        self.prog_writes_vtab(&prog)
    }

    /// [`select_writes_vtab`](Self::select_writes_vtab) of the compiled
    /// `SELECT` program `prog`.
    pub(super) fn prog_writes_vtab(&self, prog: &Vdbe) -> bool {
        use vm::vdbe::P4;
        let modules = || {
            prog.a_op.iter().filter_map(|op| match &op.p4 {
                P4::Vtab(vt) if op.opcode == vm::opcodes::OP_VOpen => Some(vt.z_mod_name.as_str()),
                _ => None,
            })
        };
        let optimize = || {
            prog.a_op.iter().any(|op| match &op.p4 {
                P4::FuncCtx(d, _) => d.name.eq_ignore_ascii_case("optimize"),
                P4::FuncDef(d) => d.name.eq_ignore_ascii_case("optimize"),
                _ => false,
            })
        };
        modules().any(|m| {
            ((m.eq_ignore_ascii_case("fts3") || m.eq_ignore_ascii_case("fts4")) && optimize())
                || (m.eq_ignore_ascii_case("fts5vocab") && !self.is_autocommit())
        })
    }

    /// Whether `PRAGMA` statement `stmt` must run through
    /// [`execute_pragma`](Self::execute_pragma) (it writes, or changes what
    /// only a mutable connection holds) rather than [`query`](Self::query).
    pub(super) fn pragma_needs_execute(&self, stmt: &Statement) -> bool {
        self.vm_compile_ddl(stmt, "", false)
            .is_ok_and(|prog| super::vm_route_ddl::pragma_needs_execute(self, &prog))
    }

    /// Whether `e` is the `SQLITE_SCHEMA` of a program that met a stale
    /// schema before doing anything; the catalog is reloaded then, for the
    /// statement to be prepared again.
    pub(crate) fn select_schema_retry(&self, e: &crate::Error) -> bool {
        if is_schema_changed(e) {
            let _ = self.vm_sync_schema();
            return true;
        }
        false
    }
}

/// The statements of a connection that write and have not halted yet
/// (`db->nVdbeWrite`).
///
/// An `INSERT` / `UPDATE` / `DELETE … RETURNING` stepped through
/// [`Rows`](super::stmt::Rows) or `sqlite3_step` runs its program up to its
/// rows (SQLite computes them all into an ephemeral table before handing
/// out the first: `sqlite3CodeReturning`), but halts — commits in autocommit
/// mode (the virtual tables' `xSync` included), fires the commit hook,
/// sets `changes()` — only once stepped past its last row or reset
/// (`sqlite3VdbeHalt`). While one is pending no other statement's halt
/// commits (`db->nVdbeWrite` is not 1), and `COMMIT`, `SAVEPOINT` and
/// `RELEASE` fail (`SQL statements in progress`).
#[derive(Debug, Default)]
pub(crate) struct WriteStmts {
    /// The next top-level INSERT / UPDATE / DELETE run defers its halt.
    defer: core::cell::Cell<bool>,
    /// The run that took `defer` left its virtual tables to the deferred
    /// halt (taken by `run_dml_atomic_with`).
    deferred: core::cell::Cell<bool>,
    /// The change count of the statement whose halt was just deferred.
    pending: core::cell::Cell<Option<usize>>,
    /// How many statements' halts are pending.
    active: core::cell::Cell<u32>,
}

impl WriteStmts {
    /// Whether a statement that writes has its halt pending.
    pub(super) fn any(&self) -> bool {
        self.active.get() > 0
    }

    /// Whether the DML run that just ended deferred its halt.
    pub(super) fn take_deferred(&self) -> bool {
        self.deferred.replace(false)
    }

    /// The DML run that just ended, `affected` rows changed, halts later.
    pub(super) fn push_pending(&self, affected: usize) {
        self.active.set(self.active.get() + 1);
        self.pending.set(Some(affected));
    }
}

/// The deferred halt of a statement that writes (see [`WriteStmts`]), to be
/// passed to [`Connection::write_stmt_halt`] once its rows are handed out.
#[derive(Debug)]
pub(crate) struct PendingHalt {
    /// The rows it changed (`p->nChange`); `None`: it does not count
    /// changes (`p->changeCntOn` clear).
    changes: Option<usize>,
}

impl Connection {
    /// [`execute_returning`](Self::execute_returning) for a caller stepping
    /// the rows: the statement runs up to its rows, its halt left pending
    /// (`None` when there is none: the statement did not run) for
    /// [`write_stmt_halt`](Self::write_stmt_halt).
    pub(crate) fn execute_returning_deferred(
        &mut self,
        sql: &str,
        params: &Params,
    ) -> Result<(QueryResult, Option<PendingHalt>)> {
        self.write_stmts.defer.set(true);
        let r = self.execute_returning(sql, params);
        self.write_stmts.defer.set(false);
        self.write_stmts.deferred.set(false);
        let pending = self.write_stmts.pending.take().map(|changes| PendingHalt {
            changes: Some(changes),
        });
        match r {
            Ok(rows) => Ok((rows, pending)),
            Err(e) => {
                if let Some(p) = pending {
                    let _ = self.write_stmt_halt(p);
                }
                Err(e)
            }
        }
    }

    /// `sqlite3VdbeHalt` of a statement whose halt was deferred
    /// ([`execute_returning_deferred`](Self::execute_returning_deferred)):
    /// in autocommit mode, when no other statement that writes is running,
    /// the deferred foreign keys are checked and the transaction commits;
    /// then `changes()` is set. A failure rolls the transaction back and
    /// the statement changed no rows.
    pub(crate) fn write_stmt_halt(&mut self, p: PendingHalt) -> Result<()> {
        let w = &self.write_stmts;
        w.active.set(w.active.get().saturating_sub(1));
        let r = if self.autocommit_due() {
            self.halt_commit()
        } else {
            Ok(())
        };
        if let Some(n) = p.changes {
            // (`sqlite3VdbeSetChanges`; a failed commit changed nothing.)
            let n = if r.is_ok() { n as i64 } else { 0 };
            self.changes.set(n);
            self.total_changes.set(self.total_changes.get() + n);
        }
        self.shared_cache_end();
        r
    }

    /// [`write_stmt_halt`](Self::write_stmt_halt) on a connection borrowed
    /// shared, which nothing can have written through: no commit is due.
    pub(crate) fn write_stmt_halt_ref(&self, p: PendingHalt) {
        let w = &self.write_stmts;
        w.active.set(w.active.get().saturating_sub(1));
        if let Some(n) = p.changes {
            self.changes.set(n as i64);
            self.total_changes.set(self.total_changes.get() + n as i64);
        }
    }

    /// An `EXPLAIN` (or `EXPLAIN QUERY PLAN`) of a statement that writes
    /// starts handing out its rows: its program is not read-only, so until
    /// it halts it counts as a statement that writes (`db->nVdbeWrite`);
    /// and the halt of the `EXPLAIN` of an INSERT / UPDATE / DELETE
    /// (`dml`), whose program counts changes, sets `changes()` to 0.
    pub(crate) fn explain_halt_begin(&self, dml: bool) -> PendingHalt {
        let w = &self.write_stmts;
        w.active.set(w.active.get() + 1);
        PendingHalt {
            changes: dml.then_some(0),
        }
    }

    /// Whether a database has an open write transaction.
    pub(super) fn write_txn_open(&self) -> bool {
        let writing = |b: &Backend| matches!(b, Backend::Write(w) if w.holds_write_lock());
        writing(&self.backend)
            || self
                .temp_db
                .iter()
                .chain(self.attached.iter())
                .any(|d| writing(&d.backend))
    }

    /// The commit of an autocommit statement's halt when its virtual tables
    /// were left to it: `sqlite3VdbeCheckFkDeferred`, then `vdbeCommit`
    /// (`sqlite3VtabSync`, the commit, `sqlite3VtabCommit`). A failure
    /// rolls everything back.
    pub(super) fn halt_commit(&mut self) -> Result<()> {
        let r = self
            .fk_check_counters()
            .and_then(|()| self.vm_vtab_txn(super::vm_vtab_txn::VtabTxn::Sync));
        if let Err(e) = r {
            self.halt_rollback_all()?;
            return Err(e);
        }
        let vtabs = self.vm_vtabs();
        if self.write_txn_open() {
            self.autocommit_write_commit()?;
            if !self.schema.is_current(self.backend.source()) {
                self.schema = crate::schema::Schema::read(self.backend.source())?;
            }
        }
        self.defer_foreign_keys.set(false);
        self.fk_reset_counters();
        self.vm_vtab_txn_on(vtabs, super::vm_vtab_txn::VtabTxn::Commit)
    }
}
