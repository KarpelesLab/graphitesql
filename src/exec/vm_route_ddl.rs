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

impl Connection {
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
        // Name resolution across schemas and the authorizer are not ported;
        // ATTACH / DETACH resolve no names.
        let attach = matches!(stmt, Statement::Attach { .. } | Statement::Detach(_));
        if !self.attached.is_empty() && !attach
            || self.temp_db.is_some()
            || self.authorizer.borrow().is_some()
        {
            return None;
        }
        let cookie = self.backend.source().header().schema_cookie;
        let mut schema = vm::schema::VmSchema::of(&self.schema, cookie).ok()?;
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
            ..DdlParse::default()
        };
        let ctx = vm::codegen::PrepareCtx {
            ignore_checks: self.ignore_check_constraints,
            db_flags: self.vm_db_flags(),
            ddl: ctx,
            sharable: self.shared_cache.is_some(),
            pre_update_hook: self.session.borrow().is_some(),
        };
        match vm::codegen::sqlite3_prepare_ctx(stmt, Rc::clone(&schema), ctx) {
            Ok(prog) => Some(Ok(prog)),
            Err(Error::Unsupported(_m)) => {
                #[cfg(feature = "std")]
                if std::env::var_os("GRAPHITESQL_VM_TRACE").is_some() {
                    std::eprintln!("vm: DDL not compiled: {_m}");
                }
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
            || self.shared_cache.is_some()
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
        if !self.use_vm() || is_header_pragma_write(&stmt) || self.shared_cache.is_some() {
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
        let mut env = VdbeEnv {
            main,
            vars: &vars,
            last_insert_rowid: &self.last_insert_rowid,
            func_host: None,
            row_changes: None,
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
        );
        // ANALYZE: OP_LoadAnalysis reloads the statistics, each load
        // starting from the estimates the previous one left.
        let stat_loads = matches!(stmt, Statement::Analyze(_)).then(|| self.vm_stat1_loaded());
        let r = (|| {
            self.backend.writer()?.savepoint(SP);
            let r = self.vm_run_ddl_program(&prog).and_then(|_| {
                self.schema = Schema::read(self.backend.source())?;
                if is_create {
                    self.check_schema_limit()?;
                }
                Ok(0)
            });
            if r.is_ok() {
                let _ = self.backend.writer()?.release_savepoint(SP);
                if let Some(loaded) = &stat_loads {
                    self.vm_stats_changed(loaded);
                }
                return r;
            }
            let _ = self.backend.writer()?.rollback_to_savepoint(SP);
            let _ = self.backend.writer()?.release_savepoint(SP);
            if self.autocommit_due() {
                self.backend.writer()?.rollback();
            }
            self.schema = Schema::read(self.backend.source())?;
            r
        })();
        match r {
            // An unported opcode branch: the statement savepoint undid the
            // program's writes, so the legacy engine runs the statement.
            Err(Error::Unsupported(_m)) => {
                #[cfg(feature = "std")]
                if std::env::var_os("GRAPHITESQL_VM_TRACE").is_some() {
                    std::eprintln!("vm: DDL fell back at run time: {_m}");
                }
                None
            }
            r => Some(r),
        }
    }
}
