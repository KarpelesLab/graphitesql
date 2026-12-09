//! Window-function support helpers: expression walking and frame math.
//!
//! The executor ([`super::Connection`]) computes each window function over the
//! post-`WHERE` rows, appends the results as synthetic columns, and rewrites the
//! projection to reference them. This module holds the dependency-free pieces:
//! collecting/replacing window expressions in a `SELECT`, and the default-frame
//! bounds within an ordered partition.

use crate::sql::ast::Expr;

/// Walk every sub-expression of `e` (pre-order), applying `f`. Does **not**
/// descend into nested `SELECT`s (subqueries handle their own windows).
pub fn visit(e: &Expr, f: &mut impl FnMut(&Expr)) {
    f(e);
    match e {
        Expr::Unary { expr, .. } => visit(expr, f),
        Expr::Binary { left, right, .. } => {
            visit(left, f);
            visit(right, f);
        }
        Expr::Function { args, .. } => {
            for a in args {
                visit(a, f);
            }
        }
        Expr::IsNull { expr, .. } => visit(expr, f),
        Expr::InList { expr, list, .. } => {
            visit(expr, f);
            for a in list {
                visit(a, f);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            visit(expr, f);
            visit(low, f);
            visit(high, f);
        }
        Expr::Case {
            operand,
            when_then,
            else_result,
        } => {
            if let Some(o) = operand {
                visit(o, f);
            }
            for (w, t) in when_then {
                visit(w, f);
                visit(t, f);
            }
            if let Some(el) = else_result {
                visit(el, f);
            }
        }
        Expr::Cast { expr, .. } => visit(expr, f),
        Expr::Paren(inner) => visit(inner, f),
        Expr::RowValue(items) => {
            for it in items {
                visit(it, f);
            }
        }
        Expr::Collate { expr, .. } => visit(expr, f),
        Expr::InSelect { expr, .. } => visit(expr, f),
        _ => {}
    }
}
