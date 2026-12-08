//! The authorizer's `SQLITE_FUNCTION` action: SQLite consults the authorizer
//! for every SQL function call it resolves (arg1 `NULL`, arg2 the function
//! name, database `NULL`), and a `SQLITE_DENY` fails the statement with
//! `not authorized to use function: NAME`. Since 3.54 the functions in a column
//! `DEFAULT` are authorized when the table is created and again whenever an
//! `INSERT` actually uses that default — not when the schema is loaded.

use super::{Connection, window};
use crate::error::{Error, Result};
use crate::sql::ast::{
    ColumnConstraint, Expr, InsertSource, ResultColumn, Select, Statement, UpsertAction,
};
use alloc::string::String;
use alloc::vec::Vec;

/// Append the name of every function call in `e` (pre-order), descending into
/// nested subqueries.
fn expr_fns(e: &Expr, out: &mut Vec<String>) {
    window::visit(e, &mut |n| match n {
        Expr::Function { name, .. } => out.push(name.to_ascii_lowercase()),
        Expr::Subquery(s) | Expr::Exists { select: s, .. } | Expr::InSelect { select: s, .. } => {
            select_fns(s, out)
        }
        _ => {}
    });
}

fn result_fns(cols: &[ResultColumn], out: &mut Vec<String>) {
    for rc in cols {
        if let ResultColumn::Expr { expr, .. } = rc {
            expr_fns(expr, out);
        }
    }
}

fn select_fns(sel: &Select, out: &mut Vec<String>) {
    for cte in &sel.ctes {
        select_fns(&cte.select, out);
    }
    let arms = core::iter::once(sel).chain(sel.compound.iter().map(|(_, a)| a));
    for arm in arms {
        if let Some(from) = &arm.from {
            for tr in core::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)) {
                if let Some(s) = &tr.subquery {
                    select_fns(s, out);
                }
                for a in tr.tvf_args.iter().flatten() {
                    expr_fns(a, out);
                }
            }
        }
        result_fns(&arm.columns, out);
        for e in arm.where_clause.iter() {
            expr_fns(e, out);
        }
        if let Some(from) = &arm.from {
            for on in from.joins.iter().filter_map(|j| j.on.as_ref()) {
                expr_fns(on, out);
            }
        }
        for e in arm.group_by.iter().chain(arm.having.iter()) {
            expr_fns(e, out);
        }
    }
    for o in &sel.order_by {
        expr_fns(&o.expr, out);
    }
    for e in sel.limit.iter().chain(sel.offset.iter()) {
        expr_fns(e, out);
    }
}

impl Connection {
    /// The functions a statement calls, in resolution order, including those in
    /// column `DEFAULT`s it creates or (for `INSERT`) falls back on.
    fn statement_functions(&self, stmt: &Statement) -> Vec<String> {
        let mut out = Vec::new();
        match stmt {
            Statement::Select(s) => select_fns(s, &mut out),
            Statement::Insert(ins) => {
                for cte in &ins.ctes {
                    select_fns(&cte.select, &mut out);
                }
                match &ins.source {
                    InsertSource::Values(rows) => {
                        for e in rows.iter().flatten() {
                            expr_fns(e, &mut out);
                        }
                    }
                    InsertSource::Select(s) => select_fns(s, &mut out),
                    InsertSource::DefaultValues => {}
                }
                for u in &ins.upsert {
                    for e in u.target_where.iter() {
                        expr_fns(e, &mut out);
                    }
                    if let UpsertAction::Update {
                        assignments,
                        where_clause,
                        ..
                    } = &u.action
                    {
                        for (_, e) in assignments {
                            expr_fns(e, &mut out);
                        }
                        for e in where_clause.iter() {
                            expr_fns(e, &mut out);
                        }
                    }
                }
                result_fns(&ins.returning, &mut out);
                // A column the INSERT leaves out takes its DEFAULT, whose
                // functions are authorized now (3.54+).
                if let Ok(meta) = self.table_meta(&ins.table, None) {
                    for (i, col) in meta.columns.iter().enumerate() {
                        let given = match &ins.source {
                            InsertSource::DefaultValues => false,
                            _ if ins.columns.is_empty() => true,
                            _ => ins
                                .columns
                                .iter()
                                .any(|c| c.eq_ignore_ascii_case(&col.name)),
                        };
                        if !given && let Some(Some(d)) = meta.defaults.get(i) {
                            expr_fns(d, &mut out);
                        }
                    }
                }
            }
            Statement::Update(u) => {
                for cte in &u.ctes {
                    select_fns(&cte.select, &mut out);
                }
                for (_, e) in &u.assignments {
                    expr_fns(e, &mut out);
                }
                for (_, s) in &u.row_assignments {
                    select_fns(s, &mut out);
                }
                for e in u.where_clause.iter() {
                    expr_fns(e, &mut out);
                }
                result_fns(&u.returning, &mut out);
            }
            Statement::Delete(d) => {
                for e in d.where_clause.iter() {
                    expr_fns(e, &mut out);
                }
                result_fns(&d.returning, &mut out);
            }
            Statement::CreateTable(ct) => {
                if let Some(s) = &ct.as_select {
                    select_fns(s, &mut out);
                }
                for c in &ct.columns {
                    for k in &c.constraints {
                        match k {
                            ColumnConstraint::Default(e, _)
                            | ColumnConstraint::Check(e, _)
                            | ColumnConstraint::Generated { expr: e, .. } => expr_fns(e, &mut out),
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
        out
    }

    /// Fire `SQLITE_FUNCTION` for each function `stmt` calls; a denial fails
    /// the statement with SQLite's message. (`SQLITE_IGNORE`, which SQLite
    /// answers by replacing the call with NULL, is treated as allowed.)
    /// Whether `name` (lowercase) resolves to a built-in or registered
    /// function.
    fn function_known(&self, name: &str) -> bool {
        self.functions.contains_key(name)
            || self.conn_functions.contains_key(name)
            || self.aggregates.contains_key(name)
            || super::func::function_list()
                .iter()
                .any(|(n, _, _)| *n == name)
    }

    pub(super) fn authorize_functions(&self, stmt: &Statement) -> Result<()> {
        for name in self.statement_functions(stmt) {
            // SQLite resolves a function before authorizing it, so an unknown
            // name fails with "no such function" rather than reaching the
            // authorizer.
            if !self.function_known(&name) {
                continue;
            }
            let taken = self.authorizer.borrow_mut().take();
            let Some(mut cb) = taken else { return Ok(()) };
            let rc = cb(super::auth_action::FUNCTION, None, Some(&name), None, None);
            let mut slot = self.authorizer.borrow_mut();
            if slot.is_none() {
                *slot = Some(cb);
            }
            drop(slot);
            if rc == 1 {
                return Err(Error::Error(alloc::format!(
                    "not authorized to use function: {name}"
                )));
            }
        }
        Ok(())
    }
}
