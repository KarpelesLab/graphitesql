//! `EXPLAIN QUERY PLAN` for statements the VM compiles: the program is
//! coded with `pParse->explain==2`, so the planner's `OP_Explain` opcodes
//! (`sqlite3WhereExplainOneScan`, `MULTI-INDEX OR`, Bloom filters, …) are
//! emitted, and the plan is read back from them (`sqlite3VdbeList` in
//! `explain==2` mode).
//!
//! The plan lines of SELECT statements are all ported (the WHERE
//! planner's, select.c's `USE TEMP B-TREE FOR …`, compound, CO-ROUTINE /
//! MATERIALIZE, subquery and `count(*)` lines). For INSERT / UPDATE /
//! DELETE, statements whose program shows a construct with an unported
//! plan line are refused, so their plan still comes from the legacy
//! engine.

use crate::error::{Error, Result};
use crate::sql::ast::{self, Statement};
use crate::vm::codegen::{Parse, delete, insert, select, update};
use crate::vm::opcodes::*;
use crate::vm::schema::VmSchema;
use crate::vm::vdbe::{P4, VdbeOp};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// One `EXPLAIN QUERY PLAN` row: `(id, parent, notused, detail)`.
pub type EqpRow = (i32, i32, i32, String);

/// Whether the statement's shape only produces plan lines the planner
/// emits.
fn eqp_shape_ok(stmt: &Statement) -> bool {
    match stmt {
        Statement::Select(_) => true,
        Statement::Delete(d) => d.ctes.is_empty() && d.order_by.is_empty() && d.limit.is_none(),
        Statement::Update(u) => u.ctes.is_empty() && u.order_by.is_empty() && u.limit.is_none(),
        Statement::Insert(i) => {
            i.ctes.is_empty()
                && i.upsert.is_empty()
                && match &i.source {
                    ast::InsertSource::Values(rows) => rows.len() == 1,
                    ast::InsertSource::DefaultValues => true,
                    ast::InsertSource::Select(_) => false,
                }
        }
        _ => false,
    }
}

/// Whether `op` is coded by a construct whose plan line is not ported.
/// (`dml`: the ephemeral tables of two-pass DELETE / UPDATE have no plan
/// line.)
fn op_has_unported_plan_line(op: &VdbeOp, dml: bool) -> bool {
    match op.opcode {
        // A sorter or a temp b-tree (`USE TEMP B-TREE FOR …`), aggregates
        // (the count(*) scan, GROUP BY / DISTINCT temp b-trees), windows.
        OP_SorterOpen | OP_AggStep | OP_AggStep1 | OP_AggFinal | OP_AggValue | OP_AggInverse
        | OP_Count => true,
        // Ephemeral tables other than the RHS of an IN list.
        OP_OpenEphemeral => !dml && op.comment.as_deref() != Some("RHS of IN operator"),
        _ => false,
    }
}

/// Compile `stmt` for `EXPLAIN QUERY PLAN` and return its plan rows.
pub fn sqlite3_prepare_eqp(stmt: &Statement, schema: Rc<VmSchema>) -> Result<Vec<EqpRow>> {
    sqlite3_prepare_eqp_db(stmt, schema, Vec::new(), None)
}

/// [`sqlite3_prepare_eqp`] with the other databases of the connection
/// (`db->aDb[1..]`: TEMP and the attached ones).
pub fn sqlite3_prepare_eqp_db(
    stmt: &Statement,
    schema: Rc<VmSchema>,
    a_db: Vec<crate::vm::codegen::VmDb>,
    like_case: Option<bool>,
) -> Result<Vec<EqpRow>> {
    if !eqp_shape_ok(stmt) {
        return Err(Error::Unsupported("vm: EXPLAIN QUERY PLAN of this shape"));
    }
    let mut p = Parse::new(schema);
    // PRAGMA case_sensitive_like's `like` (PrepareCtx::like_case).
    p.vars.like_case = like_case;
    if !a_db.is_empty() {
        p.vars.a_db = Some(Rc::new(a_db));
    }
    p.explain = 2;
    match stmt {
        Statement::Select(s) => select::sqlite3_select_stmt(&mut p, s)?,
        Statement::Insert(i) => insert::sqlite3_insert(&mut p, i)?,
        Statement::Delete(d) => delete::sqlite3_delete_from(&mut p, d)?,
        Statement::Update(u) => update::sqlite3_update(&mut p, u)?,
        _ => return Err(Error::Unsupported("vm: statement kind not ported")),
    }
    let eqp_ephemeral = core::mem::take(&mut p.sq.eqp_ephemeral);
    let v = p.finish_coding()?;
    let dml = matches!(stmt, Statement::Delete(_) | Statement::Update(_));
    let is_select = matches!(stmt, Statement::Select(_));
    // The RIGHT JOIN match table (followed by its 64K Bloom filter blob)
    // has no plan line of its own.
    let rj_match = |i: usize| {
        v.a_op[i].opcode == OP_OpenEphemeral
            && v.a_op
                .get(i + 1)
                .is_some_and(|n| n.opcode == OP_Blob && n.p1 == 65536)
    };
    // Subqueries area: ephemeral tables whose plan lines are ported.
    let eqp_ok = |i: usize| eqp_ephemeral.contains(&(i as i32));
    if !is_select
        && v.a_op
            .iter()
            .enumerate()
            .any(|(i, op)| !rj_match(i) && !eqp_ok(i) && op_has_unported_plan_line(op, dml))
    {
        return Err(Error::Unsupported("vm: EXPLAIN QUERY PLAN line not ported"));
    }
    Ok(v.a_op
        .iter()
        .filter(|op| op.opcode == OP_Explain)
        .map(|op| {
            let z = match &op.p4 {
                P4::Dynamic(b) => String::from_utf8_lossy(b).into_owned(),
                _ => String::new(),
            };
            (op.p1, op.p2, op.p3, z)
        })
        .collect())
}
