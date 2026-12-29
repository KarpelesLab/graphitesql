//! SQLite's resolve-time expression-depth check (`SQLITE_LIMIT_EXPR_DEPTH`
//! across nested subqueries).
//!
//! The parser already refuses any single expression taller than the limit (see
//! [`ParseLimits`](crate::sql::parser::ParseLimits)). SQLite applies the limit a
//! second time while resolving names: `sqlite3ResolveExprNames` adds the height
//! of each expression it walks to `Parse.nHeight` and checks the running total,
//! and since the walk descends into the subqueries inside that expression, the
//! effective budget of a nested subquery is the limit minus the heights of all
//! of its enclosing expressions. That is what caps `(SELECT (SELECT … 1))`
//! nesting at a few dozen levels. [`check_statement`] reproduces that sum.

use crate::error::{Error, Result};
use crate::sql::ast::{
    Expr, FromClause, InsertSource, ResultColumn, Select, Statement, UpsertAction, walk_shallow,
};
use alloc::format;
use alloc::vec::Vec;

/// Run the accumulated-height check over a parsed statement. `limit <= 0`
/// disables it.
pub(crate) fn check_statement(stmt: &Statement, limit: i32) -> Result<()> {
    if limit <= 0 {
        return Ok(());
    }
    let c = Checker {
        limit: limit as u32,
    };
    match stmt {
        Statement::Select(sel) => c.select(sel, 0),
        Statement::Insert(ins) => {
            for cte in &ins.ctes {
                c.select(&cte.select, 0)?;
            }
            match &ins.source {
                InsertSource::Values(rows) => {
                    for e in rows.iter().flatten() {
                        c.root(e, 0)?;
                    }
                }
                InsertSource::Select(sel) => c.select(sel, 0)?,
                InsertSource::DefaultValues => {}
            }
            for u in &ins.upsert {
                if let Some(w) = &u.target_where {
                    c.root(w, 0)?;
                }
                if let UpsertAction::Update {
                    assignments,
                    where_clause,
                } = &u.action
                {
                    for (_, e) in assignments {
                        c.root(e, 0)?;
                    }
                    for (_, sel) in &u.row_assignments {
                        c.select(sel, 0)?;
                    }
                    if let Some(w) = where_clause {
                        c.root(w, 0)?;
                    }
                }
            }
            c.columns(&ins.returning, 0)
        }
        Statement::Update(upd) => {
            for cte in &upd.ctes {
                c.select(&cte.select, 0)?;
            }
            if let Some(from) = &upd.from {
                c.from(from, 0)?;
            }
            for (_, e) in &upd.assignments {
                c.root(e, 0)?;
            }
            for (_, sel) in &upd.row_assignments {
                c.select(sel, 0)?;
            }
            for e in upd.where_clause.iter().chain(&upd.limit).chain(&upd.offset) {
                c.root(e, 0)?;
            }
            for o in &upd.order_by {
                c.root(&o.expr, 0)?;
            }
            c.columns(&upd.returning, 0)
        }
        Statement::Delete(del) => {
            for cte in &del.ctes {
                c.select(&cte.select, 0)?;
            }
            for e in del.where_clause.iter().chain(&del.limit).chain(&del.offset) {
                c.root(e, 0)?;
            }
            for o in &del.order_by {
                c.root(&o.expr, 0)?;
            }
            c.columns(&del.returning, 0)
        }
        _ => Ok(()),
    }
}

struct Checker {
    limit: u32,
}

impl Checker {
    /// Resolve a query whose enclosing expressions total `acc` in height.
    fn select(&self, sel: &Select, acc: u32) -> Result<()> {
        for cte in &sel.ctes {
            self.select(&cte.select, acc)?;
        }
        for arm in core::iter::once(sel).chain(sel.compound.iter().map(|(_, s)| s)) {
            if let Some(from) = &arm.from {
                self.from(from, acc)?;
            }
            self.columns(&arm.columns, acc)?;
            for e in arm
                .where_clause
                .iter()
                .chain(&arm.group_by)
                .chain(&arm.having)
            {
                self.root(e, acc)?;
            }
        }
        for o in &sel.order_by {
            self.root(&o.expr, acc)?;
        }
        for e in sel.limit.iter().chain(&sel.offset) {
            self.root(e, acc)?;
        }
        Ok(())
    }

    fn from(&self, from: &FromClause, acc: u32) -> Result<()> {
        for tr in core::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)) {
            if let Some(sub) = &tr.subquery {
                self.select(sub, acc)?;
            }
            for a in tr.tvf_args.iter().flatten() {
                self.root(a, acc)?;
            }
        }
        for on in from.joins.iter().filter_map(|j| j.on.as_ref()) {
            self.root(on, acc)?;
        }
        Ok(())
    }

    fn columns(&self, cols: &[ResultColumn], acc: u32) -> Result<()> {
        for rc in cols {
            if let ResultColumn::Expr { expr, .. } = rc {
                self.root(expr, acc)?;
            }
        }
        Ok(())
    }

    /// Resolve one top-level expression: its height joins the running total,
    /// which then bounds every subquery inside it.
    fn root(&self, e: &Expr, acc: u32) -> Result<()> {
        let total = acc.saturating_add(expr_height(e));
        if total > self.limit {
            return Err(Error::Parse(format!(
                "Expression tree is too large (maximum depth {})",
                self.limit
            )));
        }
        let mut subs: Vec<&Select> = Vec::new();
        walk_shallow(e, &mut |n| match n {
            Expr::Subquery(s)
            | Expr::Exists { select: s, .. }
            | Expr::InSelect { select: s, .. } => subs.push(s),
            _ => {}
        });
        for s in subs {
            self.select(s, total)?;
        }
        Ok(())
    }
}

/// The height SQLite gives the tree it builds for `e` (`Expr.nHeight`):
/// leaves are 1, parentheses add nothing, and every other node is one more
/// than its tallest operand (a subquery counts its own `heightOfSelect`).
/// Computed without native recursion over the expression itself.
pub(crate) fn expr_height(e: &Expr) -> u32 {
    let mut work: Vec<(&Expr, bool)> = alloc::vec![(e, false)];
    let mut vals: Vec<u32> = Vec::new();
    while let Some((n, expanded)) = work.pop() {
        if !expanded {
            work.push((n, true));
            let start = work.len();
            n.for_each_child(|c| work.push((c, false)));
            work[start..].reverse();
            continue;
        }
        let mut count = 0;
        n.for_each_child(|_| count += 1);
        let kids = vals.split_off(vals.len() - count);
        let max = kids.iter().copied().max().unwrap_or(0);
        let h = match n {
            Expr::Paren(_) => max,
            // (A literal leaf.)
            Expr::Cast { .. } if crate::sql::parser::hex_carrier(n).is_some() => 1,
            // A parse-time fold (an integer leaf).
            Expr::IsNull { .. } if crate::sql::parser::is_folded_int(n).is_some() => 1,
            Expr::FalseAnd { .. } => 1,
            Expr::Column {
                schema: Some(_), ..
            } => 3,
            Expr::Column { table: Some(_), .. } => 2,
            Expr::Subquery(s) | Expr::Exists { select: s, .. } => select_height(s) + 1,
            Expr::InSelect {
                select, negated, ..
            } => max.max(select_height(select)) + 1 + u32::from(*negated),
            Expr::InList {
                expr,
                list,
                negated,
                ..
            } => {
                let lh = kids[0];
                let eh = kids[1..].iter().copied().max().unwrap_or(0);
                let mut has_func = false;
                walk_shallow(expr, &mut |x| {
                    has_func |= matches!(x, Expr::Function { .. })
                });
                let h = match list.as_slice() {
                    [] if has_func => lh.max(1) + 1,
                    [] => 1,
                    [e] if !matches!(**expr, Expr::RowValue(_)) && in_rhs_is_constant(e) => {
                        lh.max(eh + 1) + 1
                    }
                    [Expr::Subquery(_)] => lh.max(eh - 1) + 1,
                    _ => lh.max(eh) + 1,
                };
                h + u32::from(*negated)
            }
            Expr::Between { negated, .. } => max + 1 + u32::from(*negated),
            _ => max + 1,
        };
        vals.push(h);
    }
    vals.pop().unwrap_or(1)
}

/// SQLite's `heightOfSelect`: the tallest result / `WHERE` / `GROUP BY` /
/// `HAVING` / `ORDER BY` / `LIMIT` expression of any arm (not `FROM`).
fn select_height(sel: &Select) -> u32 {
    let mut h = 0;
    for arm in core::iter::once(sel).chain(sel.compound.iter().map(|(_, s)| s)) {
        for rc in &arm.columns {
            if let ResultColumn::Expr { expr, .. } = rc {
                h = h.max(expr_height(expr));
            }
        }
        for e in arm
            .where_clause
            .iter()
            .chain(&arm.group_by)
            .chain(&arm.having)
        {
            h = h.max(expr_height(e));
        }
    }
    for o in &sel.order_by {
        h = h.max(expr_height(&o.expr));
    }
    for e in sel.limit.iter().chain(&sel.offset) {
        h = h.max(expr_height(e));
    }
    h
}

/// Whether a lone `IN (e)` element is one SQLite rewrites to `x == +e`
/// (`sqlite3ExprIsConstant`, with no `COLLATE`): no column reference, no
/// subquery, no `COLLATE`.
pub(crate) fn in_rhs_is_constant(e: &Expr) -> bool {
    let mut ok = true;
    walk_shallow(e, &mut |n| {
        if matches!(
            n,
            Expr::Column { .. }
                | Expr::Collate { .. }
                | Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSelect { .. }
        ) {
            ok = false;
        }
    });
    ok
}
