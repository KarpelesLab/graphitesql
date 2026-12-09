//! Routing between the legacy executor and the SQLite-port VM (`crate::vm`).
//!
//! The VM is the default engine: unless it is disabled
//! (`Connection::set_use_vm(false)`, or `GRAPHITESQL_VM=0` for connections
//! that made no choice) a statement the VM code generator accepts runs as a
//! VDBE program; anything it reports as `Unsupported` (or fails to compile)
//! runs on the legacy executor unchanged. Those fallbacks are what
//! `GRAPHITESQL_VM_TRACE` reports ([`vm::census`]). `EXPLAIN` always prefers the VM listing when the
//! statement compiles, VM enabled or not, since that listing is SQLite's.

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

/// A program cache entry by statement (`None`: does not compile).
type StmtEntry = (Box<Statement>, Option<Rc<Vdbe>>);

/// Programs by SQL text, most recently used first.
type TextList = core::cell::RefCell<Vec<(String, TextKey, Rc<Vdbe>)>>;

/// The connection's prepared VM programs (the `sqlite3_stmt` reuse of
/// `sqlite3_prepare` + `sqlite3_reset`): statements recently compiled on the
/// VM, most recent first, with their programs (`None` = does not compile, so
/// the legacy engine runs it without recompiling every time).
///
/// The cache lives in the schema's memo table, so any schema change (a new
/// catalog read) drops every program, exactly like the schema-cookie check of
/// `OP_Transaction` forcing `sqlite3Reprepare`; a program that still meets a
/// stale cookie at run time reports "database schema has changed" before it
/// has touched anything, and the router then reruns the statement on the
/// legacy engine (which reloads the schema) — the next execution compiles
/// against the new schema.
///
/// `SELECT` programs that ran are also indexed by their SQL text (with the
/// parse limits it was parsed under), so re-running the same text skips
/// parsing altogether ([`Connection::vm_query_fast`]).
#[derive(Default)]
struct VmStmtCache {
    entries: core::cell::RefCell<Vec<StmtEntry>>,
    texts: TextList,
    /// Run-time allocations of finished executions (registers, cursors),
    /// reused by the next ones — `sqlite3_reset` keeping a statement's
    /// memory. Any program can take any entry.
    scratch: core::cell::RefCell<Vec<VdbeScratch>>,
    /// INSERT / UPDATE / DELETE programs that ran as top-level statements on
    /// `main`, by SQL text ([`Connection::vm_dml_fast`]).
    dml_texts: TextList,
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

/// [`Connection::vm_text_key`].
type TextKey = (ParseLimits, i32);

impl VmStmtCache {
    /// Programs kept: a workload's hot statements.
    const CAPACITY: usize = 32;
    /// Longer texts are not indexed.
    const MAX_TEXT: usize = 4096;

    /// Scratch entries kept.
    const SCRATCH: usize = 4;

    /// A start state for running `prog`, from the scratch pool.
    fn exec<'v>(&self, prog: &'v Vdbe) -> VdbeExec<'v> {
        let s = self.scratch.borrow_mut().pop().unwrap_or_default();
        VdbeExec::with_scratch(prog, s)
    }

    /// Return a finished execution's allocations to the pool.
    fn recycle(&self, exec: VdbeExec) {
        if let Some(s) = exec.into_scratch() {
            let mut pool = self.scratch.borrow_mut();
            if pool.len() < Self::SCRATCH {
                pool.push(s);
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

    fn lookup(&self, matches: &impl Fn(&Statement) -> bool) -> Option<Option<Rc<Vdbe>>> {
        let mut e = self.entries.borrow_mut();
        let i = e.iter().position(|(s, _)| matches(s))?;
        if i != 0 {
            e[..=i].rotate_right(1);
        }
        Some(e[0].1.clone())
    }

    fn insert(&self, stmt: Statement, prog: Option<Rc<Vdbe>>) {
        let mut e = self.entries.borrow_mut();
        e.truncate(Self::CAPACITY - 1);
        e.insert(0, (Box::new(stmt), prog));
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

/// The statement kind named in a fallback census line ([`vm::census`]).
fn statement_kind(stmt: &Statement) -> &'static str {
    match stmt {
        Statement::Select(_) => "SELECT",
        Statement::Insert(_) => "INSERT",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::CreateView(_) => "CREATE VIEW",
        Statement::CreateVirtualTable(_) => "CREATE VIRTUAL TABLE",
        Statement::CreateTrigger(_) => "CREATE TRIGGER",
        Statement::Drop(_) => "DROP",
        Statement::Alter(_) => "ALTER TABLE",
        Statement::Begin(_) => "BEGIN",
        Statement::Commit => "COMMIT",
        Statement::Rollback => "ROLLBACK",
        Statement::Savepoint(_) => "SAVEPOINT",
        Statement::Release(_) => "RELEASE",
        Statement::RollbackTo(_) => "ROLLBACK TO",
        Statement::Pragma(_) => "PRAGMA",
        Statement::Vacuum { .. } => "VACUUM",
        Statement::Reindex { .. } => "REINDEX",
        Statement::Analyze(_) => "ANALYZE",
        Statement::Attach { .. } => "ATTACH",
        Statement::Detach(_) => "DETACH",
        Statement::Explain {
            query_plan: true, ..
        } => "EXPLAIN QUERY PLAN",
        Statement::Explain { .. } => "EXPLAIN",
    }
}

/// `SQLITE_SCHEMA` from `OP_Transaction`'s cookie check: the program was
/// compiled against a stale schema and has done nothing yet.
fn is_schema_changed(e: &crate::Error) -> bool {
    matches!(e, crate::Error::Error(m) if m == "database schema has changed")
}

impl Connection {
    /// Choose the engine for this connection: `true` runs every statement
    /// the SQLite-port VM supports as a VDBE program (the default), `false`
    /// runs everything on the legacy executor. Statements the VM declines
    /// run on the legacy executor either way. An explicit choice overrides
    /// the `GRAPHITESQL_VM` environment variable (whose `0` disables the VM
    /// for connections that made none).
    pub fn set_use_vm(&self, on: bool) {
        self.use_vm.set(Some(on));
    }

    /// The fallback census ([`vm::census`]): the top-level statement `sql`
    /// ended (`failed`: with an error). A no-op unless
    /// `GRAPHITESQL_VM_TRACE` is set; pairs with `vm::census::begin`.
    pub(super) fn vm_census_end(&self, sql: &str, failed: bool) {
        if vm::census::enabled() {
            if !self.use_vm() {
                vm::census::decline("VM disabled on the connection");
            }
            vm::census::end(sql, failed, || match crate::sql::parse_one(sql) {
                Ok(s) => statement_kind(&s),
                Err(_) => "unparsed",
            });
        }
    }

    /// Whether statements are routed to the VM: the choice made with
    /// [`set_use_vm`](Self::set_use_vm), else `true` unless the
    /// environment has `GRAPHITESQL_VM=0`.
    pub fn use_vm(&self) -> bool {
        vm::vm_enabled(self.use_vm.get())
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

    /// Whether the connection state lets statements run on the VM at all.
    fn vm_possible(&self) -> bool {
        // The authorizer's calls are made before the statement reaches an
        // engine (`run_auth_sequence`); its `SQLITE_IGNORE` answers are
        // replayed while the VM compiles (`vm_auth_replay`). While the legacy
        // engine has a TEMP / attached database swapped into the `main` slot
        // the slots do not match the VM's `iDb`s.
        self.swap_active.get().is_none()
    }

    /// Make the catalog current with the file before compiling (the schema
    /// reload of `sqlite3Reprepare` / `sqlite3Init` after another connection
    /// changed the schema). Returns `false` when it cannot be reloaded.
    fn vm_sync_schema(&self) -> bool {
        if self.shared_cache.is_none() {
            // The page-1 schema-cookie check of `schema_reload` (also run at
            // every statement start); replacing the catalog drops its
            // program cache.
            return self.check_schema_cookie().is_ok();
        }
        let source = self.backend.source();
        if self.schema.is_current(source) {
            return true;
        }
        match crate::schema::Schema::read(source) {
            Ok(s) => {
                self.schema.supersede(s);
                true
            }
            Err(_) => false,
        }
    }

    /// Compile `stmt` with the VM code generator, if every part is ported.
    fn vm_prepare(&self, stmt: &Statement) -> Option<Vdbe> {
        self.vm_compile(stmt).and_then(Result::ok)
    }

    /// Compile `stmt` with the VM code generator (error routing): `None` when
    /// the VM cannot take it — a precondition below or an
    /// [`Error::Unsupported`](crate::error::Error::Unsupported) from the code
    /// generator (an unported branch) — so the legacy executor runs it;
    /// `Some(Err(e))` for a real SQL error the code generator raised (`no such
    /// collation sequence`, …), which is SQLite's answer for the statement and
    /// is returned as is rather than retried on legacy.
    pub(super) fn vm_compile(&self, stmt: &Statement) -> Option<Result<Vdbe>> {
        match self.vm_compile_unrouted(stmt)? {
            Ok(prog) => Some(Ok(prog)),
            Err(e) => self.vm_route_error(e),
        }
    }

    /// [`vm_compile`](Self::vm_compile) without its error routing: every
    /// error the code generator raised but `Unsupported` (VM-auth: the
    /// authorizer calls of a statement that fails to compile are the
    /// VM's).
    pub(super) fn vm_compile_unrouted(&self, stmt: &Statement) -> Option<Result<Vdbe>> {
        use vm::census::decline;
        if !self.vm_possible() {
            decline("router: authorizer IGNORE answer, or a swapped TEMP/attached database");
            return None;
        }
        // The program's `OP_Transaction` cookie must be the cookie of the
        // catalog it is compiled from.
        if !self.vm_sync_schema() {
            decline("router: schema reload failed");
            return None;
        }
        let cookie = self.backend.source().header().schema_cookie;
        let Ok(schema) = vm::schema::VmSchema::of(&self.schema, cookie) else {
            decline("router: VmSchema::of failed");
            return None;
        };
        let schema = self.vm_with_stats(schema);
        let Some(a_db) = self.vm_a_db() else {
            decline("router: vm_a_db() (TEMP/attached database not modelled)");
            return None;
        };
        let ctx = vm::codegen::PrepareCtx {
            ignore_checks: self.ignore_check_constraints,
            db_flags: self.vm_db_flags(),
            sharable: self.shared_cache.is_some(),
            pre_update_hook: self.session.borrow().is_some(),
            a_db,
            auth: self.vm_auth_replay(),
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
            ..Default::default()
        };
        match vm::codegen::sqlite3_prepare_ctx(stmt, Rc::clone(&schema), ctx) {
            Ok(prog) => {
                if self.vm_stale_reset(&prog) {
                    return self.vm_compile_unrouted(stmt);
                }
                vm::census::compiled();
                Some(Ok(prog))
            }
            Err(crate::error::Error::Unsupported(m)) => {
                decline(m);
                None
            }
            Err(e) => Some(Err(e)),
        }
    }

    /// The routing of a compile error `e` (see [`vm_compile`](Self::vm_compile)).
    fn vm_route_error(&self, e: crate::error::Error) -> Option<Result<Vdbe>> {
        let declined = |m: &str| {
            if vm::census::enabled() {
                vm::census::decline(&alloc::format!("router: VM error retried on legacy: {m}"));
            }
            None
        };
        match e {
            // Name-resolution errors whose source offset the VM does not
            // know (`ErrOffset::Unknown`: a `*` expansion, a reference the
            // AST built without a span): the legacy engine locates them and
            // reports the same error for the statement. One the VM located
            // comes back as `ErrorAt` and is reported as is (the caller's
            // `locate_error` steps back over a `tbl.` qualifier).
            crate::error::Error::Error(m)
                if m.starts_with("no such column: ")
                    || m.starts_with("ambiguous column name: ")
                    || m.starts_with("wrong number of arguments to function ") =>
            {
                declined(m.split(':').next().unwrap_or("wrong number of arguments"))
            }
            e => Some(Err(e)),
        }
    }

    /// The prepared program of `stmt` (`sqlite3_prepare` once, then reused),
    /// with [`vm_compile`](Self::vm_compile)'s routing: `None` when it does
    /// not compile on the VM (remembered, so the legacy engine runs it
    /// without recompiling), `Some(Err)` for a real SQL error (never cached:
    /// the next execution reports it again, like a failed
    /// `sqlite3_prepare`). `matches` tells whether a cached statement is
    /// `stmt`; `make` builds the owned statement on a miss. See
    /// [`VmStmtCache`].
    fn vm_prepare_cached(
        &self,
        matches: impl Fn(&Statement) -> bool,
        make: impl FnOnce() -> Statement,
    ) -> Option<Result<Rc<Vdbe>>> {
        if !self.vm_possible() {
            vm::census::decline(
                "router: authorizer IGNORE answer, or a swapped TEMP/attached database",
            );
            return None;
        }
        if !self.vm_sync_schema() {
            vm::census::decline("router: schema reload failed");
            return None;
        }
        // A program compiled with `SQLITE_IGNORE` answers replayed is
        // compiled afresh; so is one compiled against a stale schema.
        if self.auth_ignored.get() || self.vm_stale_main.get() {
            return self.vm_compile(&make()).map(|r| r.map(Rc::new));
        }
        let Some(cache) = self.vm_stmt_cache() else {
            vm::census::decline("router: no statement cache for the catalog");
            return None;
        };
        if let Some(hit) = cache.lookup(&matches) {
            if hit.is_none() && vm::census::enabled() {
                // Known not to compile: compile again for the census reason.
                let _ = self.vm_compile(&make());
            }
            return hit.map(Ok);
        }
        let stmt = make();
        match self.vm_compile(&stmt) {
            None => {
                cache.insert(stmt, None);
                None
            }
            Some(Ok(prog)) => {
                let prog = Rc::new(prog);
                cache.insert(stmt, Some(Rc::clone(&prog)));
                Some(Ok(prog))
            }
            Some(Err(e)) => Some(Err(e)),
        }
    }

    /// The program cache of the current catalog. Keyed by the header's
    /// schema cookie too, which the cached programs' `OP_Transaction` checks:
    /// the pager's header can catch up with the file (at the next write lock)
    /// after the catalog was already reloaded from page 1, and programs
    /// compiled against the older header cookie must then be prepared again.
    fn vm_stmt_cache(&self) -> Option<Rc<VmStmtCache>> {
        let key: CacheKey = (
            self.backend.source().header().schema_cookie,
            // SQLITE_IgnoreChecks changes the programs (DML package 2).
            self.ignore_check_constraints,
            // Triggers/FK area: the db->flags the programs depend on.
            self.vm_db_flags(),
            // Shared-cache programs carry OP_TableLock.
            self.shared_cache.is_some(),
            // DELETE skips the truncate optimization under a pre-update hook.
            self.session.borrow().is_some(),
            // TEMP and the attached databases (VM-cache).
            self.vm_aux_key(),
            // PRAGMA case_sensitive_like's `like` (sqlite3CreateFunc expires
            // the prepared statements).
            self.vm_like_case(),
        );
        let caches = self.schema.memo_slot(VmStmtCaches::default);
        let mut v = caches.0.borrow_mut();
        if let Some((_, c)) = v.iter().find(|(k, _)| cache_key_eq(k, &key)) {
            return Some(Rc::clone(c));
        }
        let c = Rc::new(VmStmtCache::default());
        v.push((key, Rc::clone(&c)));
        Some(c)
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
        let Ok(meta) = self.table_meta("sqlite_stat1", None) else {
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
        use vm::codegen::trigger::{SQLITE_DeferFKs, SQLITE_ForeignKeys, SQLITE_RecTriggers};
        let mut f = 0;
        if self.recursive_triggers {
            f |= SQLITE_RecTriggers;
        }
        if self.foreign_keys {
            f |= SQLITE_ForeignKeys;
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
        // Virtual-table area: `sqlite_dbpage` is read-only in defensive mode.
        if self.defensive.get() {
            f |= vm::codegen::vtab::SQLITE_DEFENSIVE;
        }
        f
    }

    /// Whether `sql` compiles on the VM (so with the VM enabled it runs there
    /// rather than on the legacy executor). Testing aid for the parity suites.
    #[doc(hidden)]
    pub fn vm_compiles(&self, sql: &str) -> bool {
        crate::sql::parse_one(sql).is_ok_and(|s| {
            self.vm_prepare(&s).is_some() || self.vm_prepare_ddl(&s, sql, false).is_some()
        })
    }

    /// What the VM code generator says about `sql`: `Ok(())` when it
    /// compiles, else its error (`Unsupported(<reason>)` for an unported
    /// branch). Testing / debugging aid.
    #[doc(hidden)]
    pub fn vm_compile_error(&self, sql: &str) -> Result<()> {
        let stmt = crate::sql::parse_one(sql)?;
        if super::vm_route_ddl::is_ddl_kind(&stmt) {
            return self.vm_compile_ddl_raw(&stmt, sql, false).map(|_| ());
        }
        let cookie = self.backend.source().header().schema_cookie;
        let schema = self.vm_with_stats(vm::schema::VmSchema::of(&self.schema, cookie)?);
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
            ..Default::default()
        };
        vm::codegen::sqlite3_prepare_ctx(&stmt, schema, ctx).map(|_| ())
    }

    /// planner package: whether `EXPLAIN QUERY PLAN sql` comes from the VM.
    /// Testing aid for the parity suites.
    #[doc(hidden)]
    pub fn vm_eqp_compiles(&self, sql: &str) -> bool {
        crate::sql::parse_one(sql).is_ok_and(|s| {
            self.vm_explain_query_plan(&s, sql)
                .is_some_and(|r| r.is_ok())
        })
    }

    /// planner package: the VM's `EXPLAIN QUERY PLAN` of `stmt`, when it
    /// compiles there and its plan lines are all ported.
    ///
    /// `Some(Err)`: the statement does not compile (SQLite's `EXPLAIN` of it
    /// fails with the compile error).
    pub(super) fn vm_explain_query_plan(
        &self,
        stmt: &Statement,
        sql: &str,
    ) -> Option<Result<QueryResult>> {
        // DDL (compiled with its context): a program without OP_Explain
        // has no plan lines.
        // (CREATE TABLE … AS SELECT plans its SELECT.)
        if let Statement::CreateTable(ct) = stmt
            && ct.as_select.is_some()
        {
            return self.vm_eqp_ddl(stmt, sql);
        }
        if super::vm_route_ddl::is_ddl_kind(stmt) {
            let prog = self.vm_prepare_ddl(stmt, sql, true)?;
            if prog
                .a_op
                .iter()
                .any(|op| op.opcode == vm::opcodes::OP_Explain)
            {
                return None;
            }
            return Some(Ok(QueryResult {
                columns: ["id", "parent", "notused", "detail"]
                    .iter()
                    .map(|s| String::from(*s))
                    .collect(),
                rows: Vec::new(),
            }));
        }
        if let Err(e) = self.vm_explain_compile(stmt)? {
            return Some(Err(e));
        }
        let cookie = self.backend.source().header().schema_cookie;
        let mut schema = self.vm_with_stats(vm::schema::VmSchema::of(&self.schema, cookie).ok()?);
        let mut a_db = self.vm_a_db()?;
        // The virtual tables of the connection's registered modules.
        if let Some(mods) = self.vm_app_modules() {
            schema = schema.with_app_vtabs(&mods);
            for d in &mut a_db {
                d.schema = d.schema.with_app_vtabs(&mods);
            }
        }
        let plan =
            vm::planner::explain::sqlite3_prepare_eqp_db(stmt, schema, a_db, self.vm_like_case())
                .ok()?;
        Some(Ok(QueryResult {
            columns: ["id", "parent", "notused", "detail"]
                .iter()
                .map(|s| String::from(*s))
                .collect(),
            rows: plan
                .into_iter()
                .map(|(id, parent, notused, detail)| {
                    alloc::vec![
                        Value::Integer(id.into()),
                        Value::Integer(parent.into()),
                        Value::Integer(notused.into()),
                        Value::Text(detail.as_str().into()),
                    ]
                })
                .collect(),
        }))
    }

    /// [`vm_compile`](Self::vm_compile) for an `EXPLAIN`: the legacy
    /// listing does not resolve names, so a "no such table" of a name the
    /// legacy catalogue does not know either is the statement's error.
    fn vm_explain_compile(&self, stmt: &Statement) -> Option<Result<Vdbe>> {
        let saved = self.misc.explain.replace(1);
        let r = self.vm_compile_unrouted(stmt);
        self.misc.explain.set(saved);
        match r? {
            Ok(prog) => Some(Ok(prog)),
            Err(e) => {
                if let crate::error::Error::Error(m) = &e
                    && let Some(name) = m.strip_prefix("no such table: ")
                    && !name.contains('.')
                    && self.table_meta(name, None).is_err()
                {
                    return Some(Err(e));
                }
                self.vm_route_error(e)
            }
        }
    }

    /// The VM's `EXPLAIN` listing of `stmt`, when it compiles; `Some(Err)`
    /// when it fails to (SQLite's `EXPLAIN` then fails with that error).
    pub(super) fn vm_explain(&self, stmt: &Statement) -> Option<Result<QueryResult>> {
        // (DDL is compiled with its context by `vm_explain_ddl`.)
        if super::vm_route_ddl::is_ddl_kind(stmt) {
            return None;
        }
        let prog = match self.vm_explain_compile(stmt)? {
            Ok(prog) => prog,
            Err(e) => return Some(Err(e)),
        };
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
        Some(Ok(QueryResult {
            columns: ["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"]
                .iter()
                .map(|s| String::from(*s))
                .collect(),
            rows,
        }))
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

    /// Run a SELECT on the VM, if enabled and compilable.
    pub(super) fn vm_query(
        &self,
        sql: &str,
        sel: &Select,
        params: &Params,
    ) -> Option<Result<QueryResult>> {
        if !self.use_vm() {
            vm::census::decline("VM disabled on the connection");
            return None;
        }
        let prog = match self.vm_prepare_cached(
            |s| matches!(s, Statement::Select(c) if c == sel),
            || Statement::Select(sel.clone()),
        )? {
            Ok(prog) => prog,
            Err(e) => return Some(Err(e)),
        };
        let cache = self.vm_stmt_cache();
        let r = self.vm_run_select(&prog, params, cache.as_deref())?;
        if r.is_ok()
            && sql.len() <= VmStmtCache::MAX_TEXT
            && !self.auth_ignored.get()
            && let Some(cache) = self.vm_stmt_cache()
        {
            cache.insert_text(sql, self.vm_text_key(), &prog);
        }
        Some(r)
    }

    /// The fast path of [`query`](Self::query) for a `SELECT` text whose VM
    /// program is already prepared (an `sqlite3_stmt` re-run after
    /// `sqlite3_reset`): no parse, no statement lookup. Takes and releases
    /// the same locks as the general path. `None` means "use the general
    /// path" (nothing has run).
    pub(super) fn vm_query_fast(&self, sql: &str, params: &Params) -> Option<Result<QueryResult>> {
        // Every `query` prepares its statement, which consults the
        // authorizer: with one, the general path runs.
        if !self.use_vm()
            || self.shared_cache.is_some()
            || !self.vm_possible()
            || self.authorizer.borrow().is_some()
        {
            return None;
        }
        let cache = self.vm_stmt_cache()?;
        let prog = cache.lookup_text(sql, self.vm_text_key())?;
        let took_transient = if !self.in_tx
            && self.open_savepoints == 0
            && let Backend::Write(w) = &self.backend
        {
            match self.with_busy_retry(|| w.begin_autocommit_read()) {
                Ok(t) => t,
                Err(e) => return Some(Err(e)),
            }
        } else {
            false
        };
        let release = || {
            if took_transient && let Backend::Write(w) = &self.backend {
                w.end_autocommit_read();
            }
        };
        self.revalidate_read_caches();
        if let Err(e) = self.ensure_read_txn_lock() {
            release();
            return Some(Err(e));
        }
        // A foreign schema change since the program was cached: start over.
        if !self.vm_sync_schema() || !self.vm_stmt_cache().is_some_and(|c| Rc::ptr_eq(&c, &cache)) {
            release();
            return None;
        }
        let r = self.vm_run_select(&prog, params, Some(&cache));
        release();
        r
    }

    /// What, besides the text, decides whether a statement parses and passes
    /// its pre-execution checks: the parse limits and the CTE limit.
    fn vm_text_key(&self) -> TextKey {
        (self.parse_limits(), self.limit_value(crate::limits::CTES))
    }

    /// Run a prepared `SELECT` program to completion. `None` on
    /// `SQLITE_SCHEMA` (nothing ran; the catalog has been reloaded).
    fn vm_run_select(
        &self,
        prog: &Vdbe,
        params: &Params,
        cache: Option<&VmStmtCache>,
    ) -> Option<Result<QueryResult>> {
        vm::census::compiled();
        let mut bound = Vec::new();
        let vars = Self::vm_bind_ref(prog, params, &mut bound);
        let pager = match &self.backend {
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
        let mut exec = match cache {
            Some(c) => c.exec(prog),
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
            c.recycle(exec);
        }
        if let Err(e) = &r
            && is_schema_changed(e)
        {
            // `SQLITE_SCHEMA` before the program did anything: reload the
            // catalog and let the legacy engine run this execution; the next
            // one recompiles against the new schema.
            self.vm_sync_schema();
            vm::census::decline("SQLITE_SCHEMA at run time: rerun on legacy");
            return None;
        }
        Some(r.map(|()| QueryResult {
            columns: prog.a_col_name.clone(),
            rows,
        }))
    }

    /// Whether an INSERT / UPDATE / DELETE whose table is in a TEMP or
    /// attached database is first tried on the VM in place (schema-shapes
    /// area). The VM declining it falls back to the swapped legacy path.
    pub(super) fn vm_dml_in_place(&self, stmt: &Statement) -> bool {
        self.use_vm()
            && self.vm_possible()
            && matches!(self.backend, Backend::Write(_))
            && self.session.borrow().is_none()
            && match stmt {
                Statement::Insert(_) => true,
                Statement::Update(u) => u.returning.is_empty(),
                Statement::Delete(d) => d.returning.is_empty(),
                _ => false,
            }
    }

    /// Run an INSERT / UPDATE / DELETE on the VM, if enabled and compilable.
    /// Returns the number of changed rows.
    pub(super) fn vm_dml(
        &mut self,
        stmt: &Statement,
        sql: Option<&str>,
        params: &Params,
    ) -> Option<Result<usize>> {
        if !self.use_vm() {
            vm::census::decline("VM disabled on the connection");
            return None;
        }
        // UPDATE OR <conflict>: OR FAIL / OR ROLLBACK are honoured through
        // the halting OP_Halt's P2 below (update/delete package); RETURNING
        // rows are collected from the program's OP_ResultRow below.
        if !matches!(
            stmt,
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
        ) {
            return None;
        }
        if !matches!(self.backend, Backend::Write(_)) {
            vm::census::decline("router: DML on a read-only backend");
            return None;
        }
        let prog = match self.vm_prepare_cached(|s| s == stmt, || stmt.clone())? {
            Ok(prog) => prog,
            Err(e) => return Some(Err(e)),
        };
        let cache = self.vm_stmt_cache();
        let r = self.vm_dml_run(&prog, params, cache)?;
        // A top-level DML statement on `main` that ran on the VM: let the
        // next execution of the same text skip parsing (`vm_dml_fast`).
        if r.is_ok()
            && let Some(sql) = sql
            && sql.len() <= VmStmtCache::MAX_TEXT
            && self.exec_depth.get() == 1
            && !self.vm_unswapped.get()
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
            && let Some(cache) = self.vm_stmt_cache()
        {
            cache.insert_dml_text(sql, self.vm_text_key(), &prog);
        }
        Some(r)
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
    pub(super) fn vm_dml_fast(&mut self, sql: &str, params: &Params) -> Option<Result<usize>> {
        if self.exec_depth.get() != 1
            || !self.use_vm()
            || self.shared_cache.is_some()
            || !self.vm_possible()
            || self.has_authorizer()
            || self.auth_prepared.borrow().is_some()
            || self.defensive.get()
            || self.query_only
            || self.vm_unswapped.get()
            || self.session.borrow().is_some()
            || !matches!(self.backend, Backend::Write(_))
        {
            return None;
        }
        let cache = self.vm_stmt_cache()?;
        let prog = cache.lookup_dml_text(sql, self.vm_text_key())?;
        // `run_authorizer` without an authorizer.
        self.auth_noop.set(false);
        self.auth_ignored.set(false);
        // `execute_parsed_stmt`: the statement-boundary checks.
        self.revalidate_read_caches();
        if let Err(e) = self.check_schema_cookie_mut() {
            return Some(Err(e));
        }
        // The catalog (and with it the program cache) is replaced only when
        // the schema cookie moves.
        let sig = |c: &Self| (c.backend.source().header().schema_cookie, c.schema.cookie());
        let sig0 = sig(self);
        let current = |c: &Self| sig(c) == sig0;
        if !current(self) {
            return None;
        }
        let prev_write = self.write_target.replace(super::DbRef::Main);
        // `exec_parsed`: the write lock, then the cookie check again.
        let r = (|| {
            self.backend.writer()?.begin_write()?;
            self.check_schema_cookie_mut()
        })();
        if let Err(e) = r {
            self.write_target.set(prev_write);
            return Some(Err(e));
        }
        if !current(self) {
            self.write_target.set(prev_write);
            return None;
        }
        self.stmt_keep_partial.set(false);
        self.stmt_rollback_tx.set(false);
        let r = self.run_dml_atomic_with(
            |c| c.vm_dml_run(&prog, params, Some(cache)),
            |c| {
                // `SQLITE_SCHEMA` before the program did anything: the
                // legacy engine runs this execution, as on the general path.
                let stmt = c.parse_cached(sql)?;
                c.run_dml_legacy(&stmt, params)
            },
        );
        self.write_target.set(prev_write);
        Some(r)
    }

    /// Run a prepared INSERT / UPDATE / DELETE program (the part of
    /// [`vm_dml`](Self::vm_dml) after the program is known). `None` when the
    /// legacy engine must run the statement instead (nothing ran).
    fn vm_dml_run(
        &mut self,
        prog: &Rc<Vdbe>,
        params: &Params,
        cache: Option<Rc<VmStmtCache>>,
    ) -> Option<Result<usize>> {
        let prog = Rc::clone(prog);
        self.stmt_keep_partial.set(false);
        self.stmt_rollback_tx.set(false);
        if !prog.uses_stmt_journal {
            self.skip_stmt_savepoint();
        }
        vm::census::compiled();
        let stmt_journal = prog.uses_stmt_journal;
        if matches!(self.backend, Backend::Write(_))
            && let Err(e) = self.vm_vtab_stmt_begin(stmt_journal)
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
            autocommit: self.is_autocommit(),
            conn_udfs: Some(&udfs),
            misc: Some(&self.misc),
            ddl_calls: None,
            aggregates: Some(&self.aggregates),
        };
        if !matches!(self.backend, Backend::Write(_)) {
            return None;
        }
        let mut exec = match &cache {
            Some(c) => c.exec(&prog),
            None => VdbeExec::new(&prog),
        };
        // Triggers/FK area: deferred keys are checked at the end of an
        // autocommit statement (COMMIT re-checks them otherwise).
        exec.prog.autocommit = !self.in_tx && self.open_savepoints == 0;
        exec.prog.defer_fks = self.defer_foreign_keys.get() && !exec.prog.autocommit;
        if self.session.borrow().is_some() {
            exec.hook.pre_update = Some(Vec::new());
        }
        let mut ret_rows: Vec<Vec<Value>> = Vec::new();
        let r = loop {
            let step = {
                let Backend::Write(w) = &mut self.backend else {
                    unreachable!("write backend")
                };
                let mut env = VdbeEnv {
                    main: PagerRef::Write(w.as_mut()),
                    vars,
                    last_insert_rowid: last,
                    func_host: Some(&host),
                    row_changes: record.then_some(&mut changes),
                    aux: super::vm_route_ddl::vm_aux_write(&mut self.temp_db, &mut self.attached),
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
                }
                Ok(StepResult::Done) => break Ok(exec.n_change as usize),
                Err(e) => {
                    // OP_Halt's P2 (`OE_*`) picks the statement-failure policy.
                    match exec.error_action {
                        vm::schema::OE_FAIL => self.stmt_keep_partial.set(true),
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
            .set(self.total_changes.get() + exec.prog.n_sub_change);
        self.vm_vtab_stmt_end(stmt_journal, r.is_ok());
        let pre_updates = exec.hook.pre_update.take();
        match &cache {
            Some(c) => c.recycle(exec),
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
            // catalog and let the legacy engine run this execution; the next
            // one recompiles against the new schema.
            self.vm_sync_schema();
            vm::census::decline("SQLITE_SCHEMA at run time: rerun on legacy");
            return None;
        }
        // RETURNING rows are only kept when the statement succeeded.
        if r.is_ok() && !ret_rows.is_empty() {
            self.returning_rows.borrow_mut().extend(ret_rows);
        }
        Some(r)
    }

    /// Deliver the VM's pre-update hook calls to the session recorder
    /// (`sessionPreupdateHook`): the old and new rows are decoded as the
    /// legacy engine decodes a stored row (defaults for columns added
    /// later, the INTEGER PRIMARY KEY from the rowid, generated columns),
    /// and a call made from a trigger or foreign-key action program
    /// (`sqlite3_preupdate_depth() > 0`) is an indirect change.
    pub(super) fn vm_session_record(&self, calls: Vec<vm::vdbe::exec_hook::PreUpdate>) {
        use crate::session::ChangeOp;
        let encoding = self.backend.source().header().text_encoding;
        for c in calls {
            let Ok(meta) = self.table_meta(&c.tab.name, None) else {
                continue;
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
                &c.tab.name,
                &meta,
                op,
                c.key1,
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
            (h.schema_cookie, h.change_counter, src.page_count(), dirty)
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
        if !self.use_vm() || self.shared_cache.is_some() || !self.vm_possible() {
            return None;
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
            if self.has_authorizer() {
                let stmt = Statement::Select(sel.clone());
                self.auth_noop.set(false);
                match self.vm_authorize(&stmt, sql)? {
                    Ok(()) => *self.auth_prepared.borrow_mut() = Some(String::from(sql)),
                    Err(e) => return Some(Err(e)),
                }
            }
            Some(sel)
        };
        let took_transient = if !self.in_tx
            && self.open_savepoints == 0
            && let Backend::Write(w) = &self.backend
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
        };
        self.revalidate_read_caches();
        if let Err(e) = self.ensure_read_txn_lock() {
            self.vm_stream_end(&mut stream);
            return Some(Err(e));
        }
        let cache = if self.vm_sync_schema() {
            self.vm_stmt_cache()
        } else {
            None
        };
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
                .and_then(Result::ok),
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
        let pager: &dyn crate::pager::PageSource = match &self.backend {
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
            && let Backend::Write(w) = &self.backend
        {
            w.end_autocommit_read();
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
        Some(v) => Some(super::eval::to_text(v)),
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
        Some(v) if !super::eval::to_text(v).eq_ignore_ascii_case(&z_type) => Value::Integer(1),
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

impl super::eval::Subqueries for DmlFuncHost<'_> {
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
    fn scalar(&self, _: &Select, _: &super::eval::EvalCtx) -> Result<Value> {
        Err(crate::error::Error::Unsupported(
            "vm: subquery in a function",
        ))
    }
    fn column(&self, _: &Select, _: &super::eval::EvalCtx) -> Result<Vec<Value>> {
        Err(crate::error::Error::Unsupported(
            "vm: subquery in a function",
        ))
    }
    fn column_affinity(&self, _: &Select) -> Option<super::eval::Affinity> {
        None
    }
    fn row_column_affinities(&self, _: &Select) -> Vec<Option<super::eval::Affinity>> {
        Vec::new()
    }
    fn rows(&self, _: &Select, _: &super::eval::EvalCtx) -> Result<Vec<Vec<Value>>> {
        Err(crate::error::Error::Unsupported(
            "vm: subquery in a function",
        ))
    }
    fn exists(&self, _: &Select, _: &super::eval::EvalCtx) -> Result<bool> {
        Err(crate::error::Error::Unsupported(
            "vm: subquery in a function",
        ))
    }
    fn resolve_outer(&self, _: Option<&str>, _: &str) -> Option<Value> {
        None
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
    fn table_lock(&self, table: &str, write: bool) -> Result<()> {
        match self.shared_cache {
            Some(m) => m.lock_table(table, write, self.read_uncommitted, self.autocommit),
            None => Ok(()),
        }
    }
}
