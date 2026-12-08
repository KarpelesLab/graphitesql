//! Row-major stepping of user-defined aggregates. SQLite's aggregate loop
//! (`updateAccumulator`) visits each input row once and steps *every*
//! aggregate of the query for it — in `AggInfo` order: result columns, then
//! `ORDER BY`, then `HAVING`, identical calls shared — before moving to the
//! next row; the finalizers then run in the same order. A registered
//! aggregate can observe that sequence, so a group's user aggregates are
//! computed together here, up front, and the per-expression substitution
//! picks the precomputed values up from a scoped cache.

use super::{Connection, InputRow, eval, func, window};
use crate::error::Result;
use crate::exec::ColumnInfo;
use crate::exec::eval::Params;
use crate::sql::ast::Expr;
use crate::value::Value;
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::cell::RefCell;

/// Restores the enclosing query's cache when a group's evaluation ends (also
/// on error), so nested aggregate queries cannot clobber it.
pub(super) struct UdafScope<'a> {
    cell: &'a RefCell<Vec<(Expr, Value)>>,
    prev: Vec<(Expr, Value)>,
}

impl Drop for UdafScope<'_> {
    fn drop(&mut self) {
        *self.cell.borrow_mut() = core::mem::take(&mut self.prev);
    }
}

impl Connection {
    /// Whether `e` is a call this module steps: a registered aggregate (not
    /// shadowed by a builtin) without `OVER` or an in-aggregate `ORDER BY`
    /// (which SQLite feeds from a per-call sorter at finalization), and not a
    /// malformed `DISTINCT` call (left to the usual arity error).
    fn rowmajor_udaf(&self, e: &Expr) -> bool {
        matches!(e, Expr::Function { name, args, star, distinct, over: None, order_by, .. }
            if order_by.is_empty()
                && !(*distinct && args.len() != 1)
                && !func::is_aggregate_call(name, args.len(), *star)
                && self.aggregates.contains_key(&name.to_ascii_lowercase()))
    }

    /// Compute every user aggregate in `exprs` (in order, duplicates shared)
    /// row-major over `group`, and install the values as the cache consulted
    /// by [`udaf_cached`](Self::udaf_cached) until the returned scope drops.
    pub(super) fn udaf_rowmajor_scope(
        &self,
        exprs: &[&Expr],
        columns: &[ColumnInfo],
        rows: &[InputRow],
        group: &[usize],
        params: &Params,
    ) -> Result<UdafScope<'_>> {
        let mut calls: Vec<Expr> = Vec::new();
        for e in exprs.iter().filter(|_| !self.aggregates.is_empty()) {
            window::visit(e, &mut |n| {
                if self.rowmajor_udaf(n) && !calls.iter().any(|c| c == n) {
                    calls.push(n.clone());
                }
            });
        }
        let values = if calls.is_empty() {
            Vec::new()
        } else {
            self.step_rowmajor(&calls, columns, rows, group, params)?
        };
        let prev = core::mem::replace(&mut *self.udaf_cache.borrow_mut(), values);
        Ok(UdafScope {
            cell: &self.udaf_cache,
            prev,
        })
    }

    fn step_rowmajor(
        &self,
        calls: &[Expr],
        columns: &[ColumnInfo],
        rows: &[InputRow],
        group: &[usize],
        params: &Params,
    ) -> Result<Vec<(Expr, Value)>> {
        struct Acc<'e> {
            f: Box<dyn super::AggregateFunction>,
            args: &'e [Expr],
            filter: Option<&'e Expr>,
            distinct: bool,
            seen: Vec<Vec<Value>>,
        }
        let mut accs = Vec::with_capacity(calls.len());
        for c in calls {
            let Expr::Function {
                name,
                args,
                filter,
                distinct,
                ..
            } = c
            else {
                unreachable!("rowmajor_udaf admits only function calls")
            };
            let factory = &self.aggregates[&name.to_ascii_lowercase()];
            accs.push(Acc {
                f: factory(),
                args,
                filter: filter.as_deref(),
                distinct: *distinct,
                seen: Vec::new(),
            });
        }
        for &i in group {
            let ctx = rows[i].ctx(columns, params).with_subqueries(self);
            for acc in &mut accs {
                if let Some(pred) = acc.filter
                    && eval::truth(&eval::eval(pred, &ctx)?) != Some(true)
                {
                    continue;
                }
                let vals: Vec<Value> = acc
                    .args
                    .iter()
                    .map(|a| eval::eval(a, &ctx))
                    .collect::<Result<_>>()?;
                if acc.distinct {
                    if acc.seen.contains(&vals) {
                        continue;
                    }
                    acc.seen.push(vals.clone());
                }
                acc.f.step(&vals)?;
            }
        }
        let mut out = Vec::with_capacity(calls.len());
        for (c, acc) in calls.iter().zip(&mut accs) {
            out.push((c.clone(), acc.f.finalize()?));
        }
        Ok(out)
    }

    /// The precomputed value of user-aggregate call `e` for the group being
    /// evaluated, if [`udaf_rowmajor_scope`](Self::udaf_rowmajor_scope)
    /// computed it.
    pub(super) fn udaf_cached(&self, e: &Expr) -> Option<Value> {
        self.udaf_cache
            .borrow()
            .iter()
            .find(|(c, _)| c == e)
            .map(|(_, v)| v.clone())
    }
}
