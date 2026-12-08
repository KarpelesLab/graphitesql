//! SELECT code generation (select.c): the simple, non-aggregate,
//! single-source path of `sqlite3Select`.

use super::Parse;
use super::expr::*;
use super::from;
use super::resolve::{NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::{sqlite3_where_begin, sqlite3_where_end};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// `SRT_Output`: return rows to the caller.
pub const SRT_Output: u8 = 9;

/// `struct SelectDest` (the destinations ported so far).
#[derive(Debug, Clone, Copy)]
pub struct SelectDest {
    /// `eDest` (`SRT_*`).
    pub e_dest: u8,
    /// `iSDParm`.
    pub i_sd_parm: i32,
    /// `iSdst`: first register of the result.
    pub i_sdst: i32,
    /// `nSdst`.
    pub n_sdst: i32,
}

/// `sqlite3SelectDestInit`.
pub fn sqlite3_select_dest_init(e_dest: u8, i_parm: i32) -> SelectDest {
    SelectDest {
        e_dest,
        i_sd_parm: i_parm,
        i_sdst: 0,
        n_sdst: 0,
    }
}

/// Reject the parts of a SELECT this port does not handle yet.
fn check_supported(s: &ast::Select) -> Result<()> {
    if !s.ctes.is_empty()
        || !s.compound.is_empty()
        || s.distinct
        || !s.group_by.is_empty()
        || s.having.is_some()
        || !s.window_defs.is_empty()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.values_rows > 0
    {
        return Err(Error::Unsupported("vm: SELECT shape not ported"));
    }
    if let Some(f) = &s.from
        && (f.first.subquery.is_some()
            || f.first.tvf_args.is_some()
            || f.joins
                .iter()
                .any(|j| j.table.subquery.is_some() || j.table.tvf_args.is_some()))
    {
        return Err(Error::Unsupported("vm: subqueries in FROM"));
    }
    Ok(())
}

/// `sqlite3SelectPrep` for the supported shape: build the `Select`, expand
/// `*` (`selectExpander`) and resolve names (`sqlite3ResolveSelectNames`).
fn select_prep(p: &mut Parse, s: &ast::Select) -> Result<Select> {
    check_supported(s)?;
    let mut sel = Select::default();
    if let Some(f) = &s.from {
        // The FROM clause and its joins (planner/joins area: from.rs).
        sel.p_src = from::sqlite3_src_list_from_ast(p, f)?;
    }
    // selectExpander
    for rc in &s.columns {
        match rc {
            ast::ResultColumn::Wildcard | ast::ResultColumn::TableWildcard(_)
                if sel.p_src.a.len() > 1 =>
            {
                let q = match rc {
                    ast::ResultColumn::TableWildcard(q) => Some(q.as_str()),
                    _ => None,
                };
                from::select_expand_join_star(&sel.p_src, q, &mut sel.p_e_list)?;
            }
            ast::ResultColumn::Wildcard | ast::ResultColumn::TableWildcard(_) => {
                if let ast::ResultColumn::TableWildcard(q) = rc {
                    let ok = sel.p_src.a.first().is_some_and(|it| {
                        let name = it.z_alias.as_deref().unwrap_or(&it.z_name);
                        name.eq_ignore_ascii_case(q)
                    });
                    if !ok {
                        let msg = format!("no such table: {q}");
                        return Err(Error::Error(msg));
                    }
                }
                let Some(item) = sel.p_src.a.first() else {
                    return Err(Error::Error("no tables specified".to_string()));
                };
                let tab = item.p_tab.clone().expect("resolved table");
                for col in &tab.a_col {
                    let mut e = Expr::leaf(TK_ID);
                    e.u_token = Some(col.name.clone());
                    sel.p_e_list.a.push(ExprListItem {
                        p_expr: e,
                        z_e_name: Some(col.name.clone()),
                        e_e_name: ENAME_TAB,
                        ..ExprListItem::default()
                    });
                }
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
                sel.p_e_list.a.push(ExprListItem {
                    p_expr: e,
                    z_e_name: z,
                    e_e_name: kind,
                    ..ExprListItem::default()
                });
            }
        }
    }
    if let Some(f) = &s.from {
        from::sqlite3_from_on_clauses(p, f, &mut sel.p_src)?;
    }
    if let Some(w) = &s.where_clause {
        sel.p_where = Some(expr_from_ast(w, &mut p.vars)?);
    }
    from::sqlite3_process_join(p, &mut sel)?;
    // sqlite3ResolveSelectNames
    let mut src = core::mem::take(&mut sel.p_src);
    {
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: 0,
        };
        for it in &mut sel.p_e_list.a {
            sqlite3_resolve_expr_names(p, &mut nc, &mut it.p_expr)?;
        }
        if let Some(w) = &mut sel.p_where {
            nc.nc_flags |= super::resolve::NC_Where;
            sqlite3_resolve_expr_names(p, &mut nc, w)?;
        }
    }
    sel.p_src = src;
    from::sqlite3_select_check_on_clauses(p, &sel)?;
    from::sqlite3_simplify_outer_joins(&mut sel)?;
    from::sqlite3_propagate_constants(p, &mut sel)?;
    for it in &sel.p_e_list.a {
        if it.p_expr.has(EP_HasFunc | EP_Subquery) {
            return Err(Error::Unsupported("vm: functions / subqueries"));
        }
    }
    Ok(sel)
}

/// `sqlite3GenerateColumnNames` (short column names, the default).
fn generate_column_names(p: &mut Parse, sel: &Select) {
    let mut names = Vec::with_capacity(sel.p_e_list.a.len());
    for (i, it) in sel.p_e_list.a.iter().enumerate() {
        let e = &it.p_expr;
        let name: String = if it.z_e_name.is_some() && it.e_e_name == ENAME_NAME {
            it.z_e_name.clone().unwrap_or_default()
        } else if e.op == TK_COLUMN {
            let tab = e.y_tab.as_ref().expect("column table");
            let mut i_col = e.i_column as i32;
            if i_col < 0 {
                i_col = tab.i_pkey as i32;
            }
            if i_col < 0 {
                "rowid".to_string()
            } else {
                tab.a_col[i_col as usize].name.clone()
            }
        } else {
            match &it.z_e_name {
                Some(z) => z.clone(),
                None => format!("column{}", i + 1),
            }
        };
        names.push(name);
    }
    p.v.a_col_name = names;
}

/// `innerLoopLoadRow` / `selectInnerLoop` for `SRT_Output` (no sorter, no
/// DISTINCT, no OFFSET).
fn select_inner_loop(
    p: &mut Parse,
    sel: &Select,
    dest: &mut SelectDest,
    _i_continue: i32,
) -> Result<()> {
    let n_result_col = sel.p_e_list.n_expr();
    if dest.i_sdst == 0 {
        dest.i_sdst = p.n_mem + 1;
        p.n_mem += n_result_col;
    } else if dest.i_sdst + n_result_col > p.n_mem {
        p.n_mem += n_result_col;
    }
    dest.n_sdst = n_result_col;
    let reg_result = dest.i_sdst;
    let ecel_flags = if dest.e_dest == SRT_Output {
        SQLITE_ECEL_DUP
    } else {
        0
    };
    sqlite3_expr_code_expr_list(p, &sel.p_e_list, reg_result, 0, ecel_flags)?;
    match dest.e_dest {
        SRT_Output => {
            p.v.add_op2(OP_ResultRow, reg_result, n_result_col);
        }
        _ => return Err(Error::Unsupported("vm: SELECT destination")),
    }
    Ok(())
}

/// `sqlite3Select` for a top-level SELECT statement (`SRT_Output`).
pub fn sqlite3_select_stmt(p: &mut Parse, s: &ast::Select) -> Result<()> {
    let sel = select_prep(p, s)?;
    generate_column_names(p, &sel);
    let mut dest = sqlite3_select_dest_init(SRT_Output, 0);
    p.v.b_is_reader = true;
    let i_end = p.make_label();
    let w = sqlite3_where_begin(
        p,
        &sel.p_src,
        sel.p_where.as_ref(),
        None,
        Some(&sel.p_e_list),
        Some(&sel),
        0,
        0,
    )?;
    let i_cont = w.continue_label();
    select_inner_loop(p, &sel, &mut dest, i_cont)?;
    sqlite3_where_end(p, w)?;
    p.resolve_label(i_end);
    Ok(())
}
