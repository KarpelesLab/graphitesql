//! `EXPLAIN QUERY PLAN` for statements the VM compiles: the program is
//! coded with `pParse->explain==2`, so the planner's `OP_Explain` opcodes
//! (`sqlite3WhereExplainOneScan`, `MULTI-INDEX OR`, Bloom filters, …) are
//! emitted, and the plan is read back from them (`sqlite3VdbeList` in
//! `explain==2` mode).
//!
//! Every plan line is ported (the WHERE planner's, select.c's `USE TEMP
//! B-TREE FOR …`, compound, CO-ROUTINE / MATERIALIZE, subquery,
//! `count(*)` and VALUES lines), for queries and DML alike.

use crate::error::Result;
use crate::sql::ast::Statement;
use crate::vm::codegen::{Parse, delete, insert, select, update};
use crate::vm::opcodes::*;
use crate::vm::schema::VmSchema;
use crate::vm::vdbe::P4;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// One `EXPLAIN QUERY PLAN` row: `(id, parent, notused, detail)`.
pub type EqpRow = (i32, i32, i32, String);

/// Compile `stmt` for `EXPLAIN QUERY PLAN` and return its plan rows.
pub fn sqlite3_prepare_eqp(stmt: &Statement, schema: Rc<VmSchema>) -> Result<Vec<EqpRow>> {
    sqlite3_prepare_eqp_db(stmt, schema, Vec::new(), None, None)
}

/// [`sqlite3_prepare_eqp`] with the other databases of the connection
/// (`db->aDb[1..]`: TEMP and the attached ones).
pub fn sqlite3_prepare_eqp_db(
    stmt: &Statement,
    schema: Rc<VmSchema>,
    a_db: Vec<crate::vm::codegen::VmDb>,
    like_case: Option<bool>,
    colls: Option<Rc<crate::collation::Collations>>,
) -> Result<Vec<EqpRow>> {
    let mut p = Parse::new(schema);
    // PRAGMA case_sensitive_like's `like` (PrepareCtx::like_case).
    p.vars.like_case = like_case;
    // The connection's collating sequences (PrepareCtx::colls).
    p.vars.colls = colls;
    if !a_db.is_empty() {
        p.vars.a_db = Some(Rc::new(a_db));
    }
    p.explain = 2;
    p.explain_top = 2;
    match stmt {
        Statement::Select(s) => select::sqlite3_select_stmt(&mut p, s)?,
        Statement::Insert(i) => insert::sqlite3_insert(&mut p, i)?,
        Statement::Delete(d) => delete::sqlite3_delete_from(&mut p, d)?,
        Statement::Update(u) => update::sqlite3_update(&mut p, u)?,
        // The DDL statements' plans come from `sqlite3_prepare_ddl` (with
        // `DdlParse::eqp`).
        _ => {
            return Err(crate::vm::codegen::internal_error(
                "EXPLAIN QUERY PLAN of a statement that is not a query or DML",
            ));
        }
    }
    let v = p.finish_coding()?;
    Ok(eqp_rows(&v))
}

/// The `EXPLAIN QUERY PLAN` rows of a program compiled with `explain = 2`:
/// its `OP_Explain` opcodes.
pub fn eqp_rows(v: &crate::vm::vdbe::Vdbe) -> Vec<EqpRow> {
    v.a_op
        .iter()
        .filter(|op| op.opcode == OP_Explain)
        .map(|op| {
            let z = match &op.p4 {
                P4::Dynamic(b) => String::from_utf8_lossy(b).into_owned(),
                _ => String::new(),
            };
            (op.p1, op.p2, op.p3, z)
        })
        .collect()
}
