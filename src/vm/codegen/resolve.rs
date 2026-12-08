//! Name resolution (resolve.c): bind identifiers to table columns.
//!
//! Ports `lookupName` and the parts of `resolveExprStep` this VM uses so far
//! (one level of `NameContext`, no correlated subqueries, no result-alias
//! references yet — those return `Unsupported`).

use super::Parse;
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
                    // Two tables with the same column: ambiguous.
                    cnt += 1;
                    continue;
                }
                cnt += 1;
                p_match = Some(idx);
                e.i_column = if j as i16 == tab.i_pkey { -1 } else { j as i16 };
                e.y_tab = Some(tab.clone());
                e.i_table = item.i_cursor;
            } else if cnt == 0 && tab.has_rowid() {
                cnt_tab += 1;
                p_match = Some(idx);
                e.y_tab = Some(tab.clone());
                e.i_table = item.i_cursor;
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

/// `sqlite3ResolveExprNames` / `resolveExprStep`: resolve every name in `e`.
pub fn sqlite3_resolve_expr_names(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    match e.op {
        TK_ID => return lookup_name(p, nc, e),
        TK_IS | TK_ISNOT => {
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
        TK_SELECT => return Err(Error::Unsupported("vm: subqueries")),
        _ => {}
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        sqlite3_resolve_expr_names(p, nc, l)?;
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        sqlite3_resolve_expr_names(p, nc, r)?;
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            sqlite3_resolve_expr_names(p, nc, &mut it.p_expr)?;
        }
    }
    Ok(())
}
