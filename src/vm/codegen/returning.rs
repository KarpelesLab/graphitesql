//! RETURNING (trigger.c / build.c): `sqlite3AddReturning`,
//! `codeReturningTrigger` and the `sqlite3FinishCoding` parts that open the
//! RETURNING ephemeral table and replay its rows as results.
//!
//! In SQLite the RETURNING clause is a special TEMP AFTER trigger whose
//! single step is coded in-line: every changed row's RETURNING values are
//! stored in an ephemeral table (cursor `iRetCur`), and only once the
//! statement has made all its changes are they read back with
//! `OP_ResultRow`.

use super::Parse;
use super::expr::*;
use super::resolve::{NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// `struct Returning`.
#[derive(Debug, Clone, Default)]
pub struct Returning {
    /// `pReturnEL`: the RETURNING list, as parsed (not yet expanded).
    pub p_return_el: ExprList,
    /// `nRetCol`: number of result columns (0 until coded).
    pub n_ret_col: i32,
    /// `iRetCur`: the ephemeral table.
    pub i_ret_cur: i32,
    /// `iRetReg`: first register of the result row.
    pub i_ret_reg: i32,
}

/// `sqlite3AddReturning`: record the RETURNING list (parse time).
pub fn sqlite3_add_returning(p: &mut Parse, list: &[ast::ResultColumn]) -> Result<()> {
    let mut el = ExprList::default();
    for rc in list {
        match rc {
            ast::ResultColumn::Wildcard => {
                el.a.push(ExprListItem {
                    p_expr: Expr::leaf(TK_ASTERISK),
                    ..ExprListItem::default()
                });
            }
            ast::ResultColumn::TableWildcard(t) => {
                // `t.*` (C's `TK_DOT(t, *)`, here a `TK_ASTERISK` with the
                // qualifier on its left): isAsteriskTerm rejects it when
                // the RETURNING trigger is coded.
                let mut l = Expr::leaf(TK_ID);
                l.u_token = Some(t.clone());
                let mut star = Expr::leaf(TK_ASTERISK);
                star.p_left = Some(alloc::boxed::Box::new(l));
                el.a.push(ExprListItem {
                    p_expr: star,
                    ..ExprListItem::default()
                });
            }
            ast::ResultColumn::Expr {
                expr,
                alias,
                source,
            } => {
                let e = expr_from_ast(expr, &mut p.vars)?;
                let (z, kind) = match alias {
                    Some(a) => (Some(a.clone()), ENAME_NAME),
                    None => (source.clone(), ENAME_SPAN),
                };
                el.a.push(ExprListItem {
                    p_expr: e,
                    z_e_name: z,
                    e_e_name: kind,
                    ..ExprListItem::default()
                });
            }
        }
    }
    p.ins.p_returning = Some(Returning {
        p_return_el: el,
        ..Returning::default()
    });
    Ok(())
}

/// `sqlite3ExpandReturning`: copy the list, expanding `*` to every column.
fn sqlite3_expand_returning(list: &ExprList, tab: &Table) -> ExprList {
    let mut out = ExprList::default();
    for it in &list.a {
        if it.p_expr.op == TK_ASTERISK {
            for col in &tab.a_col {
                if col.col_flags & COLFLAG_HIDDEN != 0 {
                    continue;
                }
                let mut e = Expr::leaf(TK_ID);
                e.u_token = Some(col.name.clone());
                out.a.push(ExprListItem {
                    p_expr: e,
                    z_e_name: Some(col.name.clone()),
                    e_e_name: ENAME_NAME,
                    ..ExprListItem::default()
                });
            }
        } else {
            out.a.push(it.clone());
        }
    }
    out
}

/// Every expression of `sel` (and of the SELECTs it is compounded with) that
/// `sqlite3WalkSelect` visits, except those inside nested subqueries, which
/// `f` reaches through [`Expr::x_select`] / [`SrcItem::p_select`] itself.
pub(super) fn select_exprs_mut(sel: &mut Select, f: &mut dyn FnMut(&mut Expr)) {
    let mut x = Some(sel);
    while let Some(s) = x {
        for it in &mut s.p_e_list.a {
            f(&mut it.p_expr);
        }
        for l in [s.p_group_by.as_mut(), s.p_order_by.as_mut()]
            .into_iter()
            .flatten()
        {
            for it in &mut l.a {
                f(&mut it.p_expr);
            }
        }
        for e in [s.p_where.as_mut(), s.p_having.as_mut()]
            .into_iter()
            .flatten()
        {
            f(e);
        }
        if let Some((l, o)) = &mut s.p_limit {
            f(l);
            if let Some(o) = o {
                f(o);
            }
        }
        for it in &mut s.p_src.a {
            if let Some(e) = it.p_on.as_mut() {
                f(e);
            }
            if let Some(l) = &mut it.func_args {
                for a in &mut l.a {
                    f(&mut a.p_expr);
                }
            }
        }
        x = s.p_prior.as_deref_mut();
    }
}

/// The FROM-clause subqueries of `sel` and of its compound arms.
pub(super) fn select_from_subqueries_mut(sel: &mut Select, f: &mut dyn FnMut(&mut Select)) {
    let mut x = Some(sel);
    while let Some(s) = x {
        for it in &mut s.p_src.a {
            if let Some(sub) = it.p_select.as_deref_mut() {
                f(sub);
            }
        }
        x = s.p_prior.as_deref_mut();
    }
}

/// `sqlite3ReturningSubqueryCorrelated`: mark `sel` (and every SELECT
/// nested in it) `SF_Correlated` when it, or a SELECT nested in it, reads
/// `tab` directly. Returns whether it does.
fn returning_subquery_correlated(sel: &mut Select, tab: &Table) -> bool {
    // sqlite3ReturningSubqueryCorrelated1 over this SELECT (its compound
    // arms included, as sqlite3WalkSelect visits them).
    let mut hit = false;
    let mut x = Some(&*sel);
    while let Some(s) = x {
        hit |= s.p_src.a.iter().any(|it| {
            it.p_select.is_none()
                && it.p_tab.as_ref().is_some_and(|t| {
                    core::ptr::eq(&**t, tab)
                        || t.tnum == tab.tnum && t.name.eq_ignore_ascii_case(&tab.name)
                })
        });
        x = s.p_prior.as_deref();
    }
    // The nested SELECTs (each one is also visited, and marked, by the
    // outer walk).
    select_exprs_mut(sel, &mut |e| hit |= returning_expr_correlated(e, tab));
    select_from_subqueries_mut(sel, &mut |sub| {
        hit |= returning_subquery_correlated(sub, tab)
    });
    if hit {
        sel.sel_flags |= SF_Correlated;
    }
    hit
}

/// [`returning_subquery_correlated`] over the SELECTs of expression `e`.
fn returning_expr_correlated(e: &mut Expr, tab: &Table) -> bool {
    let mut hit = false;
    if let Some(l) = e.p_left.as_deref_mut() {
        hit |= returning_expr_correlated(l, tab);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        hit |= returning_expr_correlated(r, tab);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            hit |= returning_expr_correlated(&mut it.p_expr, tab);
        }
    }
    if let Some(sel) = e.x_select.as_deref_mut() {
        hit |= returning_subquery_correlated(sel, tab);
    }
    hit
}

/// `sqlite3ReturningSubqueryVarSelect` over every expression of `e`: a
/// subquery that is `SF_Correlated` is `EP_VarSelect` (evaluated per row).
fn returning_var_select(e: &mut Expr) {
    if let Some(sel) = e.x_select.as_deref_mut() {
        if sel.sel_flags & SF_Correlated != 0 {
            e.flags |= EP_VarSelect;
        }
        returning_var_select_in(sel);
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        returning_var_select(l);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        returning_var_select(r);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            returning_var_select(&mut it.p_expr);
        }
    }
}

/// [`returning_var_select`] over every expression of `sel`.
fn returning_var_select_in(sel: &mut Select) {
    select_exprs_mut(sel, &mut returning_var_select);
    select_from_subqueries_mut(sel, &mut returning_var_select_in);
}

/// `sqlite3ProcessReturningSubqueries`: the subqueries of the RETURNING
/// list that read the table being modified are correlated (re-run for
/// every row, not once).
fn sqlite3_process_returning_subqueries(list: &mut ExprList, tab: &Table) {
    let mut hit = false;
    for it in &mut list.a {
        hit |= returning_expr_correlated(&mut it.p_expr, tab);
    }
    if hit {
        for it in &mut list.a {
            returning_var_select(&mut it.p_expr);
        }
    }
}

/// Turn the column references of a resolved RETURNING expression into
/// `TK_REGISTER` nodes reading the NEW.* row (`is_new`, INSERT/UPDATE) or
/// the OLD.* row (DELETE): the `NC_UBaseReg` branch of `lookupName`.
fn to_base_reg(e: &mut Expr, i_cursor: i32, reg_base: i32, tab: &Table, is_new: bool) {
    if e.op == TK_COLUMN && e.i_table == i_cursor {
        let i_col = e.i_column;
        e.op = TK_REGISTER;
        e.op2 = TK_COLUMN;
        // iBaseReg + (nCol+1)*iTable + storage(iCol) + 1, with iTable 1
        // for NEW and 0 for OLD.
        e.i_table = reg_base
            + (tab.n_col() + 1) * i32::from(is_new)
            + tab.column_to_storage(i_col) as i32
            + 1;
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        to_base_reg(l, i_cursor, reg_base, tab, is_new);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        to_base_reg(r, i_cursor, reg_base, tab, is_new);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            to_base_reg(&mut it.p_expr, i_cursor, reg_base, tab, is_new);
        }
    }
    // A correlated subquery's references to the modified table.
    if let Some(sel) = e.x_select.as_deref_mut() {
        to_base_reg_select(sel, i_cursor, reg_base, tab, is_new);
    }
}

/// [`to_base_reg`] over every expression of `sel` and its subqueries.
fn to_base_reg_select(sel: &mut Select, i_cursor: i32, reg_base: i32, tab: &Table, is_new: bool) {
    select_exprs_mut(sel, &mut |e| {
        to_base_reg(e, i_cursor, reg_base, tab, is_new)
    });
    select_from_subqueries_mut(sel, &mut |sub| {
        to_base_reg_select(sub, i_cursor, reg_base, tab, is_new)
    });
}

/// The result column names of the RETURNING list
/// (`sqlite3GenerateColumnNames` with short names).
fn returning_column_names(list: &ExprList) -> Vec<String> {
    list.a
        .iter()
        .enumerate()
        .map(|(i, it)| {
            let e = &it.p_expr;
            if it.z_e_name.is_some() && it.e_e_name == ENAME_NAME {
                return it.z_e_name.clone().unwrap_or_default();
            }
            if e.op == TK_COLUMN
                && let Some(tab) = &e.y_tab
            {
                let mut i_col = e.i_column as i32;
                if i_col < 0 {
                    i_col = tab.i_pkey as i32;
                }
                return if i_col < 0 {
                    String::from("rowid")
                } else {
                    tab.a_col[i_col as usize].name.clone()
                };
            }
            it.z_e_name
                .clone()
                .unwrap_or_else(|| alloc::format!("column{}", i + 1))
        })
        .collect()
}

/// The first `DB.TABLE.COLUMN` reference of `list` (in the order the name
/// resolver walks it; subqueries are not entered).
fn first_db_qualified_column(list: &ExprList) -> Option<&Expr> {
    fn walk(e: &Expr) -> Option<&Expr> {
        if e.op == TK_ID {
            return e
                .p_left
                .as_deref()
                .is_some_and(|q| q.p_left.is_some())
                .then_some(e);
        }
        if let Some(x) = e.p_left.as_deref().and_then(walk) {
            return Some(x);
        }
        if let Some(x) = e.p_right.as_deref().and_then(walk) {
            return Some(x);
        }
        e.x_list
            .as_ref()
            .and_then(|l| l.a.iter().find_map(|it| walk(&it.p_expr)))
    }
    list.a.iter().find_map(|it| walk(&it.p_expr))
}

/// `codeReturningTrigger`: store the RETURNING values of the row in
/// registers `reg_in..` (the trigger's OLD.*/NEW.* layout) into the
/// RETURNING ephemeral table. `is_new` is `eTriggerOp != TK_DELETE`.
pub fn code_returning_trigger(
    p: &mut Parse,
    tab: &Rc<Table>,
    reg_in: i32,
    is_new: bool,
) -> Result<()> {
    // codeReturningTrigger records its errors (sqlite3ErrorMsg) and codes
    // nothing more; the statement goes on coding (its other triggers, whose
    // coding drops the error position).
    match code_returning_trigger_inner(p, tab, reg_in, is_new) {
        Err(Error::Error(m)) => {
            p.select_abort = false;
            if p.z_err_msg.is_none() {
                p.z_err_msg = Some(m);
            }
            Ok(())
        }
        r => r,
    }
}

fn code_returning_trigger_inner(
    p: &mut Parse,
    tab: &Rc<Table>,
    reg_in: i32,
    is_new: bool,
) -> Result<()> {
    let Some(ret) = p.ins.p_returning.clone() else {
        return Ok(());
    };
    // isAsteriskTerm (sqlite3ExpandReturning): its error replaces any the
    // sqlite3SelectPrep before it raised.
    if ret
        .p_return_el
        .a
        .iter()
        .any(|it| it.p_expr.op == TK_ASTERISK && it.p_expr.p_left.is_some())
    {
        let msg = String::from("RETURNING may not use \"TABLE.*\" wildcards");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    // After an error (a trigger program's, coding went on):
    // sqlite3SelectPrep and the resolution of the list do nothing.
    if p.z_err_msg.is_some() {
        return Ok(());
    }
    // sqlite3SelectPrep of "SELECT <list> FROM tab": assigns the FROM item
    // a cursor and resolves the names (errors surface here), then
    // sqlite3GenerateColumnNames.
    let i_cursor = p.n_tab;
    p.n_tab += 1;
    let mut src = SrcList {
        a: alloc::vec![SrcItem {
            z_name: tab.name.clone(),
            p_tab: Some(tab.clone()),
            i_cursor,
            ..SrcItem::default()
        }],
    };
    let mut prep = sqlite3_expand_returning(&ret.p_return_el, tab);
    // sqlite3SelectExpand first: the subqueries of the list are expanded
    // before any name is resolved (so one met after an error is resolved
    // in part, as an expanded subquery is).
    for it in &mut prep.a {
        super::subquery::walk_expand(p, &mut it.p_expr)?;
    }
    for it in &mut prep.a {
        // A SELECT's result list: aggregate and window functions are
        // allowed here (their misuse is the second resolution's error), so
        // a missing column is reported first, as in SQLite.
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: super::resolve::NC_AllowAgg | super::resolve::NC_AllowWin,
        };
        sqlite3_resolve_expr_names(p, &mut nc, &mut it.p_expr)?;
    }
    // The second resolution (NC_UBaseReg) allows no aggregate or window
    // function: "misuse of aggregate function f()" / "misuse of window
    // function f()". Resolved on a copy, the authorizer already asked.
    if prep
        .a
        .iter()
        .any(|it| has_flag_deep(&it.p_expr, EP_HasFunc))
    {
        let mut chk = sqlite3_expand_returning(&ret.p_return_el, tab);
        p.ins.base_reg_cursor = Some(i_cursor);
        let resolved = chk.a.iter_mut().try_for_each(|it| {
            let mut nc = NameContext {
                p_src_list: Some(&mut src),
                nc_flags: 0,
            };
            super::auth::without_auth(p, |p| {
                sqlite3_resolve_expr_names(p, &mut nc, &mut it.p_expr)
            })
        });
        p.ins.base_reg_cursor = None;
        resolved?;
    }
    // The second resolution (NC_UBaseReg, no FROM clause) finds a
    // `DB.TABLE.COLUMN` reference nowhere: "no such column".
    if let Some(e) = first_db_qualified_column(&ret.p_return_el) {
        let z_tab = e.left().u_token.clone().unwrap_or_default();
        let z_db = e.left().left().u_token.clone().unwrap_or_default();
        let z_col = e.u_token.clone().unwrap_or_default();
        let msg = alloc::format!("no such column: {z_db}.{z_tab}.{z_col}");
        p.error_msg(msg.clone());
        p.err_offset = super::resolve::error_offset_of_expr(e);
        return Err(Error::Error(msg));
    }
    p.v.a_col_name = returning_column_names(&prep);
    // generateColumnTypes
    let mut scopes = alloc::vec![&src];
    p.v.a_col_decltype = prep
        .a
        .iter()
        .map(|it| super::select::column_decltype(&mut scopes, &it.p_expr))
        .collect();

    let has_subquery = prep
        .a
        .iter()
        .any(|it| has_flag_deep(&it.p_expr, EP_Subquery));
    let mut new_list = prep;
    let mut r = ret;
    if r.n_ret_col == 0 {
        r.n_ret_col = new_list.n_expr();
        r.i_ret_cur = p.n_tab;
        p.n_tab += 1;
    }
    if has_subquery {
        // The second resolution (pNew, NC_UBaseReg) resolves the subqueries
        // afresh: their cursors follow iRetCur.
        // A reference to the modified table becomes a TK_REGISTER there,
        // which is not authorized: the table stands in with no database.
        let mut quiet = Table::clone(tab);
        quiet.i_db = -1;
        let mut src2 = SrcList {
            a: alloc::vec![SrcItem {
                z_name: tab.name.clone(),
                p_tab: Some(Rc::new(quiet)),
                i_cursor,
                ..SrcItem::default()
            }],
        };
        new_list = sqlite3_expand_returning(&r.p_return_el, tab);
        p.ins.base_reg_cursor = Some(i_cursor);
        let resolved = new_list.a.iter_mut().try_for_each(|it| {
            let mut nc = NameContext {
                p_src_list: Some(&mut src2),
                nc_flags: 0,
            };
            sqlite3_resolve_expr_names(p, &mut nc, &mut it.p_expr)
        });
        p.ins.base_reg_cursor = None;
        resolved?;
    }
    for it in &mut new_list.a {
        to_base_reg(&mut it.p_expr, i_cursor, reg_in, tab, is_new);
    }
    sqlite3_process_returning_subqueries(&mut new_list, tab);
    let n_col = new_list.n_expr();
    let reg = p.n_mem + 1;
    p.n_mem += n_col + 2;
    r.i_ret_reg = reg;
    // `pParse->pTriggerTab = pTab` while the list is coded (a RAISE() is
    // allowed in it).
    let saved_trigger_tab = p.trig.p_trigger_tab.replace(tab.clone());
    let coded = (|| -> Result<()> {
        for (i, it) in new_list.a.iter().enumerate() {
            let e = &it.p_expr;
            sqlite3_expr_code_factorable(p, e, reg + i as i32)?;
            if sqlite3_expr_affinity(e) == SQLITE_AFF_REAL {
                p.v.add_op1(OP_RealAffinity, reg + i as i32);
            }
        }
        Ok(())
    })();
    p.trig.p_trigger_tab = saved_trigger_tab;
    coded?;
    p.v.add_op3(OP_MakeRecord, reg, n_col, reg + n_col);
    p.v.add_op2(OP_NewRowid, r.i_ret_cur, reg + n_col + 1);
    p.v.add_op3(OP_Insert, r.i_ret_cur, reg + n_col, reg + n_col + 1);
    p.ins.p_returning = Some(r);
    Ok(())
}

/// The RETURNING part of `sqlite3FinishCoding` that precedes the final
/// `OP_Halt`: read the stored rows back as results.
pub fn sqlite3_finish_returning_rows(p: &mut Parse) {
    let Some(r) = p.ins.p_returning.clone() else {
        return;
    };
    if r.n_ret_col == 0 {
        return;
    }
    p.v.add_op0(OP_FkCheck);
    let addr_rewind = p.v.add_op1(OP_Rewind, r.i_ret_cur);
    for i in 0..r.n_ret_col {
        p.v.add_op3(OP_Column, r.i_ret_cur, i, r.i_ret_reg + i);
    }
    p.v.add_op2(OP_ResultRow, r.i_ret_reg, r.n_ret_col);
    p.v.add_op2(OP_Next, r.i_ret_cur, addr_rewind + 1);
    p.v.jump_here(addr_rewind);
}

/// The RETURNING part of `sqlite3FinishCoding` after the constant
/// expressions: open the ephemeral table.
pub fn sqlite3_finish_returning_open(p: &mut Parse) {
    if let Some(r) = &p.ins.p_returning
        && r.n_ret_col != 0
    {
        let (cur, n) = (r.i_ret_cur, r.n_ret_col);
        p.v.add_op2(OP_OpenEphemeral, cur, n);
    }
}

/// Whether `e` or a node under it has `flag` (`EP_HasFunc`, `EP_Subquery`):
/// a COLLATE node does not carry its operand's (sqlite3ExprAddCollateToken
/// sets no propagated flags), but the RETURNING list's second resolution
/// walks the whole tree.
fn has_flag_deep(e: &Expr, flag: u32) -> bool {
    e.has(flag)
        || e.p_left.as_deref().is_some_and(|x| has_flag_deep(x, flag))
        || e.p_right.as_deref().is_some_and(|x| has_flag_deep(x, flag))
        || e.x_list
            .as_ref()
            .is_some_and(|l| l.a.iter().any(|it| has_flag_deep(&it.p_expr, flag)))
}
