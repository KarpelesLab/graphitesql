//! Name resolution (resolve.c): bind identifiers to table columns.
//!
//! Ports `lookupName` and the parts of `resolveExprStep` this VM uses so far
//! (one level of `NameContext`, no correlated subqueries, no result-alias
//! references yet — those return `Unsupported`).

use super::Parse;
use super::expr::sqlite3_expr_vector_size;
use super::func::*;
use super::is_rowid_name;
use super::tree::*;
use crate::error::{Error, Result};
use crate::vm::schema::SQLITE_AFF_INTEGER;
use alloc::format;
use alloc::string::String;

/// `struct NameContext` (single level).
pub struct NameContext<'a> {
    /// `pSrcList`.
    pub p_src_list: Option<&'a mut SrcList>,
    /// `ncFlags` (`NC_*`).
    pub nc_flags: u32,
}

/// `NC_Where`: resolving the WHERE clause of a SELECT.
pub const NC_Where: u32 = 0x100000;

/// `lookupName`: resolve the `TK_ID` node `e` (with an optional table
/// qualifier in `p_left`).
fn lookup_name(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    let z_col = e.u_token.clone().unwrap_or_default();
    let z_tab: Option<String> = e.p_left.as_ref().and_then(|l| l.u_token.clone());
    let mut cnt = 0;
    let mut cnt_tab = 0;
    let mut p_match: Option<usize> = None;
    if let Some(src) = nc.p_src_list.as_deref_mut() {
        for (idx, item) in src.a.iter().enumerate() {
            let Some(tab) = item.p_tab.clone() else {
                continue;
            };
            if let Some(zt) = &z_tab {
                let name = item.z_alias.as_deref().unwrap_or(&tab.name);
                if !zt.eq_ignore_ascii_case(name) {
                    continue;
                }
            }
            if let Some(j) = tab.column_index(&z_col) {
                if cnt > 0 {
                    // USING columns of a join (planner/joins area).
                    let in_using = item
                        .using
                        .as_ref()
                        .is_some_and(|u| u.iter().any(|n| n.eq_ignore_ascii_case(&z_col)));
                    if !in_using {
                        // Two tables with the same column: ambiguous.
                    } else if item.jointype & JT_RIGHT == 0 {
                        // An INNER or LEFT JOIN: use the left-most table.
                        continue;
                    } else if item.jointype & JT_LEFT == 0 {
                        // A RIGHT JOIN: use the right-most table.
                        cnt = 0;
                    } else {
                        return Err(Error::Unsupported("vm: FULL JOIN USING column"));
                    }
                }
                cnt += 1;
                p_match = Some(idx);
                e.i_column = if j as i16 == tab.i_pkey { -1 } else { j as i16 };
            }
            if cnt == 0 && tab.has_rowid() {
                cnt_tab += 1;
                p_match = Some(idx);
            }
        }
        if let Some(m) = p_match {
            let item = &src.a[m];
            e.i_table = item.i_cursor;
            e.y_tab = item.p_tab.clone();
            if item.jointype & (JT_LEFT | JT_LTORJ) != 0 {
                e.flags |= EP_CanBeNull;
            }
        }
        // Perhaps the name is a reference to the ROWID.
        if cnt == 0 && cnt_tab >= 1 && p_match.is_some() && is_rowid_name(&z_col) {
            cnt = cnt_tab;
            e.i_column = -1;
            e.aff_expr = SQLITE_AFF_INTEGER;
        }
    }
    if cnt == 0 && z_tab.is_none() {
        if e.has(EP_DblQuoted) {
            e.op = TK_STRING;
            e.y_tab = None;
            e.flags &= !EP_DblQuoted;
            return Ok(());
        }
        // sqlite3ExprIdToTrueFalse
        if z_col.eq_ignore_ascii_case("true") || z_col.eq_ignore_ascii_case("false") {
            e.op = TK_TRUEFALSE;
            e.flags |= if z_col.eq_ignore_ascii_case("true") {
                EP_IsTrue
            } else {
                EP_IsFalse
            };
            return Ok(());
        }
    }
    if cnt != 1 {
        let z_err = if cnt == 0 {
            "no such column"
        } else {
            "ambiguous column name"
        };
        let msg = match &z_tab {
            Some(t) => format!("{z_err}: {t}.{z_col}"),
            None => format!("{z_err}: {z_col}"),
        };
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    e.p_left = None;
    e.p_right = None;
    e.flags |= EP_Leaf;
    if let (Some(idx), Some(src)) = (p_match, nc.p_src_list.as_deref_mut()) {
        let item = &mut src.a[idx];
        if e.i_column >= 0 {
            let n = (e.i_column as u32).min(63);
            item.col_used |= 1u64 << n;
        }
    }
    e.op = TK_COLUMN;
    Ok(())
}

/// `NC_AllowAgg`: aggregate functions are allowed here.
pub const NC_AllowAgg: u32 = 0x000001;
/// `NC_PartIdx`.
pub const NC_PartIdx: u32 = 0x000002;
/// `NC_IsCheck`.
pub const NC_IsCheck: u32 = 0x000004;
/// `NC_GenCol`.
pub const NC_GenCol: u32 = 0x000008;
/// `NC_HasAgg`: one or more aggregate functions seen.
pub const NC_HasAgg: u32 = 0x000010;
/// `NC_IdxExpr`.
pub const NC_IdxExpr: u32 = 0x000020;
/// `NC_SelfRef`: `NC_PartIdx|NC_IsCheck|NC_GenCol|NC_IdxExpr`.
pub const NC_SelfRef: u32 = 0x00002e;
/// `NC_Subquery`.
pub const NC_Subquery: u32 = 0x000040;
/// `NC_MinMaxAgg`: min/max aggregates seen.
pub const NC_MinMaxAgg: u32 = 0x001000;
/// `NC_AllowWin`: window functions are allowed here.
pub const NC_AllowWin: u32 = 0x004000;
/// `NC_HasWin`: one or more window functions seen.
pub const NC_HasWin: u32 = 0x008000;
/// `NC_OrderAgg`: has an aggregate other than count/min/max.
pub const NC_OrderAgg: u32 = 0x8000000;

/// `exprProbability`: the probability of a `likelihood()` second argument,
/// scaled to 2^27, or -1 if it is not a constant in 0.0..=1.0.
fn expr_probability(p: &Expr) -> i32 {
    if p.op != TK_FLOAT {
        return -1;
    }
    let r = p.r_value;
    if r > 1.0 {
        return -1;
    }
    (r * 134217728.0) as i32
}

/// The `TK_FUNCTION` case of `resolveExprStep`.
fn resolve_function(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    let n = e.x_list.as_ref().map_or(0, |l| l.n_expr());
    let z_id = e.u_token.clone().unwrap_or_default();
    let saved_allow_flags = nc.nc_flags & (NC_AllowAgg | NC_AllowWin);
    let mut no_such_func = 0;
    let mut wrong_num_args = false;
    let mut is_agg = false;
    let mut p_def = sqlite3_find_function(&z_id, n);
    match &p_def {
        None => {
            if sqlite3_find_function(&z_id, -2).is_none() {
                no_such_func = 1;
            } else {
                wrong_num_args = true;
            }
        }
        Some(def) => {
            is_agg = def.x_finalize;
            if def.func_flags & SQLITE_FUNC_UNLIKELY != 0 {
                e.flags |= EP_Unlikely;
                if n == 2 {
                    e.i_table = expr_probability(&e.x_list.as_ref().expect("args").a[1].p_expr);
                    if e.i_table < 0 {
                        let msg = format!(
                            "second argument to {z_id}() must be a constant between 0.0 and 1.0"
                        );
                        p.error_msg(msg.clone());
                        return Err(Error::Error(msg));
                    }
                } else {
                    // unlikely(X) == likelihood(X, 0.0625); likely(X) ==
                    // likelihood(X, 0.9375).
                    e.i_table = if def.name.starts_with('u') {
                        8388608
                    } else {
                        125829120
                    };
                }
            }
            if def.func_flags & (SQLITE_FUNC_CONSTANT | SQLITE_FUNC_SLOCHNG) != 0 {
                e.flags |= EP_ConstFunc;
            }
            if def.func_flags & SQLITE_FUNC_CONSTANT == 0 {
                if nc.nc_flags & (NC_IdxExpr | NC_PartIdx | NC_GenCol) != 0 {
                    return Err(Error::Unsupported(
                        "vm: functions in index / generated expressions",
                    ));
                }
            } else {
                e.op2 = (nc.nc_flags & NC_SelfRef) as u8;
            }
            if def.func_flags & SQLITE_FUNC_INTERNAL != 0 {
                // Internal-use-only functions are invisible to name
                // resolution outside nested parses.
                no_such_func = 2;
                p_def = None;
            }
        }
    }
    let is_win_flag = p_def
        .as_ref()
        .is_some_and(|d| d.func_flags & SQLITE_FUNC_WINDOW != 0);
    if (is_agg && nc.nc_flags & NC_AllowAgg == 0) || (is_agg && is_win_flag) {
        if is_win_flag {
            let msg = format!("misuse of window function {z_id}()");
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
        // "misuse of aggregate function X()": aggregate contexts belong to
        // the SELECT port; until a caller allows them the legacy engine
        // handles (and reports) the statement.
        return Err(Error::Unsupported(
            "vm: aggregate function outside an aggregate context",
        ));
    } else if no_such_func != 0 {
        // "no such function: X". Application-defined functions registered on
        // the connection are not in the VM's catalogue yet: the legacy
        // engine resolves them (or reports the error).
        return Err(Error::Unsupported("vm: no such (built-in) function"));
    } else if wrong_num_args {
        let msg = format!("wrong number of arguments to function {z_id}()");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    if is_agg {
        // Window functions may not be arguments of aggregate functions.
        nc.nc_flags &= !(NC_AllowWin | NC_AllowAgg);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            resolve_expr_step(p, nc, &mut it.p_expr)?;
        }
    }
    if is_agg {
        let def = p_def.as_ref().expect("aggregate def");
        e.op = TK_AGG_FUNCTION;
        e.op2 = 0;
        nc.nc_flags |= NC_HasAgg
            | ((def.func_flags ^ SQLITE_FUNC_ANYORDER)
                & (SQLITE_FUNC_MINMAX | SQLITE_FUNC_ANYORDER));
    }
    nc.nc_flags |= saved_allow_flags;
    Ok(())
}

/// `resolveExprStep`: resolve `e` and (unless pruned) its children.
fn resolve_expr_step(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    super::tree::check_stack()?; // native-stack guard (see `check_stack`)
    match e.op {
        TK_ID => return lookup_name(p, nc, e),
        TK_FUNCTION => return resolve_function(p, nc, e),
        TK_SELECT | TK_EXISTS => return Err(Error::Unsupported("vm: subqueries")),
        TK_IN if e.x_select.is_some() => return Err(Error::Unsupported("vm: subqueries")),
        TK_NOTNULL | TK_ISNULL => {
            // NOT NULL strength reduction (WHERE clause of a SELECT).
            if let Some(l) = e.p_left.as_deref_mut() {
                resolve_expr_step(p, nc, l)?;
            }
            if e.p_left
                .as_deref()
                .is_some_and(super::expr::sqlite3_expr_can_be_null)
                || nc.nc_flags & NC_Where == 0
            {
                return Ok(());
            }
            e.i_value = i64::from(e.op == TK_NOTNULL);
            e.flags |= EP_IntValue;
            e.op = TK_INTEGER;
            e.p_left = None;
            return Ok(());
        }
        TK_IS | TK_ISNOT | TK_BETWEEN | TK_EQ | TK_NE | TK_LT | TK_LE | TK_GT | TK_GE => {
            if e.op == TK_IS || e.op == TK_ISNOT {
                // `x IS TRUE` → TK_TRUTH
                if let Some(r) = e.p_right.as_deref_mut()
                    && r.op == TK_ID
                    && r.p_left.is_none()
                {
                    let z = r.u_token.clone().unwrap_or_default();
                    if z.eq_ignore_ascii_case("true") || z.eq_ignore_ascii_case("false") {
                        r.op = TK_TRUEFALSE;
                        r.flags |= if z.eq_ignore_ascii_case("true") {
                            EP_IsTrue
                        } else {
                            EP_IsFalse
                        };
                    }
                }
                if e.p_right.as_ref().is_some_and(|r| r.op == TK_TRUEFALSE) {
                    e.op2 = e.op;
                    e.op = TK_TRUTH;
                }
            }
            if e.op != TK_TRUTH {
                let n_left = sqlite3_expr_vector_size(e.left());
                let n_right = if e.op == TK_BETWEEN {
                    let list = e.x_list.as_ref().expect("BETWEEN list");
                    let nr = sqlite3_expr_vector_size(&list.a[0].p_expr);
                    if nr == n_left {
                        sqlite3_expr_vector_size(&list.a[1].p_expr)
                    } else {
                        nr
                    }
                } else {
                    sqlite3_expr_vector_size(e.right())
                };
                if n_left != n_right {
                    let msg = String::from("row value misused");
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
            }
        }
        _ => {}
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        resolve_expr_step(p, nc, l)?;
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        resolve_expr_step(p, nc, r)?;
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            resolve_expr_step(p, nc, &mut it.p_expr)?;
        }
    }
    Ok(())
}

/// `sqlite3ResolveExprNames`: resolve every name in `e`; sets `EP_Agg` on
/// `e` when it contains an aggregate function.
pub fn sqlite3_resolve_expr_names(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    let saved_has_agg = nc.nc_flags & (NC_HasAgg | NC_MinMaxAgg | NC_HasWin | NC_OrderAgg);
    nc.nc_flags &= !(NC_HasAgg | NC_MinMaxAgg | NC_HasWin | NC_OrderAgg);
    resolve_expr_step(p, nc, e)?;
    if nc.nc_flags & NC_HasAgg != 0 {
        e.flags |= EP_Agg;
    }
    nc.nc_flags |= saved_has_agg;
    Ok(())
}
