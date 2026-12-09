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
use crate::vm::vdbe::Vdbe;
use crate::vm::vdbe::exec::{PagerRef, StepResult, VdbeEnv, VdbeExec};
use crate::vm::vdbe::exec_ddl::DdlRequest;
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

/// `PRAGMA user_version = N` / `PRAGMA application_id = N`: the header
/// writes routed to the VM (reads return rows, which the query path owns).
fn is_header_pragma_write(stmt: &Statement) -> bool {
    matches!(stmt, Statement::Pragma(pr) if pr.value.is_some()
        && ["user_version", "application_id"].iter().any(|n| pr.name.eq_ignore_ascii_case(n)))
}

/// Statement kinds this module routes (everything but queries and DML).
fn is_ddl_kind(stmt: &Statement) -> bool {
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
    // The database-header pragmas (`PragTyp_HEADER_VALUE`, page counts).
    if let Statement::Pragma(p) = stmt {
        return [
            "application_id",
            "data_version",
            "freelist_count",
            "schema_version",
            "user_version",
            "page_count",
            "max_page_count",
            // The schema introspection pragmas (search order / `iDb`).
            "table_info",
            "table_xinfo",
            "index_info",
            "index_xinfo",
            "index_list",
            "foreign_key_list",
        ]
        .iter()
        .any(|n| p.name.eq_ignore_ascii_case(n));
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
        Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::CreateView(_)
            | Statement::CreateTrigger(_)
            | Statement::CreateVirtualTable(_)
            | Statement::Drop(_)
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
            && !self.foreign_keys
            && matches!(
                stmt,
                Statement::CreateTable(_)
                    | Statement::CreateIndex(_)
                    | Statement::CreateView(_)
                    | Statement::CreateTrigger(_)
                    | Statement::CreateVirtualTable(_)
                    | Statement::Drop(_)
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
    /// cookies. `None` when one cannot be modelled (statistics tables in a
    /// database other than main are not loaded).
    pub(super) fn vm_a_db(&self) -> Option<Vec<vm::codegen::VmDb>> {
        if !self.vm_has_aux_dbs() {
            return Some(Vec::new());
        }
        let of = |d: &super::AttachedDb, i_db: i32| {
            let cookie = d.backend.source().header().schema_cookie;
            let s = vm::schema::VmSchema::of_db(&d.schema, cookie, i_db).ok()?;
            let s = self.vm_stamp_generation(s, &d.name);
            (!s.has_stat).then_some(s)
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

    /// The journal mode `OP_JournalMode` reports (the legacy getter's
    /// answer).
    fn vm_journal_mode(&self) -> &'static str {
        let p = Pragma {
            schema: None,
            name: String::from("journal_mode"),
            value: None,
        };
        let mode = self.run_pragma(&p).ok().and_then(|r| {
            r.rows.first().and_then(|row| row.first()).map(|v| match v {
                Value::Text(t) => String::from_utf8_lossy(t.as_bytes()).into_owned(),
                _ => String::new(),
            })
        });
        match mode.as_deref() {
            Some("wal") => "wal",
            Some("memory") => "memory",
            Some("persist") => "persist",
            Some("off") => "off",
            Some("truncate") => "truncate",
            _ => "delete",
        }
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
        // (See `vm_possible`.)
        if self.swap_active.get().is_some() {
            return None;
        }
        let a_db = self.vm_a_db()?;
        if !a_db.is_empty()
            && !multi_db_ported(stmt)
            && !multi_db_ddl(stmt)
            && !self.vm_main_ddl_beside_aux(stmt)
        {
            return None;
        }
        let cookie = self.backend.source().header().schema_cookie;
        let mut schema = vm::schema::VmSchema::of(&self.schema, cookie).ok()?;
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
                Some(self.run_pragma(&bare).ok()?.rows)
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
                .ok()?
                .rows
                .first()
                .and_then(|r| r.first())
            {
                Some(Value::Integer(n)) => i32::try_from(*n).ok()?,
                _ => return None,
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
        };
        match vm::codegen::sqlite3_prepare_ctx(stmt, Rc::clone(&schema), ctx) {
            Ok(prog) => {
                vm::census::compiled();
                Some(Ok(prog))
            }
            Err(Error::Unsupported(m)) => {
                vm::census::decline(m);
                None
            }
            Err(e) => Some(Err(e)),
        }
    }

    /// The VM's `EXPLAIN` listing of a non-query, non-DML statement, when it
    /// compiles (`sql` is the text of the whole `EXPLAIN …`).
    pub(super) fn vm_explain_ddl(&self, stmt: &Statement, sql: &str) -> Option<QueryResult> {
        if !is_ddl_kind(stmt) {
            return None;
        }
        let prog = self.vm_prepare_ddl(stmt, sql, true)?;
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
        Some(QueryResult {
            columns: ["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"]
                .iter()
                .map(|s| String::from(*s))
                .collect(),
            rows,
        })
    }

    /// Run `prog` to completion on the main database, with the DDL area's
    /// inputs set from the connection. Returns the program's DDL outputs.
    fn vm_run_ddl_program(&mut self, prog: &Vdbe) -> Result<vm::vdbe::exec_ddl::DdlExec> {
        let auto_commit = !self.in_tx && self.open_savepoints == 0;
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
        };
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
        let mut exec = VdbeExec::new(prog);
        exec.ddl.auto_commit = auto_commit;
        exec.ddl.rename_flags = rename_flags;
        // A recording session sees the rows the program changes through
        // the pre-update hook (`sqlite_stat1` maintenance, for instance).
        if self.session.borrow().is_some() {
            exec.hook.pre_update = Some(alloc::vec::Vec::new());
        }
        let r = loop {
            match exec.step(&mut env) {
                Ok(StepResult::Row) => {}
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
        // A header write is a statement for execute().
        if !self.use_vm() || is_header_pragma_write(&stmt) {
            return None;
        }
        let prog = match self.vm_compile_ddl(&stmt, "", false)? {
            Ok(prog) => prog,
            Err(e) => return Some(Err(e)),
        };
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
            ) && !is_header_pragma_write(stmt)
            || !matches!(self.backend, Backend::Write(_))
            || self.foreign_keys
        {
            if self.foreign_keys {
                vm::census::decline("router: DDL with PRAGMA foreign_keys=ON");
            }
            return None;
        }
        // SQLITE_LIMIT_TRIGGER_STEPS (`trigger … contains too many steps`)
        // is checked by the legacy engine.
        if let Statement::CreateTrigger(ct) = stmt
            && ct.body.len() > self.limit_value(crate::limits::TRIGGER_STEPS).max(0) as usize
        {
            return None;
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
                    Some(DdlRequest::Vacuum { into: None, .. }) => self.exec_vacuum(None)?,
                    Some(DdlRequest::Vacuum { into: Some(z), .. }) => {
                        let target = Expr::Literal(crate::sql::ast::Literal::Str(z));
                        self.exec_vacuum(Some(&target))?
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
        let r = (|| {
            self.backend.writer()?.savepoint(SP);
            self.savepoint_attached(SP)?;
            let r = self.vm_run_ddl_program(&prog).and_then(|_| {
                self.schema = Schema::read(self.backend.source())?;
                self.vm_reload_aux_schemas()?;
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
            self.schema = Schema::read(self.backend.source())?;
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
