//! Index seeks driven by correlated (outer-row) values.
//!
//! A correlated subquery such as `(SELECT count(*) FROM t2 WHERE t2.b = t.b)`
//! runs once per outer row. Its `t.b` is fixed for each run, so — exactly as
//! SQLite does — the inner table can be *seeked* on `t2.b` instead of scanned.
//! The single-table seek planner only recognizes literal/parameter operands, so
//! this module binds each eligible outer column reference to its current value
//! (as a literal) in a copy of the `WHERE` used only to *plan the seek*. The rows
//! the seek returns are still filtered by the original `WHERE` (with the outer
//! reference resolved normally), so the seek only has to be a superset.
//!
//! A reference is bound only where a seek is sound for SQLite's comparison
//! semantics: the comparison is a top-level `AND` conjunct `inner_col <op>
//! outer_col` (either order), neither side carries an explicit `COLLATE`, the two
//! columns share a collation, and the affinities admit an index seek
//! (`index_seek_affinity_ok` — a numeric comparison needs a numeric inner
//! column, since the seek key is the outer value coerced to the inner column's
//! affinity).

use super::{Connection, col_index, index_seek_affinity_ok, value_to_literal_expr};
use crate::exec::eval::{self, Affinity, ColumnInfo};
use crate::sql::ast::{BinaryOp, Expr};
use crate::value::{Collation, Value};
use alloc::boxed::Box;

impl Connection {
    /// The current value, affinity and collation of the outer-scope column
    /// `table.name` (innermost frame first), mirroring `resolve_outer`.
    pub(super) fn outer_column(
        &self,
        table: Option<&str>,
        name: &str,
    ) -> Option<(Value, Affinity, Collation)> {
        let scope = self.outer_scope.borrow();
        for frame in scope.iter().rev() {
            if eval::is_rowid_alias(name) {
                let qualifies = table.is_none_or(|t| {
                    frame
                        .columns
                        .iter()
                        .any(|c| c.table.eq_ignore_ascii_case(t))
                });
                let has_real = frame.columns.iter().any(|c| {
                    c.name.eq_ignore_ascii_case(name)
                        && table.is_none_or(|t| c.table.eq_ignore_ascii_case(t))
                });
                if qualifies
                    && !has_real
                    && let Some(r) = frame.rowid
                {
                    return Some((Value::Integer(r), Affinity::Integer, Collation::Binary));
                }
            }
            for (i, col) in frame.columns.iter().enumerate() {
                if col.name.eq_ignore_ascii_case(name)
                    && table.is_none_or(|t| col.table.eq_ignore_ascii_case(t))
                {
                    return Some((frame.row[i].clone(), col.affinity, col.collation));
                }
            }
        }
        None
    }

    /// A copy of `where_expr` with every seek-eligible outer column reference
    /// (see the module docs) replaced by its current value, or `None` when there
    /// is no outer scope or nothing was bound. For seek planning only.
    pub(super) fn bind_outer_seek_refs(
        &self,
        where_expr: &Expr,
        inner: &[ColumnInfo],
    ) -> Option<Expr> {
        if self.outer_scope.borrow().is_empty() {
            return None;
        }
        let mut changed = false;
        let out = self.bind_conjuncts(where_expr, inner, &mut changed);
        changed.then_some(out)
    }

    fn bind_conjuncts(&self, e: &Expr, inner: &[ColumnInfo], changed: &mut bool) -> Expr {
        match e {
            Expr::Paren(x) => Expr::Paren(Box::new(self.bind_conjuncts(x, inner, changed))),
            Expr::Binary {
                op: BinaryOp::And,
                left,
                right,
            } => Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(self.bind_conjuncts(left, inner, changed)),
                right: Box::new(self.bind_conjuncts(right, inner, changed)),
            },
            Expr::Binary {
                op:
                    op @ (BinaryOp::Eq | BinaryOp::Lt | BinaryOp::LtEq | BinaryOp::Gt | BinaryOp::GtEq),
                left,
                right,
            } => {
                if let Some(v) = self.bindable_outer(right, left, inner) {
                    *changed = true;
                    Expr::Binary {
                        op: *op,
                        left: left.clone(),
                        right: Box::new(value_to_literal_expr(v)),
                    }
                } else if let Some(v) = self.bindable_outer(left, right, inner) {
                    *changed = true;
                    Expr::Binary {
                        op: *op,
                        left: Box::new(value_to_literal_expr(v)),
                        right: right.clone(),
                    }
                } else {
                    e.clone()
                }
            }
            _ => e.clone(),
        }
    }

    /// The value to bind for `outer` when it is an outer column reference
    /// compared against the inner column `inner_side` under seek-safe rules.
    fn bindable_outer(
        &self,
        outer: &Expr,
        inner_side: &Expr,
        inner: &[ColumnInfo],
    ) -> Option<Value> {
        let Expr::Column {
            schema: None,
            table,
            column,
            ..
        } = outer
        else {
            return None;
        };
        // A reference the inner table resolves is not an outer reference.
        if col_index(outer, inner).is_some()
            || (eval::is_rowid_alias(column) && table.is_none())
            || table
                .as_deref()
                .is_some_and(|t| inner.iter().any(|c| c.table.eq_ignore_ascii_case(t)))
        {
            return None;
        }
        let ic = col_index(inner_side, inner)?;
        let (v, oaff, ocoll) = self.outer_column(table.as_deref(), column)?;
        let icol = &inner[ic];
        (index_seek_affinity_ok(oaff, icol.affinity) && ocoll == icol.collation).then_some(v)
    }
}
