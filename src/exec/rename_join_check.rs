//! `ALTER TABLE … RENAME COLUMN` join check (SQLite 3.55
//! `renameColumnJoinCheck`).
//!
//! Renaming a column that a view or trigger joins on through `USING (col)` or a
//! `NATURAL JOIN` would silently change the meaning of that join, so SQLite
//! refuses with `cannot rename X because it appears in a USING clause of VIEW
//! v` / `… participates in a NATURAL JOIN in VIEW v` / `… within TRIGGER tr`.
//!
//! A `USING`/`NATURAL` join term names the column in the table on its right and
//! in the first table to its left that has such a column; the rename is refused
//! when either of those tables is the one being altered. Referenced views are
//! not expanded (SQLite prunes `SF_View` selects), but subqueries, CTE bodies,
//! compound arms and expression subqueries are all walked.

use alloc::string::String;
use alloc::vec::Vec;

use crate::sql::ast::{
    Expr, FromClause, InsertSource, OrderTerm, ResultColumn, Select, Statement, TableRef,
    UpsertAction, WindowSpec,
};

/// What the walker is checking for.
pub(crate) struct JoinCheck<'a> {
    /// The table being altered.
    pub table: &'a str,
    /// The column's declared (pre-rename) name.
    pub old: &'a str,
    /// Column names of a named base table or view, if it exists.
    pub columns: &'a dyn Fn(&str) -> Option<Vec<String>>,
}

/// One join source as `renameColumnJoinCheck` sees it.
struct Source {
    /// Whether this is the table being altered.
    is_target: bool,
    /// The source's column names, when known.
    cols: Option<Vec<String>>,
}

impl JoinCheck<'_> {
    /// Check a view body. `Some(message)` when the rename must be refused.
    pub fn check_view(&self, view: &str, sel: &Select) -> Option<String> {
        self.select(sel, &mut Vec::new())
            .map(|natural| self.message(natural, if natural { "in VIEW" } else { "of VIEW" }, view))
    }

    /// Check a trigger (`WHEN` and body). `Some(message)` when refused.
    pub fn check_trigger(
        &self,
        trigger: &str,
        when: Option<&Expr>,
        body: &[Statement],
    ) -> Option<String> {
        let mut ctes = Vec::new();
        let hit = when
            .and_then(|w| self.expr(w, &mut ctes))
            .or_else(|| body.iter().find_map(|s| self.statement(s, &mut ctes)));
        hit.map(|natural| self.message(natural, "within TRIGGER", trigger))
    }

    fn message(&self, natural: bool, prep: &str, name: &str) -> String {
        alloc::format!(
            "cannot rename {} because it {} {prep} {name}",
            self.old,
            if natural {
                "participates in a NATURAL JOIN"
            } else {
                "appears in a USING clause"
            }
        )
    }

    // Each walker returns `Some(is_natural)` for the first offending join.

    fn statement(&self, s: &Statement, ctes: &mut Vec<String>) -> Option<bool> {
        match s {
            Statement::Select(sel) => self.select(sel, ctes),
            Statement::Insert(ins) => {
                let base = ctes.len();
                let r = self.with_ctes(&ins.ctes, ctes).or_else(|| {
                    let src = match &ins.source {
                        InsertSource::Select(sel) => self.select(sel, ctes),
                        InsertSource::Values(rows) => {
                            rows.iter().flatten().find_map(|e| self.expr(e, ctes))
                        }
                        InsertSource::DefaultValues => None,
                    };
                    src.or_else(|| {
                        ins.upsert.iter().find_map(|u| {
                            u.target_where
                                .as_ref()
                                .and_then(|e| self.expr(e, ctes))
                                .or_else(|| match &u.action {
                                    UpsertAction::Nothing => None,
                                    UpsertAction::Update {
                                        assignments,
                                        where_clause,
                                    } => assignments
                                        .iter()
                                        .find_map(|(_, e)| self.expr(e, ctes))
                                        .or_else(|| {
                                            where_clause.as_ref().and_then(|e| self.expr(e, ctes))
                                        }),
                                })
                        })
                    })
                    .or_else(|| self.result_columns(&ins.returning, ctes))
                });
                ctes.truncate(base);
                r
            }
            Statement::Update(up) => {
                let base = ctes.len();
                let r = self.with_ctes(&up.ctes, ctes).or_else(|| {
                    up.assignments
                        .iter()
                        .find_map(|(_, e)| self.expr(e, ctes))
                        .or_else(|| {
                            up.row_assignments
                                .iter()
                                .find_map(|(_, s)| self.select(s, ctes))
                        })
                        .or_else(|| up.from.as_ref().and_then(|f| self.from(f, ctes)))
                        .or_else(|| up.where_clause.as_ref().and_then(|e| self.expr(e, ctes)))
                        .or_else(|| self.order_by(&up.order_by, ctes))
                        .or_else(|| self.result_columns(&up.returning, ctes))
                });
                ctes.truncate(base);
                r
            }
            Statement::Delete(del) => {
                let base = ctes.len();
                let r = self.with_ctes(&del.ctes, ctes).or_else(|| {
                    del.where_clause
                        .as_ref()
                        .and_then(|e| self.expr(e, ctes))
                        .or_else(|| self.order_by(&del.order_by, ctes))
                        .or_else(|| self.result_columns(&del.returning, ctes))
                });
                ctes.truncate(base);
                r
            }
            _ => None,
        }
    }

    /// Push the CTE names into scope (they shadow tables) and walk their bodies.
    fn with_ctes(&self, defs: &[crate::sql::ast::Cte], ctes: &mut Vec<String>) -> Option<bool> {
        for c in defs {
            ctes.push(c.name.to_ascii_lowercase());
        }
        defs.iter().find_map(|c| self.select(&c.select, ctes))
    }

    fn select(&self, sel: &Select, ctes: &mut Vec<String>) -> Option<bool> {
        let base = ctes.len();
        let r = self.with_ctes(&sel.ctes, ctes).or_else(|| {
            self.core(sel, ctes)
                .or_else(|| {
                    sel.compound
                        .iter()
                        .find_map(|(_, arm)| self.select(arm, ctes))
                })
                .or_else(|| self.order_by(&sel.order_by, ctes))
                .or_else(|| sel.limit.as_ref().and_then(|e| self.expr(e, ctes)))
                .or_else(|| sel.offset.as_ref().and_then(|e| self.expr(e, ctes)))
        });
        ctes.truncate(base);
        r
    }

    fn core(&self, sel: &Select, ctes: &mut Vec<String>) -> Option<bool> {
        sel.from
            .as_ref()
            .and_then(|f| self.from(f, ctes))
            .or_else(|| self.result_columns(&sel.columns, ctes))
            .or_else(|| sel.where_clause.as_ref().and_then(|e| self.expr(e, ctes)))
            .or_else(|| sel.group_by.iter().find_map(|e| self.expr(e, ctes)))
            .or_else(|| sel.having.as_ref().and_then(|e| self.expr(e, ctes)))
            .or_else(|| {
                sel.window_defs
                    .iter()
                    .find_map(|(_, w)| self.window(w, ctes))
            })
    }

    fn from(&self, f: &FromClause, ctes: &mut Vec<String>) -> Option<bool> {
        // The join check for this FROM list itself.
        let mut sources: Vec<Source> = Vec::with_capacity(f.joins.len() + 1);
        sources.push(self.source(&f.first, ctes));
        for j in &f.joins {
            let right = self.source(&j.table, ctes);
            let has = |s: &Source| {
                s.cols
                    .as_ref()
                    .is_some_and(|c| c.iter().any(|n| n.eq_ignore_ascii_case(self.old)))
            };
            let involved = if j.natural {
                // The synthesized USING list: right-table columns that also
                // appear in some table to the left.
                has(&right) && sources.iter().any(has)
            } else {
                j.using.iter().any(|u| u.eq_ignore_ascii_case(self.old))
            };
            if involved {
                // The first left table that has the column (else the last one).
                let left = sources.iter().find(|s| has(s)).or(sources.last());
                if right.is_target || left.is_some_and(|l| l.is_target) {
                    return Some(j.natural);
                }
            }
            sources.push(right);
        }
        // Then descend into subqueries / ON clauses / TVF arguments.
        core::iter::once(&f.first)
            .chain(f.joins.iter().map(|j| &j.table))
            .find_map(|t| self.table_ref(t, ctes))
            .or_else(|| {
                f.joins
                    .iter()
                    .find_map(|j| j.on.as_ref().and_then(|e| self.expr(e, ctes)))
            })
    }

    fn source(&self, t: &TableRef, ctes: &[String]) -> Source {
        if let Some(sub) = &t.subquery {
            return Source {
                is_target: false,
                cols: result_names(sub),
            };
        }
        if t.tvf_args.is_some() {
            return Source {
                is_target: false,
                cols: None,
            };
        }
        let lname = t.name.to_ascii_lowercase();
        if ctes.contains(&lname) {
            return Source {
                is_target: false,
                cols: None,
            };
        }
        let in_main = t
            .schema
            .as_deref()
            .is_none_or(|s| s.eq_ignore_ascii_case("main"));
        Source {
            is_target: in_main && t.name.eq_ignore_ascii_case(self.table),
            cols: (self.columns)(&t.name),
        }
    }

    fn table_ref(&self, t: &TableRef, ctes: &mut Vec<String>) -> Option<bool> {
        t.subquery
            .as_ref()
            .and_then(|s| self.select(s, ctes))
            .or_else(|| {
                t.tvf_args
                    .as_ref()
                    .and_then(|a| a.iter().find_map(|e| self.expr(e, ctes)))
            })
    }

    fn result_columns(&self, cols: &[ResultColumn], ctes: &mut Vec<String>) -> Option<bool> {
        cols.iter().find_map(|c| match c {
            ResultColumn::Expr { expr, .. } => self.expr(expr, ctes),
            _ => None,
        })
    }

    fn order_by(&self, terms: &[OrderTerm], ctes: &mut Vec<String>) -> Option<bool> {
        terms.iter().find_map(|t| self.expr(&t.expr, ctes))
    }

    fn window(&self, w: &WindowSpec, ctes: &mut Vec<String>) -> Option<bool> {
        w.partition_by
            .iter()
            .find_map(|e| self.expr(e, ctes))
            .or_else(|| self.order_by(&w.order_by, ctes))
    }

    fn expr(&self, e: &Expr, ctes: &mut Vec<String>) -> Option<bool> {
        match e {
            Expr::Literal(_) | Expr::Parameter(_) | Expr::Column { .. } => None,
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Paren(expr)
            | Expr::Collate { expr, .. } => self.expr(expr, ctes),
            Expr::Binary { left, right, .. } => {
                self.expr(left, ctes).or_else(|| self.expr(right, ctes))
            }
            Expr::Function {
                args,
                filter,
                order_by,
                over,
                ..
            } => args
                .iter()
                .find_map(|a| self.expr(a, ctes))
                .or_else(|| filter.as_ref().and_then(|f| self.expr(f, ctes)))
                .or_else(|| self.order_by(order_by, ctes))
                .or_else(|| over.as_ref().and_then(|w| self.window(w, ctes))),
            Expr::InList { expr, list, .. } => self
                .expr(expr, ctes)
                .or_else(|| list.iter().find_map(|x| self.expr(x, ctes))),
            Expr::Between {
                expr, low, high, ..
            } => self
                .expr(expr, ctes)
                .or_else(|| self.expr(low, ctes))
                .or_else(|| self.expr(high, ctes)),
            Expr::Case {
                operand,
                when_then,
                else_result,
            } => operand
                .as_ref()
                .and_then(|o| self.expr(o, ctes))
                .or_else(|| {
                    when_then
                        .iter()
                        .find_map(|(w, t)| self.expr(w, ctes).or_else(|| self.expr(t, ctes)))
                })
                .or_else(|| else_result.as_ref().and_then(|x| self.expr(x, ctes))),
            Expr::RowValue(items) => items.iter().find_map(|x| self.expr(x, ctes)),
            Expr::Subquery(s) | Expr::Exists { select: s, .. } => self.select(s, ctes),
            Expr::InSelect { expr, select, .. } => {
                self.expr(expr, ctes).or_else(|| self.select(select, ctes))
            }
        }
    }
}

/// The result-column names of a subquery used as a join source, when they can
/// be read off without resolving `*` (else `None`).
fn result_names(sel: &Select) -> Option<Vec<String>> {
    sel.columns
        .iter()
        .map(|c| match c {
            ResultColumn::Expr { alias: Some(a), .. } => Some(a.clone()),
            ResultColumn::Expr {
                expr: Expr::Column { column, .. },
                ..
            } => Some(column.clone()),
            _ => None,
        })
        .collect()
}

/// `sqlite3IsRowid`: whether `name` is one of the implicit rowid names.
pub(crate) fn is_rowid_name(name: &str) -> bool {
    ["_ROWID_", "ROWID", "OID"]
        .iter()
        .any(|r| name.eq_ignore_ascii_case(r))
}

impl super::Connection {
    /// The 3.55 RENAME COLUMN checks that run before the rewrite: renaming
    /// from/to a rowid alias name on a rowid table (`cannot rename from rowid
    /// alias: X` / `cannot rename to rowid alias: X`), then — unless the new
    /// name collides with another column, which the rewrite itself reports —
    /// the USING/NATURAL join check over views and triggers. A missing `old`
    /// column is left for the caller to report.
    pub(super) fn rename_column_prechecks(
        &self,
        table: &str,
        ct: &crate::sql::ast::CreateTable,
        old: &str,
        new: &str,
    ) -> crate::Result<()> {
        let Some(pos) = ct
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(old))
        else {
            return Ok(());
        };
        if !ct.without_rowid {
            if is_rowid_name(old) {
                return Err(crate::Error::Error(alloc::format!(
                    "cannot rename from rowid alias: {old}"
                )));
            }
            if is_rowid_name(new) {
                return Err(crate::Error::Error(alloc::format!(
                    "cannot rename to rowid alias: {new}"
                )));
            }
        }
        let collides = ct
            .columns
            .iter()
            .enumerate()
            .any(|(i, c)| i != pos && c.name.eq_ignore_ascii_case(new));
        if !collides && let Some(msg) = self.rename_column_join_check(table, &ct.columns[pos].name)
        {
            return Err(crate::Error::Error(msg));
        }
        Ok(())
    }

    /// Run [`JoinCheck`] over every view and trigger in the main schema, in
    /// schema order, for a rename of `table.old` (`old` = the declared name).
    /// Returns SQLite's error message for the first offending object.
    pub(super) fn rename_column_join_check(&self, table: &str, old: &str) -> Option<String> {
        let columns = |name: &str| -> Option<Vec<String>> {
            self.table_meta(name, None)
                .ok()
                .map(|m| m.columns.iter().map(|c| c.name.clone()).collect())
        };
        let check = JoinCheck {
            table,
            old,
            columns: &columns,
        };
        for obj in self.schema.objects() {
            let Some(sql) = obj.sql.as_deref() else {
                continue;
            };
            let msg = match obj.obj_type {
                crate::schema::ObjectType::View => match crate::sql::parser::parse_one(sql) {
                    Ok(Statement::CreateView(v)) => check.check_view(&obj.name, &v.select),
                    _ => None,
                },
                crate::schema::ObjectType::Trigger => match crate::sql::parser::parse_one(sql) {
                    Ok(Statement::CreateTrigger(t)) => {
                        check.check_trigger(&obj.name, t.when.as_ref(), &t.body)
                    }
                    _ => None,
                },
                _ => None,
            };
            if msg.is_some() {
                return msg;
            }
        }
        None
    }
}
