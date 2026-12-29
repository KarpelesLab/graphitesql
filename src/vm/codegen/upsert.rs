//! UPSERT (upsert.c): the `ON CONFLICT` clauses of an INSERT —
//! `sqlite3UpsertAnalyzeTarget` (match each conflict target to the rowid or
//! a UNIQUE index), `sqlite3UpsertOfIndex`, `sqlite3UpsertNextIsIPK` and
//! `sqlite3UpsertDoUpdate`.
//!
//! The list of clauses is a slice (`pNextUpsert` is the next element).
//! `DO UPDATE` runs `sqlite3Update` in upsert mode
//! ([`super::update::sqlite3_update_impl`]); the `excluded.*` references
//! of its SET and WHERE are turned into `TK_REGISTER` nodes before name
//! resolution ([`upsert_rewrite_excluded`], the `NC_UUpsert` branch of
//! `lookupName`).

use super::Parse;
use super::delete::index_self_expr;
use super::expr::sqlite3_expr_compare;
use super::is_rowid_name;
use super::resolve::{NC_PartIdx, NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::P4;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// One `ON CONFLICT` clause (`struct Upsert`).
#[derive(Debug, Clone, Default)]
pub struct Upsert {
    /// `pUpsertTarget`: the conflict-target columns (`None` for a bare
    /// `ON CONFLICT`).
    pub p_upsert_target: Option<ExprList>,
    /// `pUpsertTargetWhere`.
    pub p_upsert_target_where: Option<Expr>,
    /// `pUpsertSet`: the `DO UPDATE SET` assignments.
    pub p_upsert_set: Vec<(String, Expr)>,
    /// `pUpsertWhere`: the `DO UPDATE … WHERE`.
    pub p_upsert_where: Option<Expr>,
    /// `isDoUpdate`.
    pub is_do_update: bool,
    /// `isDup`: a redundant clause that can never fire.
    pub is_dup: bool,
    /// `pUpsertIdx`: the UNIQUE index the target matches, as a position in
    /// `pTab->pIndex`; `None` for the rowid / INTEGER PRIMARY KEY.
    pub p_upsert_idx: Option<usize>,
    /// `pUpsertSrc`: the INSERT's table.
    pub p_upsert_src: Option<SrcList>,
    /// `regData`: first register of the would-be-inserted row.
    pub reg_data: i32,
    /// `iDataCur`.
    pub i_data_cur: i32,
    /// `iIdxCur`.
    pub i_idx_cur: i32,
    /// The first target term's explicit `NULLS FIRST` (`true`) / `NULLS
    /// LAST` (`false`), for `sqlite3HasExplicitNulls`.
    pub target_nulls_first: Option<bool>,
}

/// The parse.y actions for the `ON CONFLICT` clauses (`sqlite3UpsertNew`).
pub fn upserts_from_ast(p: &mut Parse, list: &[ast::Upsert]) -> Result<Vec<Upsert>> {
    let mut out = Vec::with_capacity(list.len());
    for u in list {
        let p_upsert_target = if u.target.is_empty() && !u.target_exprs.is_empty() {
            // An expression target (`ON CONFLICT(lower(x))`).
            let mut l = ExprList::default();
            for e in &u.target_exprs {
                l.append(expr_from_ast(e, &mut p.vars)?);
            }
            Some(l)
        } else if u.target.is_empty() {
            None
        } else {
            let mut l = ExprList::default();
            for (k, name) in u.target.iter().enumerate() {
                let mut e = Expr::leaf(TK_ID);
                e.u_token = Some(name.clone());
                // The token's offset (tokenExpr), or EP_FromDDL in a
                // trigger body.
                if p.vars.from_ddl {
                    e.flags |= crate::vm::codegen::tree::EP_FromDDL;
                } else if let Some(Some((start, _))) = u.target_spans.get(k).map(|s| s.0) {
                    e.w_i_ofst = i32::try_from(start).unwrap_or(-1);
                }
                l.append(e);
            }
            Some(l)
        };
        let p_upsert_target_where = match &u.target_where {
            Some(w) => Some(expr_from_ast(w, &mut p.vars)?),
            None => None,
        };
        let mut up = Upsert {
            p_upsert_target,
            p_upsert_target_where,
            target_nulls_first: u.target_nulls_first,
            ..Upsert::default()
        };
        if let ast::UpsertAction::Update {
            assignments,
            where_clause,
        } = &u.action
        {
            up.is_do_update = true;
            // The setlist in source order, the row assignments at their
            // place (sqlite3ExprListAppendVector).
            let mut ri = 0;
            let row = |p: &mut Parse, set: &mut Vec<(String, Expr)>, ri: usize| {
                let (cols, sel) = &u.row_assignments[ri];
                super::update::expr_list_append_vector(p, set, cols, sel)
            };
            for (i, (name, e)) in assignments.iter().enumerate() {
                while ri < u.row_assignments.len() && u.row_assignment_at.get(ri) == Some(&i) {
                    row(p, &mut up.p_upsert_set, ri)?;
                    ri += 1;
                }
                up.p_upsert_set
                    .push((name.clone(), expr_from_ast(e, &mut p.vars)?));
            }
            while ri < u.row_assignments.len() {
                row(p, &mut up.p_upsert_set, ri)?;
                ri += 1;
            }
            up.p_upsert_where = match where_clause {
                Some(w) => Some(expr_from_ast(w, &mut p.vars)?),
                None => None,
            };
        }
        out.push(up);
    }
    Ok(out)
}

/// The English ordinal of `n` (`%r` in `sqlite3_snprintf`).
fn ordinal(n: usize) -> String {
    let suffix = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// `sqlite3UpsertAnalyzeTarget`: resolve each conflict target and find the
/// UNIQUE index (or the rowid) it names.
pub fn sqlite3_upsert_analyze_target(
    p: &mut Parse,
    tab_list: &mut SrcList,
    all: &mut [Upsert],
) -> Result<()> {
    let tab = tab_list.a[0].p_tab.clone().expect("table");
    let n_all = all.len();
    for n_clause in 0..n_all {
        if all[n_clause].p_upsert_target.is_none() {
            break;
        }
        {
            let u = &mut all[n_clause];
            let mut nc = NameContext {
                p_src_list: Some(tab_list),
                nc_flags: 0,
            };
            for it in &mut u.p_upsert_target.as_mut().expect("target").a {
                sqlite3_resolve_expr_names(p, &mut nc, &mut it.p_expr)?;
            }
            if let Some(w) = &mut u.p_upsert_target_where {
                sqlite3_resolve_expr_names(p, &mut nc, w)?;
            }
        }
        let target = all[n_clause].p_upsert_target.clone().expect("target");
        // The rowid of the table?
        if tab.has_rowid()
            && target.a.len() == 1
            && target.a[0].p_expr.op == TK_COLUMN
            && target.a[0].p_expr.i_column == XN_ROWID
        {
            continue;
        }
        let mut found = None;
        for (ix, idx) in tab.p_index.iter().enumerate() {
            if !idx.is_unique() {
                continue;
            }
            let nn = idx.n_key_col as usize;
            if target.a.len() != nn {
                continue;
            }
            if let Some(pw) = &idx.p_part_idx_where {
                let Some(tw) = all[n_clause].p_upsert_target_where.clone() else {
                    continue;
                };
                let i_cursor = tab_list.a[0].i_cursor;
                let pe = index_self_expr(p, &tab, pw, -1, NC_PartIdx)?;
                if sqlite3_expr_compare(Some(&tw), Some(&pe), i_cursor) != 0 {
                    continue;
                }
            }
            // Every index column must match some target term, and every
            // target term some index column (`upsertIdxColExpr`: the column
            // or expression under the index's collation;
            // `sqlite3ExprCompare` < 2 ignores a missing COLLATE).
            let i_cursor = tab_list.a[0].i_cursor;
            let mut idx_cols = Vec::with_capacity(nn);
            for ii in 0..nn {
                let coll = idx
                    .az_coll
                    .get(ii)
                    .cloned()
                    .flatten()
                    .unwrap_or_else(|| String::from("BINARY"));
                let inner = if idx.ai_column[ii] == crate::vm::schema::XN_EXPR {
                    let Some(Some(ae)) = idx.a_col_expr.get(ii) else {
                        return Err(super::internal_error("index expression column"));
                    };
                    index_self_expr(p, &tab, ae, -1, super::resolve::NC_IdxExpr)?
                } else {
                    let mut c = Expr::leaf(TK_COLUMN);
                    c.i_table = i_cursor;
                    c.i_column = idx.ai_column[ii];
                    c
                };
                let e = if inner.op == TK_COLLATE {
                    inner
                } else {
                    let mut c = Expr::pexpr(TK_COLLATE, Some(inner), None);
                    c.u_token = Some(coll);
                    c
                };
                idx_cols.push(e);
            }
            let hit = |t: &Expr, e: &Expr| sqlite3_expr_compare(Some(t), Some(e), i_cursor) < 2;
            let mut m_target: u64 = 0;
            let mut all_hit = true;
            for e in &idx_cols {
                let mut b_hit = false;
                for (jj, t) in target.a.iter().enumerate() {
                    if hit(&t.p_expr, e) {
                        b_hit = true;
                        if jj < 64 {
                            m_target |= 1u64 << jj;
                        }
                    }
                }
                if !b_hit {
                    all_hit = false;
                    break;
                }
            }
            if !all_hit {
                continue;
            }
            let full = if nn < 64 { (1u64 << nn) - 1 } else { u64::MAX };
            if m_target != full {
                continue;
            }
            if nn > 64
                && target
                    .a
                    .iter()
                    .skip(64)
                    .any(|t| !idx_cols.iter().any(|e| hit(&t.p_expr, e)))
            {
                continue;
            }
            found = Some(ix);
            break;
        }
        match found {
            Some(ix) => {
                all[n_clause].p_upsert_idx = Some(ix);
                if sqlite3_upsert_of_index(all, Some(ix)) != Some(n_clause) {
                    all[n_clause].is_dup = true;
                }
            }
            None => {
                let which = if n_clause == 0 && n_all == 1 {
                    String::new()
                } else {
                    format!("{} ", ordinal(n_clause + 1))
                };
                let msg = format!(
                    "{which}ON CONFLICT clause does not match any PRIMARY KEY or UNIQUE constraint"
                );
                p.error_msg(msg.clone());
                return Err(Error::Error(msg));
            }
        }
    }
    Ok(())
}

/// `sqlite3UpsertNextIsIPK`: whether the clause after `i` (skipping
/// duplicates) is the one for the rowid, or there is none.
pub fn sqlite3_upsert_next_is_ipk(all: &[Upsert], i: usize) -> bool {
    let mut n = i + 1;
    loop {
        let Some(next) = all.get(n) else {
            return true;
        };
        if next.p_upsert_target.is_none() || next.p_upsert_idx.is_none() {
            return true;
        }
        if !next.is_dup {
            return false;
        }
        n += 1;
    }
}

/// `sqlite3UpsertOfIndex`: the first clause that applies to index `idx`
/// (`None` = the rowid), including a target-less catch-all.
pub fn sqlite3_upsert_of_index(all: &[Upsert], idx: Option<usize>) -> Option<usize> {
    all.iter()
        .position(|u| u.p_upsert_target.is_none() || u.p_upsert_idx == idx)
}

/// The `excluded.*` branch of `lookupName` (`NC_UUpsert`): a reference to
/// column `X` of the would-be-inserted row becomes a `TK_REGISTER` (with
/// `op2 == TK_COLUMN`, keeping the column's affinity and collation)
/// reading `regData + storage(X)`.
pub fn upsert_rewrite_excluded(e: &mut Expr, tab: &Rc<Table>, reg_data: i32) {
    rewrite_excluded(e, tab, reg_data);
}

/// [`upsert_rewrite_excluded`]; whether a reference was rewritten.
fn rewrite_excluded(e: &mut Expr, tab: &Rc<Table>, reg_data: i32) -> bool {
    if e.op == TK_ID
        && e.p_left
            .as_ref()
            .and_then(|l| l.u_token.as_deref())
            .is_some_and(|t| t.eq_ignore_ascii_case("excluded"))
        // `DB.excluded.X` is no reference to the row (lookupName's
        // `zDb==0` condition): the resolver reports it.
        && e.p_left.as_ref().is_some_and(|l| l.p_left.is_none())
    {
        let z = e.u_token.clone().unwrap_or_default();
        let i_col: i16 = match tab.column_index(&z) {
            Some(j) if j as i16 == tab.i_pkey => -1,
            Some(j) => j as i16,
            None if is_rowid_name(&z) && tab.tab_flags & TF_NO_VISIBLE_ROWID == 0 => -1,
            // "no such column: excluded.X" from the resolver.
            None => return false,
        };
        e.op = TK_REGISTER;
        e.op2 = TK_COLUMN;
        e.i_column = i_col;
        e.y_tab = Some(tab.clone());
        e.i_table = reg_data + tab.column_to_storage(i_col) as i32;
        e.p_left = None;
        return true;
    }
    let mut hit = false;
    if let Some(l) = e.p_left.as_deref_mut() {
        hit |= rewrite_excluded(l, tab, reg_data);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        hit |= rewrite_excluded(r, tab, reg_data);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            hit |= rewrite_excluded(&mut it.p_expr, tab, reg_data);
        }
    }
    // A subquery: lookupName reaches the upsert's name context through
    // the outer ones (unless a FROM term of its own is named `excluded`),
    // which makes it correlated (`pNC->nRef` of every context in between).
    if let Some(sel) = e.x_select.as_deref_mut()
        && rewrite_excluded_select(sel, tab, reg_data)
    {
        sel.sel_flags |= SF_Correlated;
        e.flags |= EP_VarSelect;
        hit = true;
    }
    hit
}

/// [`rewrite_excluded`] in the expressions of a subquery.
fn rewrite_excluded_select(sel: &mut Select, tab: &Rc<Table>, reg_data: i32) -> bool {
    let mut shadowed = false;
    let mut x = Some(&*sel);
    while let Some(s) = x {
        shadowed |= s.p_src.a.iter().any(|it| {
            it.z_alias
                .as_deref()
                .unwrap_or(&it.z_name)
                .eq_ignore_ascii_case("excluded")
        });
        x = s.p_prior.as_deref();
    }
    if shadowed {
        return false;
    }
    let mut hit = false;
    super::returning::select_exprs_mut(sel, &mut |e| hit |= rewrite_excluded(e, tab, reg_data));
    super::returning::select_from_subqueries_mut(sel, &mut |s| {
        if rewrite_excluded_select(s, tab, reg_data) {
            s.sel_flags |= SF_Correlated;
            hit = true;
        }
    });
    hit
}

/// `sqlite3UpsertDoUpdate`: code the `DO UPDATE` of the clause that
/// applies to index `idx` (`None`: the rowid), whose conflicting entry is
/// under cursor `i_cur`.
pub fn sqlite3_upsert_do_update(
    p: &mut Parse,
    all: &mut [Upsert],
    tab: &Rc<Table>,
    idx: Option<usize>,
    i_cur: i32,
) -> Result<()> {
    let i_data_cur = all[0].i_data_cur;
    let c = sqlite3_upsert_of_index(all, idx).expect("upsert clause");
    p.v.noop_comment("Begin DO UPDATE of UPSERT");
    if let Some(ix) = idx
        && i_cur != i_data_cur
    {
        if tab.has_rowid() {
            let reg_rowid = p.get_temp_reg();
            p.v.add_op2(OP_IdxRowid, i_cur, reg_rowid);
            p.v.add_op3(OP_SeekRowid, i_data_cur, 0, reg_rowid);
            p.release_temp_reg(reg_rowid);
        } else {
            let pk = tab.pk_index().expect("PRIMARY KEY").clone();
            let index = tab.p_index[ix].clone();
            let n_pk = pk.n_key_col as i32;
            let i_pk = p.n_mem + 1;
            p.n_mem += n_pk;
            for (i, &c) in pk.ai_column.iter().take(n_pk as usize).enumerate() {
                let k = index.table_column_to_index(c);
                p.v.add_op3(OP_Column, i_cur, k, i_pk + i as i32);
                p.v.comment(format!("{}.{}", index.name, tab.a_col[c as usize].name));
            }
            let i = p.v.add_op4_int(OP_Found, i_data_cur, 0, i_pk, n_pk);
            p.v.add_op4(
                OP_Halt,
                11, // SQLITE_CORRUPT
                OE_ABORT as i32,
                0,
                P4::Static("corrupt database"),
            );
            p.may_abort();
            p.v.jump_here(i);
        }
    }
    let src = all[0].p_upsert_src.clone().expect("upsert source");
    // excluded.* columns of type REAL need to be converted to a hard real.
    let reg_data = all[0].reg_data;
    for (i, col) in tab.a_col.iter().enumerate() {
        if col.affinity == SQLITE_AFF_REAL {
            let i_storage = reg_data + tab.column_to_storage(i as i16) as i32;
            p.v.add_op1(OP_RealAffinity, i_storage);
        }
    }
    let u = all[c].clone();
    // sqlite3ExprListDup of the SET list: the copy of a row assignment's
    // subquery is not coded yet (`pLeft->iTable` is 0).
    for (_, e) in &u.p_upsert_set {
        if e.op == TK_SELECT_COLUMN
            && let Some(v) = (e.i_row_vector as usize)
                .checked_sub(1)
                .and_then(|k| p.upd.row_vectors.get_mut(k))
        {
            v.1 = 0;
        }
    }
    // sqlite3Update stops at an error (`goto update_cleanup`) and the
    // INSERT goes on coding (its AFTER triggers): the error stands.
    match super::update::sqlite3_update_impl(
        p,
        src,
        u.p_upsert_set.clone(),
        u.p_upsert_where.clone(),
        OE_ABORT,
        Some(&u),
    ) {
        Err(Error::Error(m)) if p.z_err_msg.as_ref().is_none_or(|z| *z == m) => {
            p.z_err_msg = Some(m);
        }
        r => r?,
    }
    p.v.noop_comment("End DO UPDATE of UPSERT");
    Ok(())
}
