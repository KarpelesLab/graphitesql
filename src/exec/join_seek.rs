//! Equality seeks for the executor's materialized join loops.
//!
//! A join loop that tests every (outer, inner) row pair against its `ON`
//! predicate is quadratic. When the predicate carries an equality conjunct
//! between an inner-table column and an outer column, an [`EqIndex`] over the
//! inner rows narrows each outer row's inner scan to the rows that can satisfy
//! that equality. The candidates are a superset of the true matches, visited in
//! the inner row order, and the full predicate is still evaluated on each one —
//! so the result (rows *and* their order) is unchanged; only rows that could
//! never match are skipped.

use crate::exec::eval::{self, Affinity, ColumnInfo, EvalCtx};
use crate::exec::vdbe::{EqIndex, side_comparison_affinity};
use crate::sql::ast::{BinaryOp, Expr};
use crate::value::Collation;

/// A planned equality seek: probe with the outer row's column `outer_col`
/// (after `probe_aff`) into an index over the inner rows' column `inner_col`.
pub(crate) struct JoinSeek {
    /// Column index of the probe value in the outer (left) row.
    pub outer_col: usize,
    /// Column index of the indexed value in the inner (right) row.
    pub inner_col: usize,
    /// Comparison affinity applied to the probe value.
    pub probe_aff: Option<Affinity>,
    /// Comparison affinity applied to the inner column value.
    pub col_aff: Option<Affinity>,
    /// The comparison's collating sequence.
    pub coll: Collation,
}

impl JoinSeek {
    /// Build the lookup index over the inner rows.
    pub(crate) fn index(&self, inner_rows: &[alloc::vec::Vec<crate::value::Value>]) -> EqIndex {
        EqIndex::build(inner_rows, self.inner_col, self.col_aff, self.coll)
    }
}

/// The first column of `cols` that an unqualified-schema `Column` reference
/// resolves to, mirroring the tree-walker's first-match resolution. `None` for a
/// rowid alias or schema-qualified reference (resolved by other rules) or an
/// unknown name.
fn resolve(e: &Expr, cols: &[ColumnInfo]) -> Option<usize> {
    let Expr::Column {
        schema: None,
        table,
        column,
        ..
    } = e
    else {
        return None;
    };
    if eval::is_rowid_alias(column) {
        return None;
    }
    cols.iter().position(|c| {
        c.name.eq_ignore_ascii_case(column)
            && table
                .as_deref()
                .is_none_or(|t| c.table.eq_ignore_ascii_case(t))
    })
}

fn unparen(e: &Expr) -> &Expr {
    match e {
        Expr::Paren(x) => unparen(x),
        _ => e,
    }
}

/// Plan an equality seek for a join step whose combined row is `outer ++ inner`
/// (`n_outer` outer columns): find a top-level `AND` conjunct of `on` of the
/// form `inner_col = outer_col` (either order, both bare columns, as resolved
/// by `ctx` over the combined columns). Affinities and collation are derived
/// exactly as the tree-walker's `=` derives them. `None` when there is none.
pub(crate) fn plan_on_seek(on: &Expr, n_outer: usize, ctx: &EvalCtx) -> Option<JoinSeek> {
    match on {
        Expr::Paren(e) => return plan_on_seek(e, n_outer, ctx),
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            return plan_on_seek(left, n_outer, ctx).or_else(|| plan_on_seek(right, n_outer, ctx));
        }
        _ => {}
    }
    let Expr::Binary {
        op: BinaryOp::Eq,
        left,
        right,
    } = on
    else {
        return None;
    };
    let li = resolve(unparen(left), ctx.columns)?;
    let ri = resolve(unparen(right), ctx.columns)?;
    let la = eval::expr_affinity(left, ctx);
    let ra = eval::expr_affinity(right, ctx);
    let coll = eval::resolve_collation(left, right, ctx);
    if matches!(coll, Collation::Custom(_)) {
        return None;
    }
    let (outer, inner, oa, ia) = if li < n_outer && ri >= n_outer {
        (li, ri, la, ra)
    } else if ri < n_outer && li >= n_outer {
        (ri, li, ra, la)
    } else {
        return None;
    };
    Some(JoinSeek {
        outer_col: outer,
        inner_col: inner - n_outer,
        probe_aff: side_comparison_affinity(oa, ia),
        col_aff: side_comparison_affinity(ia, oa),
        coll,
    })
}
