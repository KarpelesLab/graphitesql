//! Common table expressions (select.c `resolveFromTermToCte`,
//! `searchWith`, `sqlite3WithPush`; parse.y / build.c `sqlite3WithAdd`,
//! `sqlite3CteNew`).
//!
//! A `WITH` clause is parsed into a [`With`] shared (`Rc`) by the SELECT
//! that owns it; `selectExpander` pushes it on [`SubqueryParse::with_stack`]
//! (`pParse->pWith`) while the SELECT is expanded, and every FROM term
//! naming a CTE in scope gets a copy of the CTE body as its subquery.
//!
//! [`SubqueryParse::with_stack`]: super::subquery::SubqueryParse::with_stack

use super::Parse;
use super::select::{
    TK_ALL, TK_UNION, convert_compound_select_to_subquery,
    needs_convert_compound_select_to_subquery, select_expander, select_relink, select_unlink,
    sqlite3_select_parse,
};
use super::subquery::{
    TF_Ephemeral, TF_NoVisibleRowid, ephemeral_table, expand_expr_subqueries,
    sqlite3_columns_from_expr_list,
};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::schema::Table;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// `wqlist` (`sqlite3WithAdd` per `sqlite3CteNew`): parse a WITH clause.
/// The CTE names are in scope (for the parse-time table lookups of
/// [`super::subquery::src_item_deferred`]) from the first body on, and
/// until [`with_parse_end`].
pub fn with_from_ast(p: &mut Parse, ctes: &[ast::Cte]) -> Result<Option<Rc<With>>> {
    if ctes.is_empty() {
        return Ok(None);
    }
    for c in ctes {
        p.vars.cte_names.push(c.name.clone());
    }
    // `withnm ::= nm`: pParse->bHasWith = 1.
    p.vars.b_has_with = true;
    let mut w = With::default();
    for c in ctes {
        // sqlite3WithAdd: "duplicate WITH table name: %s".
        if w.a.iter().any(|x| x.z_name.eq_ignore_ascii_case(&c.name)) {
            let msg = format!("duplicate WITH table name: {}", c.name);
            p.error_msg(msg.clone());
            with_parse_end_n(p, ctes.len());
            return Err(Error::Error(msg));
        }
        let body = match sqlite3_select_parse(p, &c.select) {
            Ok(s) => s,
            Err(e) => {
                with_parse_end_n(p, ctes.len());
                return Err(e);
            }
        };
        w.a.push(Cte {
            z_name: c.name.clone(),
            p_cols: if c.columns.is_empty() {
                None
            } else {
                Some(c.columns.clone())
            },
            p_select: body,
            e_m10d: match c.materialized {
                Some(true) => M10d_Yes,
                Some(false) => M10d_No,
                None => M10d_Any,
            },
            p_use: RefCell::new(None),
            z_cte_err: Cell::new(None),
        });
    }
    Ok(Some(Rc::new(w)))
}

fn with_parse_end_n(p: &mut Parse, n: usize) {
    let len = p.vars.cte_names.len();
    p.vars.cte_names.truncate(len - n);
}

/// The end of the SELECT owning `with`: its CTE names go out of scope.
pub fn with_parse_end(p: &mut Parse, with: Option<&Rc<With>>) {
    if let Some(w) = with {
        with_parse_end_n(p, w.a.len());
    }
}

/// `searchWith`: the CTE named by `item` in the WITH stack, as (stack
/// index of its WITH, index in it).
fn search_with(p: &Parse, item: &SrcItem) -> Option<(usize, usize)> {
    for (wi, w) in p.sq.with_stack.iter().enumerate().rev() {
        if let Some(ci) =
            w.a.iter()
                .position(|c| c.z_name.eq_ignore_ascii_case(&item.z_name))
        {
            return Some((wi, ci));
        }
        if w.b_view {
            break;
        }
    }
    None
}

/// Expand the arms `arms[..=last]` (leftmost first), rightmost first,
/// stopping at an arm expanded already (`sqlite3WalkSelect` with
/// `selectExpander` returning `WRC_Prune`).
fn expand_arms(p: &mut Parse, arms: &mut [Select], last: usize) -> Result<()> {
    for i in (0..=last).rev() {
        if arms[i].sel_flags & SF_Expanded != 0 {
            break;
        }
        select_expander(p, &mut arms[i])?;
        expand_expr_subqueries(p, &mut arms[i])?;
    }
    Ok(())
}

/// The recursive-CTE part of `resolveFromTermToCte`: flag the recursive
/// arms and the self-references in them. Returns the index (leftmost
/// first) of `pRecTerm`, the leftmost recursive-term candidate.
fn mark_recursive(
    p: &mut Parse,
    arms: &mut [Select],
    z_name: &str,
    b_may_recursive: bool,
) -> Result<usize> {
    let top = arms.len() - 1;
    let op = arms[top].op;
    let mut rec = top;
    let mut i_rec_tab = -1;
    while b_may_recursive && arms[rec].op == op {
        let term = &mut arms[rec];
        for it in &mut term.p_src.a {
            if !it.z_name.is_empty()
                && it.p_select.is_none()
                && it.z_database.is_none()
                && it.z_name.eq_ignore_ascii_case(z_name)
            {
                it.is_recursive = true;
                if term.sel_flags & SF_Recursive != 0 {
                    let msg = format!("multiple references to recursive table: {z_name}");
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
                term.sel_flags |= SF_Recursive;
                if i_rec_tab < 0 {
                    i_rec_tab = p.n_tab;
                    p.n_tab += 1;
                }
                it.i_cursor = i_rec_tab;
                // A placeholder: the table of the CTE once its columns are
                // known (`pItem->pSTab = pTab`).
                it.p_tab = Some(Rc::new(ephemeral_table(
                    String::from(z_name),
                    Vec::new(),
                    TF_Ephemeral | TF_NoVisibleRowid,
                )));
            }
        }
        if term.sel_flags & SF_Recursive == 0 || rec == 0 {
            break;
        }
        rec -= 1;
    }
    Ok(rec)
}

/// `resolveFromTermToCte`: if the FROM term `item` names a CTE in scope,
/// attach a copy of its body and give it a transient table. Returns
/// whether it did.
pub fn resolve_from_term_to_cte(p: &mut Parse, item: &mut SrcItem) -> Result<bool> {
    if p.sq.with_stack.is_empty() || item.z_database.is_some() || item.not_cte {
        return Ok(false);
    }
    let Some((wi, ci)) = search_with(p, item) else {
        return Ok(false);
    };
    let with = p.sq.with_stack[wi].clone();
    let cte = &with.a[ci];
    if let Some(err) = cte.z_cte_err.get() {
        let msg = format!("{err}{}", cte.z_name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    super::subquery::cannot_be_function(p, item)?;
    if let Some(z) = &item.z_indexed_by {
        let msg = format!("no such index: \"{z}\"");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    let cte_use = cte
        .p_use
        .borrow_mut()
        .get_or_insert_with(|| {
            Rc::new(RefCell::new(CteUse {
                n_use: 0,
                addr_m9e: 0,
                reg_rtn: 0,
                i_cur: 0,
                n_row_est: 0,
                e_m10d: cte.e_m10d,
            }))
        })
        .clone();
    // sqlite3SrcItemAttachSubquery(pParse, pFrom, pCte->pSelect, 1)
    let mut sel = cte.p_select.clone();
    sel.sel_flags |= SF_CopyCte;
    cte_use.borrow_mut().n_use += 1;
    item.cte_use = Some(cte_use);

    // Check if this is a recursive CTE.
    let b_may_recursive = sel.op == TK_ALL || sel.op == TK_UNION;
    let mut arms = select_unlink(sel);
    let r = (|| -> Result<Table> {
        let rec = mark_recursive(p, &mut arms, &cte.z_name, b_may_recursive)?;
        let top = arms.len() - 1;
        let is_recursive = arms[top].sel_flags & SF_Recursive != 0;
        cte.z_cte_err.set(Some("circular reference: "));
        let saved_with = core::mem::take(&mut p.sq.with_stack);
        p.sq.with_stack = saved_with[..=wi].to_vec();
        let r = if is_recursive {
            // convertCompoundSelectToSubquery skips the recursive compound
            // itself; the selects inside it convert as they are expanded.
            // pRecTerm->pWith = pSel->pWith while walking pRecTerm.
            arms[rec].p_with = arms[top].p_with.clone();
            let r = expand_arms(p, &mut arms, rec);
            arms[rec].p_with = None;
            r
        } else {
            // selectExpanderWalk: convertCompoundSelectToSubquery first.
            if arms.len() > 1 {
                let mut sel = select_relink(core::mem::take(&mut arms));
                if needs_convert_compound_select_to_subquery(&sel) {
                    convert_compound_select_to_subquery(&mut sel);
                }
                arms = select_unlink(sel);
            }
            let top = arms.len() - 1;
            expand_arms(p, &mut arms, top)
        };
        p.sq.with_stack = saved_with[..=wi].to_vec();
        if let Err(e) = r {
            p.sq.with_stack = saved_with;
            // selectExpander drops a `*` that has no table to expand
            // ("no tables specified") and goes on: the column-count check
            // below then reports its own error, which replaces the first
            // (sqlite3ErrorMsg keeps the last message).
            if matches!(&e, Error::Error(m) if m == "no tables specified")
                && let Some(names) = &cte.p_cols
                && arms[0].p_src.a.is_empty()
            {
                let n_left = arms[0].p_e_list.a.len();
                if n_left > 0 && n_left != names.len() {
                    let msg = format!(
                        "table {} has {} values for {} columns",
                        cte.z_name,
                        n_left,
                        names.len()
                    );
                    p.z_err_msg = Some(msg.clone());
                    return Err(Error::Error(msg));
                }
            }
            return Err(e);
        }
        let n_left = arms[0].p_e_list.a.len();
        let cols = match &cte.p_cols {
            Some(names) => {
                if n_left != names.len() {
                    p.sq.with_stack = saved_with;
                    let msg = format!(
                        "table {} has {} values for {} columns",
                        cte.z_name,
                        n_left,
                        names.len()
                    );
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
                let mut list = ExprList::default();
                for c in names {
                    let mut e = Expr::leaf(TK_ID);
                    e.u_token = Some(c.clone());
                    list.a.push(ExprListItem {
                        p_expr: e,
                        z_e_name: Some(c.clone()),
                        e_e_name: ENAME_NAME,
                        ..ExprListItem::default()
                    });
                }
                sqlite3_columns_from_expr_list(&list)
            }
            None => sqlite3_columns_from_expr_list(&arms[0].p_e_list),
        };
        let mut r = Ok(());
        if b_may_recursive {
            cte.z_cte_err.set(Some(if is_recursive {
                "multiple recursive references: "
            } else {
                "recursive reference in a subquery: "
            }));
            let top = arms.len() - 1;
            r = expand_arms(p, &mut arms, top);
        }
        cte.z_cte_err.set(None);
        p.sq.with_stack = saved_with;
        r?;
        Ok(ephemeral_table(
            cte.z_name.clone(),
            cols,
            TF_Ephemeral | TF_NoVisibleRowid,
        ))
    })();
    let mut sel = select_relink(arms);
    let tab = match r {
        Ok(t) => Rc::new(t),
        Err(e) => {
            cte.z_cte_err.set(None);
            item.p_select = Some(Box::new(sel));
            return Err(e);
        }
    };
    if let Some(cur) = super::subquery::recursive_cursor(&sel) {
        super::subquery::retarget_recursive(&mut sel, cur, &tab);
    }
    item.p_tab = Some(tab);
    item.p_select = Some(Box::new(sel));
    Ok(true)
}
