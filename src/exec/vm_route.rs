//! Routing between the legacy executor and the SQLite-port VM (`crate::vm`).
//!
//! With the VM enabled (`Connection::set_use_vm(true)` or `GRAPHITESQL_VM=1`)
//! a statement the VM code generator accepts runs as a VDBE program; anything
//! it reports as `Unsupported` (or fails to compile) runs on the legacy
//! executor unchanged. `EXPLAIN` always prefers the VM listing when the
//! statement compiles, VM enabled or not, since that listing is SQLite's.

use super::{Backend, Connection, Params};
use crate::error::Result;
use crate::sql::ast::{Select, Statement};
use crate::value::{Text, Value};
use crate::vm;
use crate::vm::vdbe::Vdbe;
use crate::vm::vdbe::exec::{PagerRef, StepResult, VdbeEnv, VdbeExec};
use crate::vm::vdbe::mem::{MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, Mem};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

use super::QueryResult;

/// Convert a result register to a [`Value`].
fn mem_to_value(m: &Mem) -> Value {
    let f = m.flags;
    if f & MEM_NULL != 0 {
        Value::Null
    } else if f & (MEM_INT | MEM_INTREAL) != 0 {
        Value::Integer(m.i)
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

impl Connection {
    /// Route supported statements to the VM (see the module docs).
    pub fn set_use_vm(&self, on: bool) {
        self.use_vm.set(on);
    }

    /// Whether statements are routed to the VM.
    pub fn use_vm(&self) -> bool {
        vm::vm_enabled(self.use_vm.get())
    }

    /// Compile `stmt` with the VM code generator, if every part is ported.
    fn vm_prepare(&self, stmt: &Statement) -> Option<Vdbe> {
        if !self.attached.is_empty() || self.temp_db.is_some() || self.authorizer.borrow().is_some()
        {
            // Name resolution across schemas and the authorizer are not ported.
            return None;
        }
        if self.ignore_check_constraints && matches!(stmt, Statement::Insert(_)) {
            // SQLITE_IgnoreChecks is not passed to the code generator.
            return None;
        }
        let cookie = self.backend.source().header().schema_cookie;
        let schema = vm::schema::VmSchema::of(&self.schema, cookie).ok()?;
        vm::codegen::sqlite3_prepare(stmt, Rc::clone(&schema)).ok()
    }

    /// Whether `sql` compiles on the VM (so with the VM enabled it runs there
    /// rather than on the legacy executor). Testing aid for the parity suites.
    #[doc(hidden)]
    pub fn vm_compiles(&self, sql: &str) -> bool {
        crate::sql::parse_one(sql).is_ok_and(|s| self.vm_prepare(&s).is_some())
    }

    /// The VM's `EXPLAIN` listing of `stmt`, when it compiles.
    pub(super) fn vm_explain(&self, stmt: &Statement) -> Option<QueryResult> {
        let prog = self.vm_prepare(stmt)?;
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
    pub(super) fn vm_query(&self, sel: &Select, params: &Params) -> Option<Result<QueryResult>> {
        if !self.use_vm() {
            return None;
        }
        let stmt = Statement::Select(sel.clone());
        let prog = self.vm_prepare(&stmt)?;
        let vars = Self::vm_bind(&prog, params);
        let pager = match &self.backend {
            Backend::Write(w) => PagerRef::Read(w.as_ref()),
            Backend::Read(r) => PagerRef::Read(r.as_ref()),
        };
        let mut env = VdbeEnv {
            main: pager,
            vars: &vars,
            last_insert_rowid: &self.last_insert_rowid,
            func_host: Some(self),
        };
        let mut exec = VdbeExec::new(&prog);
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
        Some(r.map(|()| QueryResult {
            columns: prog.a_col_name.clone(),
            rows,
        }))
    }

    /// Run an INSERT / UPDATE / DELETE on the VM, if enabled and compilable.
    /// Returns the number of changed rows.
    pub(super) fn vm_dml(&mut self, stmt: &Statement, params: &Params) -> Option<Result<usize>> {
        if !self.use_vm()
            || self.foreign_keys
            || self.update_hook.borrow().is_some()
            || self.session.borrow().is_some()
        {
            // FK enforcement, the update hook and sessions are legacy-only.
            return None;
        }
        let explicit = match stmt {
            Statement::Insert(_) => false,
            // UPDATE OR <conflict>: OR FAIL / OR ROLLBACK are honoured through
            // the halting OP_Halt's P2 below (update/delete package).
            Statement::Update(u) => !u.returning.is_empty(),
            Statement::Delete(d) => !d.returning.is_empty(),
            _ => return None,
        };
        if explicit {
            return None;
        }
        if !matches!(self.backend, Backend::Write(_)) {
            return None;
        }
        let prog = self.vm_prepare(stmt)?;
        self.stmt_keep_partial.set(false);
        self.stmt_rollback_tx.set(false);
        let vars = Self::vm_bind(&prog, params);
        let last = &self.last_insert_rowid;
        // The pager is borrowed mutably: SQL functions get the connection
        // services through a field-wise view of the connection instead.
        let host = DmlFuncHost {
            last_insert_rowid: last,
            changes: &self.changes,
            total_changes: &self.total_changes,
            rng_state: &self.rng_state,
            case_sensitive_like: self.case_sensitive_like,
            functions: &self.functions,
        };
        let w = match &mut self.backend {
            Backend::Write(w) => w.as_mut(),
            Backend::Read(_) => return None,
        };
        let mut env = VdbeEnv {
            main: PagerRef::Write(w),
            vars: &vars,
            last_insert_rowid: last,
            func_host: Some(&host),
        };
        let mut exec = VdbeExec::new(&prog);
        let mut ret_rows: Vec<Vec<Value>> = Vec::new();
        let r = loop {
            match exec.step(&mut env) {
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
        // RETURNING rows are only kept when the statement succeeded.
        if r.is_ok() && !ret_rows.is_empty() {
            self.returning_rows.borrow_mut().extend(ret_rows);
        }
        Some(r)
    }
}

/// The connection services SQL functions need while a write program runs
/// (functions area): a field-wise view of the [`Connection`], whose pager is
/// mutably borrowed by the program at the same time.
struct DmlFuncHost<'a> {
    last_insert_rowid: &'a core::cell::Cell<i64>,
    changes: &'a core::cell::Cell<i64>,
    total_changes: &'a core::cell::Cell<i64>,
    rng_state: &'a core::cell::Cell<u64>,
    case_sensitive_like: bool,
    functions: &'a alloc::collections::BTreeMap<String, super::ScalarFunction>,
}

impl super::eval::Subqueries for DmlFuncHost<'_> {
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
    fn call_udf(&self, name: &str, args: &[Value]) -> Option<Result<Value>> {
        self.functions.get(name).map(|f| f(args))
    }
}
