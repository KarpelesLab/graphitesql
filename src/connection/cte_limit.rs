//! `SQLITE_LIMIT_CTES` enforcement (`too many CTEs`).
//!
//! SQLite checks the limit in `resolveFromTermToCte` each time a `FROM` term
//! resolves to a common table expression, comparing it against `Parse.nTab` —
//! the number of VDBE cursors allocated so far while expanding the statement.
//! That count is what this module reproduces: a pre-order walk in
//! `selectExpander` order, where each SELECT first assigns a cursor to every
//! `FROM` item (recursively into derived tables), then expands its items in
//! order (a derived table, a CTE body — after the check — or a view body), and
//! then walks the subqueries inside its expressions. Compound arms are visited
//! last-arm-first, as SQLite's `pPrior` chain is. A recursive CTE allocates its
//! queue cursor before the check.

use crate::error::{Error, Result};
use crate::sql::ast::{Cte, Expr, ResultColumn, Select, TableRef};
use alloc::vec::Vec;

/// Run the `too many CTEs` check over a top-level `SELECT`. `limit <= 0`
/// disables it. `view` returns the body of a view by name (or `None`).
pub(super) fn check(sel: &Select, limit: i32, view: &dyn Fn(&str) -> Option<Select>) -> Result<()> {
    // Without a WITH in the statement only a view body could hold a CTE; at
    // the default limit that would need tens of thousands of cursors, so skip
    // the walk then.
    let default = crate::limits::DEFAULTS[crate::limits::CTES as usize];
    if limit <= 0 || (limit >= default && !uses_cte(sel)) {
        return Ok(());
    }
    let mut w = Walker {
        n_tab: 0,
        limit: limit as usize,
        view,
        scopes: Vec::new(),
        view_depth: 0,
        expanding: Vec::new(),
    };
    w.select(sel, false)
}

/// Run the `too many CTEs` check over an `INSERT` / `UPDATE` / `DELETE`.
///
/// SQLite resolves a DML statement's expressions — and the `WITH` clause in
/// front of it — through the same CTE expander as a query. An `UPDATE` or
/// `DELETE` has already given its target table a cursor by then (and an
/// `UPDATE … FROM` its extra sources); an `INSERT`'s source query or `VALUES`
/// rows are expanded before the target is opened. The statement is modelled as
/// an equivalent query and checked with [`check`].
pub(super) fn check_dml(
    stmt: &crate::sql::ast::Statement,
    limit: i32,
    view: &dyn Fn(&str) -> Option<Select>,
) -> Result<()> {
    use crate::sql::ast::{FromClause, InsertSource, Join, JoinKind, Statement};
    // The target takes a cursor but is never a CTE or view: a schema-qualified
    // empty name matches neither.
    let target = || TableRef {
        name: alloc::string::String::new(),
        schema: Some(alloc::string::String::new()),
        alias: None,
        subquery: None,
        index_hint: None,
        tvf_args: None,
    };
    let column = |e: &Expr| ResultColumn::Expr {
        expr: e.clone(),
        alias: None,
        source: None,
    };
    let empty = || Select {
        ctes: Vec::new(),
        compound: Vec::new(),
        distinct: false,
        columns: Vec::new(),
        from: None,
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        window_defs: Vec::new(),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        values_rows: 0,
        wildcard_spans: Vec::new(),
        order_by_spans: Vec::new(),
        group_by_spans: Vec::new(),
        ..Default::default()
    };
    let sel = match stmt {
        Statement::Insert(ins) => {
            if ins.ctes.is_empty() {
                return Ok(());
            }
            match &ins.source {
                InsertSource::Select(s) => {
                    let mut s = (**s).clone();
                    let mut ctes = ins.ctes.clone();
                    ctes.append(&mut s.ctes);
                    s.ctes = ctes;
                    s
                }
                InsertSource::Values(rows) => {
                    let mut s = empty();
                    s.ctes = ins.ctes.clone();
                    s.columns = rows.iter().flatten().map(column).collect();
                    s
                }
                InsertSource::DefaultValues => return Ok(()),
            }
        }
        Statement::Update(upd) => {
            if upd.ctes.is_empty() {
                return Ok(());
            }
            let mut s = empty();
            s.ctes = upd.ctes.clone();
            let mut joins = Vec::new();
            if let Some(f) = &upd.from {
                for t in core::iter::once(&f.first).chain(f.joins.iter().map(|j| &j.table)) {
                    joins.push(Join {
                        kind: JoinKind::Inner,
                        table: t.clone(),
                        on: None,
                        natural: false,
                        using: Vec::new(),
                        cross: false,
                    });
                }
                for j in &f.joins {
                    s.columns.extend(j.on.iter().map(column));
                }
            }
            s.from = Some(FromClause {
                first: target(),
                joins,
            });
            s.columns
                .extend(upd.assignments.iter().map(|(_, e)| column(e)));
            for (_, sub) in &upd.row_assignments {
                s.columns.push(column(&Expr::Subquery(sub.clone())));
            }
            s.where_clause = upd.where_clause.clone();
            s
        }
        Statement::Delete(del) => {
            if del.ctes.is_empty() {
                return Ok(());
            }
            let mut s = empty();
            s.ctes = del.ctes.clone();
            s.from = Some(FromClause {
                first: target(),
                joins: Vec::new(),
            });
            s.where_clause = del.where_clause.clone();
            s
        }
        _ => return Ok(()),
    };
    check(&sel, limit, view)
}

/// Whether the statement mentions a `WITH` anywhere (else no check can fire).
fn uses_cte(sel: &Select) -> bool {
    if !sel.ctes.is_empty() {
        return true;
    }
    let mut found = false;
    each_subselect(sel, &mut |s| found |= uses_cte(s));
    found
}

/// Call `f` on every SELECT nested directly in `sel` (derived tables, compound
/// arms, expression subqueries), without descending further.
fn each_subselect(sel: &Select, f: &mut dyn FnMut(&Select)) {
    for (_, arm) in &sel.compound {
        f(arm);
    }
    if let Some(from) = &sel.from {
        for tr in core::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)) {
            if let Some(s) = &tr.subquery {
                f(s);
            }
        }
    }
    let mut exprs = arm_exprs(sel);
    if !sel.compound.is_empty() {
        exprs.extend(sel.order_by.iter().map(|o| &o.expr));
        exprs.extend(sel.limit.iter().chain(sel.offset.iter()));
    }
    for e in exprs {
        expr_subselects(e, f);
    }
    for cte in &sel.ctes {
        f(&cte.select);
    }
}

/// The expressions of one compound arm, in SQLite's walk order.
fn arm_exprs(sel: &Select) -> Vec<&Expr> {
    let mut v: Vec<&Expr> = Vec::new();
    for rc in &sel.columns {
        if let ResultColumn::Expr { expr, .. } = rc {
            v.push(expr);
        }
    }
    v.extend(sel.where_clause.iter());
    if let Some(from) = &sel.from {
        v.extend(from.joins.iter().filter_map(|j| j.on.as_ref()));
    }
    v.extend(sel.group_by.iter());
    v.extend(sel.having.iter());
    // On a compound's first arm these are the whole compound's ORDER BY /
    // LIMIT, which belong to the head (last) arm instead.
    if sel.compound.is_empty() {
        v.extend(sel.order_by.iter().map(|o| &o.expr));
        v.extend(sel.limit.iter());
        v.extend(sel.offset.iter());
    }
    v
}

fn expr_subselects(e: &Expr, f: &mut dyn FnMut(&Select)) {
    super::walk::visit(e, &mut |n| match n {
        Expr::Subquery(s) | Expr::Exists { select: s, .. } | Expr::InSelect { select: s, .. } => {
            f(s)
        }
        _ => {}
    });
}

struct Walker<'a> {
    n_tab: usize,
    limit: usize,
    view: &'a dyn Fn(&str) -> Option<Select>,
    /// In-scope `WITH` lists, innermost last.
    scopes: Vec<Vec<Cte>>,
    /// Guards against a (corrupt) self-referencing view.
    view_depth: usize,
    /// CTEs whose bodies are being expanded: a reference to one of them is the
    /// recursive self-reference, which already has its cursor (`iRecTab`) and
    /// is not resolved again.
    expanding: Vec<alloc::string::String>,
}

impl Walker<'_> {
    fn find_cte(&self, name: &str) -> Option<Cte> {
        self.scopes.iter().rev().find_map(|s| {
            s.iter()
                .find(|c| c.name.eq_ignore_ascii_case(name))
                .cloned()
        })
    }

    /// Expand a whole (possibly compound) SELECT. `preassigned` is set for a
    /// derived table, whose head arm's FROM items already received cursors from
    /// the parent's recursive `sqlite3SrcListAssignCursors`.
    fn select(&mut self, sel: &Select, preassigned: bool) -> Result<()> {
        self.scopes.push(sel.ctes.clone());
        // Compound arms: SQLite's head is the last arm; `pPrior` walks back.
        let mut arms: Vec<&Select> = alloc::vec![sel];
        arms.extend(sel.compound.iter().map(|(_, a)| a));
        let n = arms.len();
        let mut r = Ok(());
        for (i, arm) in arms.into_iter().enumerate().rev() {
            let head = i == n - 1;
            r = self.arm(arm, head && n > 1, sel, preassigned && head);
            if r.is_err() {
                break;
            }
        }
        self.scopes.pop();
        r
    }

    fn is_self_ref(&self, tr: &TableRef) -> bool {
        tr.subquery.is_none()
            && tr.schema.is_none()
            && self
                .expanding
                .iter()
                .any(|n| n.eq_ignore_ascii_case(&tr.name))
    }

    fn assign_cursors(&mut self, tr: &TableRef) {
        if self.is_self_ref(tr) {
            return;
        }
        self.n_tab += 1;
        if let Some(sub) = &tr.subquery {
            for t in from_items(head_arm(sub)) {
                self.assign_cursors(t);
            }
        }
    }

    /// One compound arm (`selectExpander` + its expression walk). `head` is set
    /// for the last arm of a compound, which carries the outer ORDER BY/LIMIT.
    fn arm(&mut self, arm: &Select, head: bool, whole: &Select, preassigned: bool) -> Result<()> {
        let items = from_items(arm);
        if !preassigned {
            for tr in &items {
                self.assign_cursors(tr);
            }
        }
        for tr in &items {
            if let Some(sub) = &tr.subquery {
                self.select(sub, true)?;
            } else if tr.tvf_args.is_some() || self.is_self_ref(tr) {
                // A table-valued function: no expansion.
            } else if tr.schema.is_none()
                && let Some(cte) = self.find_cte(&tr.name)
            {
                if cte_is_recursive(&cte) {
                    self.n_tab += 1;
                }
                if self.n_tab >= self.limit {
                    return Err(Error::Error("too many CTEs".into()));
                }
                self.expanding.push(cte.name.clone());
                let r = self.select(&cte.select, false);
                self.expanding.pop();
                r?;
            } else if self.view_depth < 64
                && let Some(v) = (self.view)(&tr.name)
            {
                self.view_depth += 1;
                let r = self.select(&v, false);
                self.view_depth -= 1;
                r?;
            }
        }
        let mut subs: Vec<Select> = Vec::new();
        let mut exprs = arm_exprs(arm);
        if head {
            // The compound's trailing ORDER BY / LIMIT ride on the head arm.
            exprs.extend(whole.order_by.iter().map(|o| &o.expr));
            exprs.extend(whole.limit.iter());
            exprs.extend(whole.offset.iter());
        }
        for e in exprs {
            expr_subselects(e, &mut |s| subs.push(s.clone()));
        }
        for s in &subs {
            self.select(s, false)?;
        }
        Ok(())
    }
}

/// The head (last) arm of a compound — SQLite's `Select` node for it.
fn head_arm(sel: &Select) -> &Select {
    sel.compound.last().map(|(_, a)| a).unwrap_or(sel)
}

fn from_items(sel: &Select) -> Vec<&TableRef> {
    match &sel.from {
        Some(from) => core::iter::once(&from.first)
            .chain(from.joins.iter().map(|j| &j.table))
            .collect(),
        None => Vec::new(),
    }
}

/// Whether a CTE is recursive by SQLite's rule: its last compound arm is
/// joined by UNION / UNION ALL and names the CTE in its top-level `FROM`.
fn cte_is_recursive(cte: &Cte) -> bool {
    use crate::sql::ast::CompoundOp;
    let refs = |s: &Select| {
        s.from.as_ref().is_some_and(|f| {
            core::iter::once(&f.first)
                .chain(f.joins.iter().map(|j| &j.table))
                .any(|t| t.subquery.is_none() && t.name.eq_ignore_ascii_case(&cte.name))
        })
    };
    cte.select
        .compound
        .last()
        .is_some_and(|(op, a)| matches!(op, CompoundOp::Union | CompoundOp::UnionAll) && refs(a))
}

/// The stored `CREATE VIEW` text of view `name` in `schema`, if any.
pub(super) fn view_sql_in(
    schema: &crate::schema::Schema,
    name: &str,
) -> Option<alloc::string::String> {
    schema
        .objects()
        .iter()
        .find(|o| {
            o.obj_type == crate::schema::ObjectType::View && o.name.eq_ignore_ascii_case(name)
        })
        .and_then(|o| o.sql.clone())
}
