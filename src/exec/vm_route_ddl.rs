//! Routing of transaction control and schema-changing statements to the VM
//! (DDL area; see `crate::vm::codegen::ddl`).
//!
//! * Transaction control (`BEGIN`, `COMMIT`, `SAVEPOINT`, …) runs its program
//!   first ([`Connection::vm_route_txn`]): `OP_AutoCommit` / `OP_Savepoint`
//!   validate against the connection's transaction state, then the
//!   connection applies the change (the part `sqlite3VdbeHalt` does in C).
//! * `CREATE …` / `DROP …` / `VACUUM` run entirely on the VM
//!   ([`Connection::vm_route_ddl`]) inside a statement savepoint, and the
//!   catalog is reloaded from `sqlite_schema` afterwards (`OP_ParseSchema`).
//!
//! The `CREATE` statements store a slice of their own text in
//! `sqlite_schema.sql`, so these entry points take the statement's SQL.

use super::{Backend, Connection, Params, QueryResult};
use crate::error::{Error, Result};
use crate::schema::Schema;
use crate::sql::ast::{Expr, Pragma, Statement};
use crate::sql::token::Token;
use crate::value::{Text, Value};
use crate::vm;
use crate::vm::codegen::ddl::DdlParse;
use crate::vm::codegen::pragma::{PragmaConn, PragmaEffect, db_flags};
use crate::vm::vdbe::Vdbe;
use crate::vm::vdbe::exec::{PagerRef, StepResult, VdbeEnv, VdbeExec};
use crate::vm::vdbe::exec_ddl::{DdlRequest, JournalDb};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// The text of the (first) statement in `sql`, from its first token to the
/// end of its last token, without the terminating `;`. With `explain`, a
/// leading `EXPLAIN` keyword is skipped.
fn statement_text(sql: &str, explain: bool) -> String {
    let Ok(toks) = crate::sql::token::tokenize(sql) else {
        return String::from(sql.trim());
    };
    let mut toks = toks.iter().peekable();
    while toks.next_if(|t| t.token == Token::Semicolon).is_some() {}
    if explain {
        let _ = toks.next_if(|t| sql[t.start..t.end].eq_ignore_ascii_case("explain"));
        // EXPLAIN QUERY PLAN
        let mut ahead = toks.clone();
        if ahead
            .next()
            .is_some_and(|t| sql[t.start..t.end].eq_ignore_ascii_case("query"))
            && ahead
                .next()
                .is_some_and(|t| sql[t.start..t.end].eq_ignore_ascii_case("plan"))
        {
            toks = ahead;
        }
    }
    let Some(first) = toks.next() else {
        return String::new();
    };
    let word =
        |t: &crate::sql::token::Spanned, w: &str| sql[t.start..t.end].eq_ignore_ascii_case(w);
    // A CREATE [TEMP] TRIGGER ends with the END closing its BEGIN (a CASE
    // inside the body has its own END); everything else just before the
    // first `;` (trailing comments included: ALTER TABLE ADD COLUMN keeps
    // them), less trailing white space.
    let mut is_trigger = false;
    let mut depth = 0usize;
    let mut end = sql.len();
    for (n, t) in toks.enumerate() {
        if n < 2 && word(t, "trigger") && word(first, "create") {
            is_trigger = true;
        }
        if is_trigger {
            if word(t, "begin") || word(t, "case") {
                depth += 1;
            } else if word(t, "end") && depth > 0 {
                depth -= 1;
                if depth == 0 {
                    end = t.end;
                    break;
                }
            }
        } else if t.token == Token::Semicolon {
            end = t.start;
            break;
        }
    }
    String::from(sql[first.start..end].trim_end())
}

/// Statement kinds this module routes (everything but queries and DML).
pub(super) fn is_ddl_kind(stmt: &Statement) -> bool {
    !matches!(
        stmt,
        Statement::Select(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Explain { .. }
    )
}

/// The statements of this module the VM compiles while a TEMP or attached
/// database exists (schema-shapes area).
fn multi_db_ported(stmt: &Statement) -> bool {
    // Every pragma addresses its databases by `iDb` (`foreign_key_check`
    // only knows main's tables).
    if let Statement::Pragma(p) = stmt {
        return !p.name.eq_ignore_ascii_case("foreign_key_check");
    }
    matches!(
        stmt,
        Statement::Begin(_)
            | Statement::Commit
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::Release(_)
            | Statement::RollbackTo(_)
            | Statement::Attach { .. }
            | Statement::Detach(_)
    )
}

/// The DDL whose compilers address every database by its `iDb`.
fn multi_db_ddl(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Analyze(_)
            | Statement::Reindex { .. }
            | Statement::Vacuum { .. }
            | Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::CreateView(_)
            | Statement::CreateTrigger(_)
            | Statement::CreateVirtualTable(_)
            | Statement::Drop(_)
            | Statement::Alter(_)
    )
}

impl Connection {
    /// Whether `stmt` is DDL on the main database that the VM compiles while
    /// attached databases exist: its names are qualified `main` or bare and
    /// the TEMP schema is empty (a TEMP object could shadow a bare name, and
    /// TEMP triggers / views follow a main table's DROP and ALTER).
    fn vm_main_ddl_beside_aux(&self, stmt: &Statement) -> bool {
        let main = |s: &Option<String>| s.as_deref().is_none_or(|s| s.eq_ignore_ascii_case("main"));
        let ok = match stmt {
            Statement::CreateTable(s) => main(&s.schema),
            Statement::CreateIndex(s) => main(&s.schema),
            Statement::CreateView(s) => main(&s.schema),
            Statement::CreateTrigger(s) => main(&s.schema),
            Statement::CreateVirtualTable(s) => main(&s.schema),
            Statement::Drop(s) => main(&s.schema),
            Statement::Alter(s) => main(&s.schema),
            _ => false,
        };
        ok && self
            .temp_db
            .as_ref()
            .is_none_or(|t| t.schema.objects().is_empty())
    }
}

/// `db->aDb[1..]` as the VM's run-time databases (schema-shapes area):
/// TEMP (`None` until created) then the attached databases, each writable
/// when its backend is.
pub(super) fn vm_aux_write<'a>(
    temp: &'a mut Option<super::AttachedDb>,
    attached: &'a mut [super::AttachedDb],
) -> Vec<Option<PagerRef<'a>>> {
    if temp.is_none() && attached.is_empty() {
        return Vec::new();
    }
    let pager = |b: &'a mut Backend| match b {
        Backend::Write(w) => PagerRef::Write(w.as_mut()),
        Backend::Read(r) => PagerRef::Read(&**r),
    };
    core::iter::once(temp.as_mut().map(|d| pager(&mut d.backend)))
        .chain(attached.iter_mut().map(|d| Some(pager(&mut d.backend))))
        .collect()
}

impl Connection {
    /// Whether a TEMP or attached database exists (their programs are not
    /// kept in the statement cache: it is keyed by the main catalog only).
    /// Re-read the catalogs of the TEMP and attached databases after a
    /// program that may have changed them (`OP_ParseSchema`).
    fn vm_reload_aux_schemas(&mut self) -> Result<()> {
        if let Some(t) = &mut self.temp_db {
            t.schema = Schema::read(t.backend.source())?;
        }
        for d in &mut self.attached {
            d.schema = Schema::read(d.backend.source())?;
        }
        Ok(())
    }

    /// Whether DDL whose object is in a TEMP or attached database is first
    /// tried on the VM in place (the VM declining it falls back to the
    /// swapped legacy path).
    pub(super) fn vm_ddl_in_place(&self, stmt: &Statement) -> bool {
        self.use_vm()
            && matches!(self.backend, Backend::Write(_))
            && matches!(
                stmt,
                Statement::CreateTable(_)
                    | Statement::CreateIndex(_)
                    | Statement::CreateView(_)
                    | Statement::CreateTrigger(_)
                    | Statement::CreateVirtualTable(_)
                    | Statement::Drop(_)
                    | Statement::Alter(_)
            )
    }

    pub(super) fn vm_has_aux_dbs(&self) -> bool {
        self.temp_db.is_some() || !self.attached.is_empty()
    }

    /// `db->aDb[1..]` read-only (a query's run-time databases).
    pub(super) fn vm_aux_read(&self) -> Vec<Option<PagerRef<'_>>> {
        if !self.vm_has_aux_dbs() {
            return Vec::new();
        }
        core::iter::once(
            self.temp_db
                .as_ref()
                .map(|d| PagerRef::Read(d.backend.source())),
        )
        .chain(
            self.attached
                .iter()
                .map(|d| Some(PagerRef::Read(d.backend.source()))),
        )
        .collect()
    }

    /// `db->aDb[1..]` for the code generator: the schema of TEMP (empty
    /// until created) and of each attached database, with their schema
    /// cookies and their `sqlite_stat1` statistics (`sqlite3AnalysisLoad`).
    /// `None` when one cannot be modelled.
    pub(super) fn vm_a_db(&self) -> Option<Vec<vm::codegen::VmDb>> {
        if !self.vm_has_aux_dbs() {
            return Some(Vec::new());
        }
        let of = |d: &super::AttachedDb, i_db: i32| {
            let cookie = d.backend.source().header().schema_cookie;
            let s = vm::schema::VmSchema::of_db(&d.schema, cookie, i_db).ok()?;
            let s = self.vm_stamp_generation(s, &d.name);
            if !s.has_stat {
                return Some(s);
            }
            let rows = vm_stat1_rows_of(d)?;
            Some(Rc::new(s.with_stat1(&rows)))
        };
        let mut out = Vec::with_capacity(1 + self.attached.len());
        out.push(vm::codegen::VmDb {
            z_db_s_name: String::from("temp"),
            schema: match &self.temp_db {
                Some(d) => of(d, 1)?,
                None => vm::schema::VmSchema::empty(1),
            },
            readonly: false,
        });
        for (i, d) in self.attached.iter().enumerate() {
            out.push(vm::codegen::VmDb {
                z_db_s_name: d.name.clone(),
                schema: of(d, i as i32 + 2)?,
                readonly: !matches!(d.backend, Backend::Write(_)),
            });
        }
        Some(out)
    }

    /// The schema generations after a program that reloaded a schema
    /// (`OP_ParseSchema` without a WHERE clause: `sqlite3SchemaClear`)
    /// failed: those reloads stand, and in autocommit mode the rollback
    /// (`sqlite3RollbackAll` with `DBFLAG_SchemaChange`) resets every
    /// schema of the connection once more.
    fn vm_failed_schema_change(&self, prog: &Vdbe, auto_commit: bool) {
        let name = |i: i32| match i {
            0 => Some(String::from("main")),
            1 => Some(String::from("temp")),
            i => self.attached.get(i as usize - 2).map(|d| d.name.clone()),
        };
        for op in &prog.a_op {
            if op.opcode == vm::opcodes::OP_ParseSchema
                && matches!(op.p4, vm::vdbe::P4::NotUsed)
                && let Some(z) = name(op.p1)
            {
                self.vm_bump_generation(&z, false);
            }
        }
        if auto_commit {
            self.vm_bump_generation("main", false);
            self.vm_bump_generation("temp", false);
            for d in &self.attached {
                self.vm_bump_generation(&d.name, false);
            }
        }
    }

    /// The journal mode `OP_JournalMode` reports (the legacy getter's
    /// answer).
    fn vm_journal_mode(&self) -> &'static str {
        self.vm_journal_dbs()
            .first()
            .copied()
            .flatten()
            .map_or("delete", |j| j.mode)
    }

    /// Compile `stmt` (whose text is `sql`) with the VM code generator,
    /// passing the DDL context: `None` when the VM cannot take it.
    pub(super) fn vm_prepare_ddl(
        &self,
        stmt: &Statement,
        sql: &str,
        explain: bool,
    ) -> Option<Vdbe> {
        self.vm_compile_ddl(stmt, sql, explain).and_then(Result::ok)
    }

    /// [`vm_prepare_ddl`](Self::vm_prepare_ddl) with `vm_compile`'s error
    /// routing: `None` for an unported branch (`Unsupported`), so the legacy
    /// engine runs the statement; `Some(Err(e))` for a real SQL error the
    /// code generator raised, which is SQLite's answer for the statement.
    pub(super) fn vm_compile_ddl(
        &self,
        stmt: &Statement,
        sql: &str,
        explain: bool,
    ) -> Option<Result<Vdbe>> {
        match self.vm_compile_ddl_raw(stmt, sql, explain) {
            Ok(prog) => {
                vm::census::compiled();
                Some(Ok(prog))
            }
            // (The router preconditions record no reason of their own.)
            Err(Error::Unsupported(m)) if m.starts_with("router-silent:") => None,
            Err(Error::Unsupported(m)) => {
                vm::census::decline(m);
                None
            }
            Err(e) => Some(Err(e)),
        }
    }

    /// [`vm_compile_ddl`](Self::vm_compile_ddl) with the reason of a
    /// decline (`Unsupported`), and no census.
    pub(super) fn vm_compile_ddl_raw(
        &self,
        stmt: &Statement,
        sql: &str,
        explain: bool,
    ) -> Result<Vdbe> {
        let prog = self.vm_compile_ddl_ctx(stmt, sql, explain, false)?;
        if self.vm_stale_reset(&prog) {
            return self.vm_compile_ddl_ctx(stmt, sql, explain, false);
        }
        Ok(prog)
    }

    /// The plan lines of `EXPLAIN QUERY PLAN <stmt>` (a DDL statement whose
    /// program plans a query: CREATE TABLE … AS SELECT), from the
    /// `OP_Explain`s of its program compiled with `pParse->explain == 2`.
    pub(super) fn vm_eqp_ddl(&self, stmt: &Statement, sql: &str) -> Option<Result<QueryResult>> {
        let prog = match self.vm_compile_ddl_ctx(stmt, sql, true, true) {
            Ok(prog) => prog,
            Err(Error::Unsupported(_)) => return None,
            Err(e) => return Some(Err(e)),
        };
        vm::census::compiled();
        let rows = prog
            .a_op
            .iter()
            .filter(|op| op.opcode == vm::opcodes::OP_Explain)
            .map(|op| {
                let z = match &op.p4 {
                    vm::vdbe::P4::Dynamic(b) => String::from_utf8_lossy(b).into_owned(),
                    _ => String::new(),
                };
                alloc::vec![
                    Value::Integer(op.p1.into()),
                    Value::Integer(op.p2.into()),
                    Value::Integer(op.p3.into()),
                    Value::Text(z.as_str().into()),
                ]
            })
            .collect();
        Some(Ok(QueryResult {
            columns: ["id", "parent", "notused", "detail"]
                .iter()
                .map(|s| String::from(*s))
                .collect(),
            rows,
        }))
    }

    /// [`vm_compile_ddl_raw`](Self::vm_compile_ddl_raw); `eqp`: compile for
    /// `EXPLAIN QUERY PLAN` (`pParse->explain == 2`).
    fn vm_compile_ddl_ctx(
        &self,
        stmt: &Statement,
        sql: &str,
        explain: bool,
        eqp: bool,
    ) -> Result<Vdbe> {
        let silent = || Error::Unsupported("router-silent: precondition");
        // (See `vm_possible`.)
        if self.swap_active.get().is_some() {
            return Err(silent());
        }
        let a_db = self.vm_a_db().ok_or_else(silent)?;
        if !a_db.is_empty()
            && !multi_db_ported(stmt)
            && !multi_db_ddl(stmt)
            && !self.vm_main_ddl_beside_aux(stmt)
        {
            return Err(silent());
        }
        let cookie = self.backend.source().header().schema_cookie;
        let mut schema = vm::schema::VmSchema::of(&self.schema, cookie).map_err(|_| silent())?;
        schema = self.vm_stamp_generation(schema, "main");
        // The statistics, for the nested statements that plan a WHERE.
        if schema.has_stat {
            for rows in self.vm_stat1_loaded().iter() {
                schema = Rc::new(schema.with_stat1(rows));
            }
        }
        // A pragma whose program carries a value of the connection: read it
        // (sqlite3Pragma reads `db` at compile time).
        let pragma_rows = match stmt {
            Statement::Pragma(pr)
                if vm::codegen::pragma::pragma_reads_connection(&pr.name, pr.value.is_some()) =>
            {
                let bare = Pragma {
                    schema: None,
                    name: pr.name.clone(),
                    value: None,
                };
                Some(self.run_pragma(&bare).map_err(|_| silent())?.rows)
            }
            _ => None,
        };
        // ANALYZE reads `db->nAnalysisLimit`.
        let analysis_limit = if let Statement::Analyze(_) = stmt {
            let q = Pragma {
                schema: None,
                name: String::from("analysis_limit"),
                value: None,
            };
            match self
                .run_pragma(&q)
                .map_err(|_| silent())?
                .rows
                .first()
                .and_then(|r| r.first())
            {
                Some(Value::Integer(n)) => i32::try_from(*n).map_err(|_| silent())?,
                _ => return Err(silent()),
            }
        } else {
            0
        };
        let ctx = DdlParse {
            pragma_rows,
            analysis_limit,
            z_sql: Some(statement_text(sql, explain)),
            main_readonly: !matches!(self.backend, Backend::Write(_)),
            objects: self.schema.objects().to_vec(),
            auto_vacuum: self.backend.source().header().largest_root_page != 0,
            aux_objects: core::iter::once(
                self.temp_db
                    .as_ref()
                    .map_or_else(Vec::new, |d| d.schema.objects().to_vec()),
            )
            .chain(self.attached.iter().map(|d| d.schema.objects().to_vec()))
            .collect(),
            temp_open: self.temp_db.is_some(),
            pragma_conn: matches!(stmt, Statement::Pragma(_)).then(|| self.vm_pragma_conn()),
            tbl_hash_order: self.vm_tbl_hash_order(),
            column_limit: self.limit_value(crate::limits::COLUMN),
            trigger_steps_limit: self.limit_value(crate::limits::TRIGGER_STEPS),
            eqp,
            ..DdlParse::default()
        };
        let ctx = vm::codegen::PrepareCtx {
            ignore_checks: self.ignore_check_constraints,
            db_flags: self.vm_db_flags(),
            ddl: ctx,
            sharable: self.shared_cache.is_some(),
            pre_update_hook: self.session.borrow().is_some(),
            a_db,
            auth: self.vm_auth_replay(),
            app_funcs: self.functions.keys().cloned().collect(),
            explain: 0,
            conn_ext: Some(Rc::clone(&self.misc.ext)),
            like_case: self.vm_like_case(),
            app_modules: self.vm_app_modules(),
            app_aggs: self.aggregates.keys().cloned().collect(),
        };
        vm::codegen::sqlite3_prepare_ctx(stmt, Rc::clone(&schema), ctx)
    }

    /// The VM's `EXPLAIN` listing of a non-query, non-DML statement, when it
    /// compiles (`sql` is the text of the whole `EXPLAIN …`); the error of
    /// one that fails to compile (`EXPLAIN` prepares the statement).
    pub(super) fn vm_explain_ddl(
        &self,
        stmt: &Statement,
        sql: &str,
    ) -> Option<Result<QueryResult>> {
        if !is_ddl_kind(stmt) {
            return None;
        }
        let prog = match self.vm_compile_ddl(stmt, sql, true)? {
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

    /// Run `prog` to completion on the main database, with the DDL area's
    /// inputs set from the connection. Returns the program's DDL outputs.
    fn vm_run_ddl_program(&mut self, prog: &Vdbe) -> Result<vm::vdbe::exec_ddl::DdlExec> {
        let stmt_journal = prog.uses_stmt_journal && matches!(self.backend, Backend::Write(_));
        self.vm_vtab_stmt_begin(stmt_journal)?;
        let auto_commit = !self.in_tx && self.open_savepoints == 0;
        let journal_dbs = self.vm_journal_dbs();
        // The `db->flags` the ALTER TABLE functions read. graphitesql keeps
        // `legacy_alter_table` and `writable_schema` off.
        let rename_flags = vm::rename::RenameFlags {
            legacy_alter: false,
            foreign_keys: self.foreign_keys,
            writable_schema: false,
            dqs_dml: self.dqs_dml(),
            dqs_ddl: self.dqs_ddl(),
        };
        let vars: [Value; 0] = [];
        let last = &self.last_insert_rowid;
        let calls = super::vm_route::DdlHostCalls::default();
        // SQL functions and `OP_TableLock` (shared cache) reach the
        // connection through a field-wise view, as for DML.
        let host = super::vm_route::DmlFuncHost {
            last_insert_rowid: last,
            changes: &self.changes,
            total_changes: &self.total_changes,
            rng_state: &self.rng_state,
            case_sensitive_like: self.case_sensitive_like,
            functions: &self.functions,
            shared_cache: self.shared_cache.as_ref(),
            read_uncommitted: self.read_uncommitted.get(),
            autocommit: self.is_autocommit(),
            conn_udfs: None,
            misc: Some(&self.misc),
            ddl_calls: Some(&calls),
            aggregates: Some(&self.aggregates),
        };
        let mut exec = VdbeExec::new(prog);
        exec.ddl.auto_commit = auto_commit;
        exec.ddl.rename_flags = rename_flags;
        exec.ddl.journal_dbs = journal_dbs;
        // A recording session sees the rows the program changes through
        // the pre-update hook (`sqlite_stat1` maintenance, for instance).
        if self.session.borrow().is_some() {
            exec.hook.pre_update = Some(alloc::vec::Vec::new());
        }
        // `execute_pragma`: the result rows are kept.
        let capture = self.vm_pragma.borrow().captured.is_some();
        let mut rows = Vec::new();
        let r = loop {
            let step = {
                let main = match &mut self.backend {
                    Backend::Write(w) => PagerRef::Write(w.as_mut()),
                    Backend::Read(r) => PagerRef::Read(&**r),
                };
                let mut env = VdbeEnv {
                    main,
                    vars: &vars,
                    last_insert_rowid: last,
                    func_host: Some(&host),
                    row_changes: None,
                    aux: vm_aux_write(&mut self.temp_db, &mut self.attached),
                };
                exec.step(&mut env)
            };
            // A statement the program prepares (pragma_quick_check,
            // sqlite_check_type): it sees the schema the program's
            // OP_ParseSchema reloaded, so the catalogs are re-read from the
            // pagers first; then the program resumes.
            if let Err(Error::Unsupported(m)) = &step
                && *m == vm::vdbe::exec::UDF_SUSPEND
                && let Some(call) = calls.call.borrow_mut().take()
            {
                let mut reload = Schema::read(self.backend.source()).map(|s| self.schema = s);
                if let Some(t) = &mut self.temp_db {
                    reload = reload
                        .and_then(|()| Schema::read(t.backend.source()).map(|s| t.schema = s));
                }
                for d in &mut self.attached {
                    reload = reload
                        .and_then(|()| Schema::read(d.backend.source()).map(|s| d.schema = s));
                }
                let r = reload.and_then(|()| match call {
                    super::vm_route::DdlHostCall::Pragma { schema, name, arg } => {
                        // pragmaVtabFilter's `PRAGMA [%Q.]name[=%Q]` (a
                        // numeric argument spliced as is).
                        let mut z = String::from("PRAGMA ");
                        if let Some(db) = schema {
                            z.push_str(&alloc::format!("\"{}\".", db.replace('"', "\"\"")));
                        }
                        z.push_str(&name);
                        match arg {
                            None => {}
                            Some(Value::Integer(i)) => z.push_str(&alloc::format!("={i}")),
                            Some(Value::Real(r)) => z.push_str(&alloc::format!("={r}")),
                            Some(v) => z.push_str(&alloc::format!(
                                "='{}'",
                                crate::exec::eval::to_text(&v).replace('\'', "''")
                            )),
                        }
                        self.query(&z).map(|q| q.rows)
                    }
                    super::vm_route::DdlHostCall::Query(z) => self.query(&z).map(|q| q.rows),
                });
                *calls.result.borrow_mut() = Some(r);
                continue;
            }
            match step {
                Ok(StepResult::Row) => {
                    if capture {
                        rows.push(
                            exec.result_row()
                                .iter()
                                .map(super::vm_route::mem_to_value)
                                .collect(),
                        );
                    }
                }
                Ok(StepResult::Done) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        let pre_updates = exec.hook.pre_update.take();
        // Rows a virtual table's constructor changed in its shadow tables
        // (rtree's root node) count in total_changes().
        if exec.prog.n_sub_change > 0 {
            self.total_changes
                .set(self.total_changes.get() + exec.prog.n_sub_change);
            // ... and the last of those statements sets changes().
            self.changes.set(exec.prog.n_sub_change);
        }
        let ddl = exec.ddl;
        self.vm_vtab_stmt_end(stmt_journal, r.is_ok());
        if capture {
            self.vm_pragma.borrow_mut().captured = Some(QueryResult {
                columns: prog.a_col_name.clone(),
                rows,
            });
        }
        if r.is_err() && ddl.schema_changed {
            self.vm_failed_schema_change(prog, auto_commit);
            // Inside a transaction the statement rollback leaves the main
            // schema the program's OP_ParseSchema loaded in memory.
            if !auto_commit
                && prog.a_op.iter().any(|op| {
                    op.opcode == vm::opcodes::OP_ParseSchema
                        && op.p1 == 0
                        && matches!(op.p4, vm::vdbe::P4::NotUsed)
                })
                && let Ok(s) = Schema::read(self.backend.source())
            {
                *self.vm_stale_catalog.borrow_mut() = Some(s);
            }
        }
        r?;
        if let Some(calls) = pre_updates {
            self.vm_session_record(calls);
        }
        Ok(ddl)
    }

    /// Transaction control on the VM: run the program (whose
    /// `OP_AutoCommit` / `OP_Savepoint` check the transaction state), leaving
    /// the state change itself to the caller. `None` when the VM is off or
    /// the statement does not compile.
    pub(super) fn vm_route_txn(&mut self, stmt: &Statement) -> Option<Result<()>> {
        if !self.use_vm()
            || !matches!(
                stmt,
                Statement::Begin(_)
                    | Statement::Commit
                    | Statement::Rollback
                    | Statement::Savepoint(_)
                    | Statement::Release(_)
                    | Statement::RollbackTo(_)
            )
        {
            return None;
        }
        let prog = match self.vm_compile_ddl(stmt, "", false)? {
            Ok(prog) => prog,
            Err(e) => return Some(Err(e)),
        };
        match self.vm_run_ddl_program(&prog) {
            // Nothing was written: an unported opcode branch leaves the
            // statement to the legacy engine.
            Err(Error::Unsupported(_)) => None,
            r => Some(r.map(|_| ())),
        }
    }

    /// A row-returning `PRAGMA` on the VM, if enabled and compilable.
    pub(super) fn vm_query_pragma(&self, pr: &Pragma) -> Option<Result<QueryResult>> {
        let stmt = Statement::Pragma(pr.clone());
        if !self.use_vm() {
            return None;
        }
        let prog = match self.vm_compile_ddl(&stmt, "", false)? {
            Ok(prog) => prog,
            Err(e) => return Some(Err(e)),
        };
        // A pragma that writes, or changes what only a mutable connection
        // holds, is a statement for execute() (`query` borrows the
        // connection immutably). A checkpoint of databases none of which
        // is in WAL mode writes nothing.
        let wal_somewhere =
            self.backend.wal_mode() || self.attached.iter().any(|a| a.backend.wal_mode());
        if pragma_program_writes(&prog, wal_somewhere)
            || prog.pragma_effects.iter().any(pragma_effect_needs_mut)
        {
            return Some(Err(Error::Unsupported(
                "PRAGMA modifies the connection; use execute()",
            )));
        }
        for e in &prog.pragma_effects {
            self.vm_apply_pragma_effect_cell(e);
        }
        let vars: [Value; 0] = [];
        let main = match &self.backend {
            Backend::Write(w) => PagerRef::Read(w.as_ref()),
            Backend::Read(r) => PagerRef::Read(r.as_ref()),
        };
        // Shared cache: the program's `OP_TableLock`s reach the connection's
        // lock table.
        let host = self
            .shared_cache
            .is_some()
            .then(|| super::vm_route::DmlFuncHost {
                last_insert_rowid: &self.last_insert_rowid,
                changes: &self.changes,
                total_changes: &self.total_changes,
                rng_state: &self.rng_state,
                case_sensitive_like: self.case_sensitive_like,
                functions: &self.functions,
                shared_cache: self.shared_cache.as_ref(),
                read_uncommitted: self.read_uncommitted.get(),
                autocommit: self.is_autocommit(),
                conn_udfs: None,
                misc: Some(&self.misc),
                ddl_calls: None,
                aggregates: Some(&self.aggregates),
            });
        let mut env = VdbeEnv {
            main,
            vars: &vars,
            last_insert_rowid: &self.last_insert_rowid,
            func_host: host
                .as_ref()
                .map(|h| h as &dyn crate::exec::eval::Subqueries),
            row_changes: None,
            aux: self.vm_aux_read(),
        };
        let mut exec = VdbeExec::new(&prog);
        exec.ddl.journal_mode = self.vm_journal_mode();
        let mut rows = alloc::vec::Vec::new();
        let r = loop {
            match exec.step(&mut env) {
                // (A row of no columns, `PRAGMA incremental_vacuum`'s, is
                // not a result.)
                Ok(StepResult::Row) if exec.result_row().is_empty() => {}
                Ok(StepResult::Row) => rows.push(
                    exec.result_row()
                        .iter()
                        .map(super::vm_route::mem_to_value)
                        .collect(),
                ),
                Ok(StepResult::Done) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        match r {
            Ok(()) => Some(Ok(QueryResult {
                columns: prog.a_col_name.clone(),
                rows,
            })),
            Err(Error::Unsupported(_)) => None,
            Err(e) => Some(Err(e)),
        }
    }

    /// Run a schema-changing statement (or `VACUUM`) on the VM, if enabled
    /// and compilable. Returns the number of changed rows (always 0).
    ///
    /// The program runs inside a statement savepoint: on failure everything
    /// it wrote is undone. On success the catalog is reloaded and, for a
    /// `CREATE`, `SQLITE_LIMIT_SCHEMA` enforced (undoing the statement when
    /// exceeded, as the in-statement schema reload does in SQLite).
    pub(super) fn vm_route_ddl(
        &mut self,
        stmt: &Statement,
        sql: &str,
        _params: &Params,
    ) -> Option<Result<usize>> {
        if let Statement::Pragma(pr) = stmt {
            return if self.use_vm() {
                self.vm_route_pragma(pr, sql)
            } else {
                None
            };
        }
        if !self.use_vm()
            || !matches!(
                stmt,
                Statement::CreateTable(_)
                    | Statement::CreateIndex(_)
                    | Statement::CreateView(_)
                    | Statement::CreateTrigger(_)
                    | Statement::CreateVirtualTable(_)
                    | Statement::Drop(_)
                    | Statement::Vacuum { .. }
                    | Statement::Alter(_)
                    | Statement::Reindex { .. }
                    | Statement::Attach { .. }
                    | Statement::Detach(_)
                    | Statement::Analyze(_)
            )
            || !matches!(self.backend, Backend::Write(_))
        {
            return None;
        }
        // `ANALYZE temp`: sqlite3BeginWriteOperation opens the TEMP database
        // (sqlite3OpenTempDatabase) while the statement compiles.
        if let Statement::Analyze(Some(z)) = stmt
            && z.eq_ignore_ascii_case("temp")
            && let Err(e) = self.ensure_temp()
        {
            return Some(Err(e));
        }
        let prog = match self.vm_compile_ddl(stmt, sql, false)? {
            Ok(prog) => prog,
            Err(e) => return Some(Err(e)),
        };
        if let Statement::Vacuum { .. } | Statement::Attach { .. } | Statement::Detach(_) = stmt {
            // The program only validates and records the request; the
            // connection carries it out (sqlite3RunVacuum, attachFunc,
            // detachFunc).
            let r = self.vm_run_ddl_program(&prog).and_then(|d| {
                match d.request {
                    Some(DdlRequest::Attach { file, name }) => {
                        let file =
                            Expr::Literal(crate::sql::ast::Literal::Str(file.unwrap_or_default()));
                        self.exec_attach(&file, &name.unwrap_or_default(), &Params::default())?
                    }
                    Some(DdlRequest::Detach { name }) => {
                        self.exec_detach(&name.unwrap_or_default())?
                    }
                    Some(DdlRequest::Vacuum { i_db, into }) => {
                        let target = into.map(|z| Expr::Literal(crate::sql::ast::Literal::Str(z)));
                        // sqlite3RunVacuum of an attached database: rebuild
                        // that database (it is made the active one).
                        let swap = (i_db >= 2).then(|| super::DbRef::Attached(i_db as usize - 2));
                        if let Some(db) = swap {
                            self.swap_db(db);
                        }
                        let prev = self.swap_active.replace(swap.or(self.swap_active.get()));
                        let gens = self.vm_schema_gen.borrow().clone();
                        let r = self.exec_vacuum(target.as_ref());
                        self.swap_active.set(prev);
                        if let Some(db) = swap {
                            self.swap_db(db);
                        }
                        // sqlite3RunVacuum ends with
                        // sqlite3ResetAllSchemasOfConnection, success or not.
                        *self.vm_schema_gen.borrow_mut() = gens;
                        self.vm_bump_generation("main", false);
                        self.vm_bump_generation("temp", false);
                        for d in &self.attached {
                            self.vm_bump_generation(&d.name, false);
                        }
                        r?
                    }
                    // `VACUUM temp`: nothing to do.
                    None => {}
                    Some(_) => return Err(Error::Error("vm: unexpected request".into())),
                }
                Ok(0)
            });
            return match r {
                Err(Error::Unsupported(_)) => None,
                r => Some(r),
            };
        }
        const SP: &str = "\u{0}graphite_ddl";
        let is_create = matches!(
            stmt,
            Statement::CreateTable(_)
                | Statement::CreateIndex(_)
                | Statement::CreateView(_)
                | Statement::CreateTrigger(_)
                | Statement::CreateVirtualTable(_)
        );
        // ANALYZE: OP_LoadAnalysis reloads the statistics, each load
        // starting from the estimates the previous one left.
        let stat_loads = matches!(stmt, Statement::Analyze(_)).then(|| self.vm_stat1_loaded());
        self.vm_stale_catalog.borrow_mut().take();
        let r = (|| {
            self.backend.writer()?.savepoint(SP);
            self.savepoint_attached(SP)?;
            let r = self.vm_run_ddl_program(&prog).and_then(|d| {
                self.schema = Schema::read(self.backend.source())?;
                self.vm_reload_aux_schemas()?;
                // OP_SqlExec: CREATE TABLE's `SELECT*FROM` of a table with
                // generated columns (their cycles and illegal expressions
                // fail it, and the statement with it); rows discarded.
                for (p1, _, z) in &d.sql_exec {
                    // P1 & 0x0001: without the authorizer.
                    let saved = if p1 & 1 != 0 {
                        self.authorizer.borrow_mut().take()
                    } else {
                        None
                    };
                    let r = self.query(z);
                    if let Some(cb) = saved {
                        *self.authorizer.borrow_mut() = Some(cb);
                    }
                    r?;
                }
                if is_create {
                    self.check_schema_limit()?;
                }
                Ok(0)
            });
            if r.is_ok() {
                let _ = self.backend.writer()?.release_savepoint(SP);
                self.release_attached(SP)?;
                if let Some(loaded) = &stat_loads {
                    self.vm_stats_changed(loaded);
                    self.auth_analysis_load(&prog);
                }
                // An `OP_ParseSchema` without a WHERE clause (ALTER TABLE's
                // renameReloadSchema) reloads the schema from scratch.
                for op in &prog.a_op {
                    if op.opcode == vm::opcodes::OP_ParseSchema
                        && matches!(op.p4, vm::vdbe::P4::NotUsed)
                    {
                        let z = match op.p1 {
                            0 => String::from("main"),
                            1 => String::from("temp"),
                            i => match self.attached.get(i as usize - 2) {
                                Some(d) => d.name.clone(),
                                None => continue,
                            },
                        };
                        self.vm_bump_generation(&z, false);
                    }
                    // rtreeRename renames its three shadow tables with
                    // nested ALTER TABLE statements, each a reload.
                    if op.opcode == vm::opcodes::OP_VRename
                        && let vm::vdbe::P4::Vtab(vt) = &op.p4
                        && matches!(vt.z_mod_name.as_str(), "rtree" | "rtree_i32" | "geopoly")
                    {
                        let z = match vt.i_db {
                            0 => String::from("main"),
                            1 => String::from("temp"),
                            i => match self.attached.get(i as usize - 2) {
                                Some(d) => d.name.clone(),
                                None => continue,
                            },
                        };
                        for _ in 0..3 {
                            self.vm_bump_generation(&z, false);
                        }
                    }
                }
                // The tblHash after the change: ALTER TABLE reloads the
                // schema from scratch (renameReloadSchema).
                if matches!(stmt, Statement::Alter(_)) {
                    self.vm_pragma.borrow_mut().tbl_hash.clear();
                }
                self.vm_tbl_hash_order();
                return r;
            }
            let _ = self.backend.writer()?.rollback_to_savepoint(SP);
            let _ = self.backend.writer()?.release_savepoint(SP);
            self.rollback_to_attached(SP)?;
            self.release_attached(SP)?;
            if self.autocommit_due() {
                self.backend.writer()?.rollback();
                self.rollback_attached()?;
            }
            self.schema = match self.vm_stale_catalog.borrow_mut().take() {
                // A failed ALTER TABLE inside a transaction: its reloaded
                // schema stands until a schema-cookie check resets it.
                Some(stale) if !self.is_autocommit() => {
                    self.vm_stale_main.set(true);
                    stale
                }
                _ => Schema::read(self.backend.source())?,
            };
            self.vm_reload_aux_schemas()?;
            r
        })();
        match r {
            // An unported opcode branch: the statement savepoint undid the
            // program's writes, so the legacy engine runs the statement.
            Err(Error::Unsupported(m)) => {
                vm::census::decline(m);
                None
            }
            r => Some(r),
        }
    }
}

/// The `db->flags` bits graphitesql keeps in fields of its own (the rest
/// live in [`PragmaExtra::flags`](vm::codegen::pragma::PragmaExtra)).
const OWN_FLAGS: u64 = db_flags::SQLITE_ForeignKeys
    | db_flags::SQLITE_RecTriggers
    | db_flags::SQLITE_DeferFKs
    | db_flags::SQLITE_ReadUncommit
    | db_flags::SQLITE_QueryOnly
    | db_flags::SQLITE_IgnoreChecks
    | db_flags::SQLITE_AutoIndex
    | db_flags::SQLITE_CellSizeCk
    | db_flags::SQLITE_Defensive;

/// Whether `prog` writes a database file or changes a pager when it runs
/// (a `PRAGMA` that `query` cannot run: it borrows the connection
/// immutably). A checkpoint writes only when some database is in WAL mode.
#[allow(non_upper_case_globals)]
fn pragma_program_writes(prog: &Vdbe, wal_somewhere: bool) -> bool {
    use vm::opcodes::*;
    prog.a_op.iter().any(|op| match op.opcode {
        OP_SetCookie | OP_IncrVacuum | OP_SqlExec => true,
        OP_Checkpoint => wal_somewhere,
        OP_JournalMode => op.p3 >= 0,
        OP_Transaction => op.p2 != 0,
        _ => false,
    })
}

/// Whether applying `e` needs the connection mutably.
fn pragma_effect_needs_mut(e: &PragmaEffect) -> bool {
    match e {
        PragmaEffect::Flags { set, clear } => {
            (set | clear)
                & (db_flags::SQLITE_ForeignKeys
                    | db_flags::SQLITE_RecTriggers
                    | db_flags::SQLITE_QueryOnly
                    | db_flags::SQLITE_IgnoreChecks)
                != 0
        }
        PragmaEffect::CaseSensitiveLike(_)
        | PragmaEffect::AutoVacuum(_)
        | PragmaEffect::SecureDelete(_)
        | PragmaEffect::PageSize(_)
        | PragmaEffect::Encoding(_)
        | PragmaEffect::TempStore(_) => true,
        _ => false,
    }
}

/// The `(tbl, idx, stat)` rows of the `sqlite_stat1` table of the attached
/// (or TEMP) database `d`. `None` when they cannot be read.
fn vm_stat1_rows_of(d: &super::AttachedDb) -> Option<Vec<vm::schema::Stat1Row>> {
    let obj = d.schema.table("sqlite_stat1")?;
    let src = d.backend.source();
    let enc = src.header().text_encoding;
    let text = |v: Option<&Value>| match v {
        Some(Value::Text(t)) => Some(String::from_utf8_lossy(t.as_bytes()).into_owned()),
        Some(Value::Integer(i)) => Some(alloc::format!("{i}")),
        _ => None,
    };
    let mut cur = crate::btree::TableCursor::new(src, obj.rootpage);
    let mut ok = cur.first().ok()?;
    let mut rows = Vec::new();
    while ok {
        let v = crate::format::decode_record(&cur.payload().ok()?, enc).ok()?;
        rows.push((text(v.first()), text(v.get(1)), text(v.get(2))));
        ok = cur.next().ok()?;
    }
    Some(rows)
}

impl Connection {
    /// The connection state `sqlite3Pragma` reads while it compiles.
    fn vm_pragma_conn(&self) -> PragmaConn {
        use db_flags::*;
        let x = self.vm_pragma.borrow();
        let mut flags = x.flags & !OWN_FLAGS;
        for (bit, on) in [
            (SQLITE_ForeignKeys, self.foreign_keys),
            (SQLITE_RecTriggers, self.recursive_triggers),
            (SQLITE_DeferFKs, self.defer_foreign_keys.get()),
            (SQLITE_ReadUncommit, self.read_uncommitted.get()),
            (SQLITE_QueryOnly, self.query_only),
            (SQLITE_IgnoreChecks, self.ignore_check_constraints),
            (SQLITE_AutoIndex, self.automatic_index.get()),
            (SQLITE_CellSizeCk, self.cell_size_check.get()),
            (SQLITE_Defensive, self.defensive.get()),
        ] {
            if on {
                flags |= bit;
            }
        }
        let header = |src: &dyn crate::pager::PageSource| {
            let h = src.header();
            (
                Some(i64::from(h.page_size)),
                Some(i64::from(super::auto_vacuum_mode(h))),
            )
        };
        let mut dbs = alloc::vec![header(self.backend.source())];
        dbs.push(
            self.temp_db
                .as_ref()
                .map_or((None, None), |t| header(t.backend.source())),
        );
        for a in &self.attached {
            dbs.push(header(a.backend.source()));
        }
        let user_functions = self.vm_user_functions();
        PragmaConn {
            flags,
            auto_commit: self.is_autocommit(),
            busy_timeout: self.busy_timeout.get(),
            soft_heap_limit: self.soft_heap_limit.get(),
            hard_heap_limit: x.hard_heap_limit,
            threads: self.threads.get(),
            analysis_limit: self.analysis_limit.get(),
            wal_autocheckpoint: self.wal_autocheckpoint.get(),
            cache_size: self.cache_size.get(),
            spill_size: x.spill_size,
            temp_store: self.temp_store.get(),
            safety_level: self.synchronous.get() + 1,
            secure_delete: self.secure_delete.get(),
            journal_size_limit: self.journal_size_limit.get(),
            locking_exclusive: x.locking_exclusive,
            page_size: dbs.iter().map(|d| d.0).collect(),
            auto_vacuum: dbs.iter().map(|d| d.1).collect(),
            page_size_fixed: match &self.backend {
                Backend::Write(w) => !w.is_pristine(),
                Backend::Read(_) => true,
            },
            // The unix VFS answers SQLITE_FCNTL_MMAP_SIZE; an in-memory
            // database's does not.
            mmap_size: (!self.main_file.is_empty()).then_some(x.mmap_size),
            temp_store_directory: x.temp_store_directory.clone(),
            user_functions,
            temp_in_tx: self.temp_db.is_some() && !self.is_autocommit(),
            extra_modules: self.misc_modules(),
        }
    }

    /// The application-defined functions of the connection (`db->aFunc`
    /// beyond graphitesql's own) for `PRAGMA function_list`: name and type.
    pub(super) fn vm_user_functions(&self) -> Vec<(String, char)> {
        let mut out: Vec<(String, char)> = self
            .functions
            .keys()
            .chain(self.conn_functions.keys())
            .map(|n| (n.clone(), 's'))
            .collect();
        out.extend(self.aggregates.keys().map(|n| (n.clone(), 'a')));
        out
    }

    /// The journal of each database for `OP_JournalMode`, by `iDb`.
    fn vm_journal_dbs(&self) -> Vec<Option<JournalDb>> {
        // (backend, in memory, a TEMP database, main)
        let one = |b: &Backend, mem: bool, temp: bool, main: bool| {
            let mode = match b {
                Backend::Write(w) if w.wal_mode() => "wal",
                _ if mem && main && self.vm_pragma.borrow().mem_journal_off => "off",
                _ if mem => "memory",
                Backend::Write(w) => w.journal_mode_name(),
                Backend::Read(_) => "delete",
            };
            let can_change = match b {
                Backend::Write(w) => self.is_autocommit() || w.resident_dirty_pages() == 0,
                Backend::Read(_) => false,
            };
            Some(JournalDb {
                mode,
                mem,
                // A TEMP database is a temporary file: no WAL.
                wal_ok: !mem && !temp && matches!(b, Backend::Write(_)),
                can_change,
            })
        };
        let mut out = alloc::vec![one(&self.backend, self.main_file.is_empty(), false, true)];
        out.push(
            self.temp_db
                .as_ref()
                .and_then(|t| one(&t.backend, false, true, false)),
        );
        for a in &self.attached {
            out.push(one(&a.backend, a.file.is_empty(), false, false));
        }
        out
    }

    /// Carry out `sqlite3Pragma`'s compile-time changes to the connection.
    fn vm_apply_pragma_effects(&mut self, effects: &[PragmaEffect]) -> Result<()> {
        use db_flags::*;
        for e in effects {
            match e {
                PragmaEffect::Flags { set, clear } => {
                    let bits = set | clear;
                    let on = *set != 0;
                    if bits & SQLITE_ForeignKeys != 0 {
                        self.foreign_keys = on;
                    }
                    if bits & SQLITE_RecTriggers != 0 {
                        self.recursive_triggers = on;
                    }
                    if bits & SQLITE_QueryOnly != 0 {
                        self.query_only = on;
                    }
                    if bits & SQLITE_IgnoreChecks != 0 {
                        self.ignore_check_constraints = on;
                    }
                    self.vm_apply_pragma_effect_cell(e);
                }
                PragmaEffect::CaseSensitiveLike(on) => {
                    self.case_sensitive_like = *on;
                    self.vm_pragma.borrow_mut().like_registered = true;
                }
                PragmaEffect::AutoVacuum(mode) => {
                    if let Backend::Write(w) = &mut self.backend {
                        let target = match mode {
                            1 => crate::pager::AutoVacuum::Full,
                            2 => crate::pager::AutoVacuum::Incremental,
                            _ => crate::pager::AutoVacuum::None,
                        };
                        w.set_auto_vacuum_if_empty(target)?;
                    }
                }
                PragmaEffect::SecureDelete(b) => {
                    self.secure_delete.set(*b);
                    if let Backend::Write(w) = &mut self.backend {
                        w.set_secure_delete(*b != 0);
                    }
                }
                PragmaEffect::PageSize(n) => {
                    // db->nextPagesize (VACUUM applies it), then
                    // sqlite3BtreeSetPageSize while the file is empty.
                    let n = i32::try_from(*n).unwrap_or(0);
                    self.next_page_size.set(n);
                    if let Backend::Write(w) = &mut self.backend {
                        w.reshape_if_pristine(u32::try_from(n).ok(), None)?;
                    }
                }
                PragmaEffect::Encoding(z) => {
                    if let Backend::Write(w) = &mut self.backend
                        && let Some(enc) = crate::format::TextEncoding::from_pragma_name(z)
                        && w.reshape_if_pristine(None, Some(enc))?
                    {
                        self.schema = Schema::read(self.backend.source())?;
                    }
                }
                PragmaEffect::TempStore(ts) => {
                    // invalidateTempStorage: close the TEMP database.
                    if self.temp_db.take().is_some() {
                        self.vm_aux_gen.set(self.vm_aux_gen.get() + 1);
                    }
                    self.temp_store.set(*ts);
                }
                _ => self.vm_apply_pragma_effect_cell(e),
            }
        }
        Ok(())
    }

    /// The part of [`vm_apply_pragma_effects`](Self::vm_apply_pragma_effects)
    /// that only touches interior-mutable state.
    fn vm_apply_pragma_effect_cell(&self, e: &PragmaEffect) {
        use db_flags::*;
        let mut x = self.vm_pragma.borrow_mut();
        match e {
            PragmaEffect::Flags { set, clear } => {
                let on = *set != 0;
                let bits = set | clear;
                for (bit, cell) in [
                    (SQLITE_DeferFKs, &self.defer_foreign_keys),
                    (SQLITE_ReadUncommit, &self.read_uncommitted),
                    (SQLITE_AutoIndex, &self.automatic_index),
                    (SQLITE_CellSizeCk, &self.cell_size_check),
                ] {
                    if bits & bit != 0 {
                        cell.set(on);
                    }
                }
                x.flags = (x.flags | (set & !OWN_FLAGS)) & !(clear & !OWN_FLAGS);
            }
            PragmaEffect::ResetDeferredCons => {}
            PragmaEffect::BusyTimeout(v) => self.busy_timeout.set(*v),
            PragmaEffect::SoftHeapLimit(v) => self.soft_heap_limit.set(*v),
            PragmaEffect::HardHeapLimit(n) => {
                x.hard_heap_limit = *n;
                let soft = self.soft_heap_limit.get();
                if *n < soft || soft == 0 {
                    self.soft_heap_limit.set(*n);
                }
            }
            PragmaEffect::Threads(v) => self.threads.set(*v),
            PragmaEffect::AnalysisLimit(v) => self.analysis_limit.set(*v),
            PragmaEffect::WalAutocheckpoint(v) => self.wal_autocheckpoint.set(*v),
            PragmaEffect::CacheSize(v) => self.cache_size.set(*v),
            PragmaEffect::SpillSize(v) => x.spill_size = *v,
            PragmaEffect::TempStoreDirectory(d) => x.temp_store_directory = d.clone(),
            PragmaEffect::SafetyLevel(l) => self.synchronous.set(l - 1),
            PragmaEffect::JournalSizeLimit(v) => self.journal_size_limit.set(*v),
            PragmaEffect::MmapSize(v) => x.mmap_size = *v,
            PragmaEffect::LockingMode(ex) => x.locking_exclusive = *ex,
            // (Changes needing the connection mutably: see
            // `vm_apply_pragma_effects`.)
            PragmaEffect::PageSize(_)
            | PragmaEffect::Encoding(_)
            | PragmaEffect::CaseSensitiveLike(_)
            | PragmaEffect::AutoVacuum(_)
            | PragmaEffect::SecureDelete(_)
            | PragmaEffect::TempStore(_) => {}
        }
    }

    /// Carry out the journal-mode changes `OP_JournalMode` recorded.
    fn vm_apply_journal_changes(&mut self, changes: &[(i32, &'static str)]) -> Result<()> {
        for &(i_db, mode) in changes {
            let (backend, mem) = match i_db {
                0 => (&mut self.backend, self.main_file.is_empty()),
                1 => match &mut self.temp_db {
                    Some(t) => (&mut t.backend, true),
                    None => continue,
                },
                i => match self.attached.get_mut(i as usize - 2) {
                    Some(a) => (&mut a.backend, a.file.is_empty()),
                    None => continue,
                },
            };
            let Backend::Write(w) = backend else { continue };
            if mode == "wal" {
                w.set_wal_mode()?;
            } else if mem {
                if i_db == 0 {
                    self.vm_pragma.borrow_mut().mem_journal_off = mode == "off";
                }
            } else {
                w.set_journal_mode_name(mode);
            }
        }
        Ok(())
    }

    /// `PRAGMA` through `execute` on the VM: compile (which may change the
    /// connection, as `sqlite3Pragma` does), then run the program, its
    /// rows discarded.
    fn vm_route_pragma(&mut self, pr: &Pragma, sql: &str) -> Option<Result<usize>> {
        let stmt = Statement::Pragma(pr.clone());
        let prog = match self.vm_compile_ddl(&stmt, sql, false)? {
            Ok(prog) => prog,
            Err(e) => return Some(Err(e)),
        };
        if let Err(e) = self.vm_apply_pragma_effects(&prog.pragma_effects) {
            return Some(Err(e));
        }
        let pages = prog.a_op.iter().any(|op| {
            op.opcode == vm::opcodes::OP_SetCookie || op.opcode == vm::opcodes::OP_IncrVacuum
        });
        if !pages {
            let r = self.vm_run_ddl_program(&prog).and_then(|d| {
                self.vm_apply_journal_changes(&d.journal_changes)?;
                // OP_SqlExec (PRAGMA optimize's ANALYZEs), outside any
                // capture of this program's rows.
                let captured = self.vm_pragma.borrow_mut().captured.take();
                for (p1, p2, z) in &d.sql_exec {
                    let saved = self.analysis_limit.get();
                    if p1 & 0x02 != 0 {
                        self.analysis_limit.set(i64::from(*p2));
                    }
                    let r = self.execute(z);
                    self.analysis_limit.set(saved);
                    if r.is_err() {
                        self.vm_pragma.borrow_mut().captured = captured.clone();
                    }
                    r?;
                }
                self.vm_pragma.borrow_mut().captured = captured;
                Ok(())
            });
            return match r {
                Err(Error::Unsupported(m)) => {
                    vm::census::decline(m);
                    None
                }
                r => Some(r.map(|()| 0)),
            };
        }
        // A program that writes pages runs inside a statement savepoint.
        const SP: &str = "\u{0}graphite_pragma";
        let r = (|| {
            self.backend.writer()?.savepoint(SP);
            self.savepoint_attached(SP)?;
            let r = self.vm_run_ddl_program(&prog);
            if r.is_ok() {
                let _ = self.backend.writer()?.release_savepoint(SP);
                self.release_attached(SP)?;
                // PRAGMA schema_version = N: the catalogs are re-read.
                self.schema = Schema::read(self.backend.source())?;
                self.vm_reload_aux_schemas()?;
                return Ok(0);
            }
            let _ = self.backend.writer()?.rollback_to_savepoint(SP);
            let _ = self.backend.writer()?.release_savepoint(SP);
            self.rollback_to_attached(SP)?;
            self.release_attached(SP)?;
            r.map(|_| 0)
        })();
        match r {
            Err(Error::Unsupported(m)) => {
                vm::census::decline(m);
                None
            }
            r => Some(r),
        }
    }
}

impl Connection {
    /// Run a `PRAGMA` like [`execute_params`](Self::execute_params) (so it
    /// may write the database or change the connection) and return its
    /// result rows, as `sqlite3_step` would: `PRAGMA journal_mode = WAL`
    /// answers `wal`, `PRAGMA incremental_vacuum` one empty row per freed
    /// page. A statement that ran on the legacy engine (or is not a
    /// `PRAGMA`) returns no columns and no rows.
    pub fn execute_pragma(&mut self, sql: &str, params: &Params) -> Result<QueryResult> {
        let prev = self.vm_pragma.borrow_mut().captured.replace(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
        });
        let r = self.execute_params(sql, params);
        let got = core::mem::replace(&mut self.vm_pragma.borrow_mut().captured, prev);
        r?;
        Ok(got.unwrap_or(QueryResult {
            columns: Vec::new(),
            rows: Vec::new(),
        }))
    }
}

impl Connection {
    /// The iteration order of each database's `tblHash` (by `iDb`), the
    /// connection's mirrors of them brought in step with the catalogs
    /// first (a database first seen, or attached anew, starts from a fresh
    /// load in catalog order, as `sqlite3InitOne` builds it).
    fn vm_tbl_hash_order(&self) -> Vec<Option<Vec<String>>> {
        use crate::schema::ObjectType;
        let mut dbs: Vec<Option<(&Schema, &str)>> = alloc::vec![
            Some((&self.schema, "sqlite_master")),
            self.temp_db
                .as_ref()
                .map(|t| (&t.schema, "sqlite_temp_master")),
        ];
        dbs.extend(
            self.attached
                .iter()
                .map(|a| Some((&a.schema, "sqlite_master"))),
        );
        let mut x = self.vm_pragma.borrow_mut();
        // Attached databases are re-numbered by ATTACH / DETACH.
        let aux_gen = self.vm_aux_gen.get();
        if x.tbl_hash_gen != aux_gen {
            x.tbl_hash.truncate(1);
            x.tbl_hash_gen = aux_gen;
        }
        x.tbl_hash.resize(dbs.len(), None);
        for (slot, db) in x.tbl_hash.iter_mut().zip(&dbs) {
            let Some((schema, master)) = db else {
                *slot = None;
                continue;
            };
            let keys: Vec<&str> = core::iter::once(*master)
                .chain(
                    schema
                        .objects()
                        .iter()
                        .filter(|o| matches!(o.obj_type, ObjectType::Table | ObjectType::View))
                        .map(|o| o.name.as_str()),
                )
                .collect();
            match slot {
                Some(m) => m.sync(keys.iter().copied()),
                None => *slot = Some(vm::codegen::pragma::HashMirror::fresh(keys.iter().copied())),
            }
        }
        x.tbl_hash
            .iter()
            .map(|m| m.as_ref().map(|m| m.order().to_vec()))
            .collect()
    }
}
