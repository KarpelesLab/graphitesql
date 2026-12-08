//! UPSERT (upsert.c): the `ON CONFLICT` clauses of an INSERT —
//! `sqlite3UpsertAnalyzeTarget` (match each conflict target to the rowid or
//! a UNIQUE index), `sqlite3UpsertOfIndex`, `sqlite3UpsertNextIsIPK` and
//! `sqlite3UpsertDoUpdate`.
//!
//! The list of clauses is a slice (`pNextUpsert` is the next element).
//! `DO UPDATE` is not ported yet: its code generation runs `sqlite3Update`
//! in upsert mode, which `update.rs` does not offer, so
//! [`sqlite3_upsert_do_update`] returns `Unsupported`.

use super::Parse;
use super::resolve::{NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::schema::*;
use alloc::format;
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
}

/// The parse.y actions for the `ON CONFLICT` clauses (`sqlite3UpsertNew`).
pub fn upserts_from_ast(p: &mut Parse, list: &[ast::Upsert]) -> Result<Vec<Upsert>> {
    let mut out = Vec::with_capacity(list.len());
    for u in list {
        let p_upsert_target = if u.target.is_empty() {
            None
        } else {
            let mut l = ExprList::default();
            for name in &u.target {
                let mut e = Expr::leaf(TK_ID);
                e.u_token = Some(name.clone());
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
            ..Upsert::default()
        };
        if let ast::UpsertAction::Update {
            assignments,
            where_clause,
        } = &u.action
        {
            up.is_do_update = true;
            for (name, e) in assignments {
                up.p_upsert_set
                    .push((name.clone(), expr_from_ast(e, &mut p.vars)?));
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
            if idx.p_part_idx_where.is_some() {
                // Partial indexes are not modelled by the VM schema.
                return Err(Error::Unsupported("vm: upsert on a partial index"));
            }
            // Every index column must match some target term (a target
            // column without COLLATE matches any collation), and every
            // target term some index column.
            let mut m_target: u64 = 0;
            let mut all_hit = true;
            for &i_col in idx.ai_column.iter().take(nn) {
                let mut b_hit = false;
                for (jj, t) in target.a.iter().enumerate() {
                    let e = &t.p_expr;
                    let same_col = e.op == TK_COLUMN && e.i_column == i_col;
                    let coll_ok = e.op != TK_COLLATE;
                    if same_col && coll_ok {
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
            if nn > 64 {
                return Err(Error::Unsupported("vm: upsert target wider than 64"));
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

/// `sqlite3UpsertDoUpdate`: not ported yet (needs `sqlite3Update` in upsert
/// mode from update.rs).
pub fn sqlite3_upsert_do_update(
    _p: &mut Parse,
    _all: &mut [Upsert],
    _tab: &Table,
    _idx: Option<usize>,
    _i_cur: i32,
) -> Result<()> {
    Err(Error::Unsupported("vm: ON CONFLICT DO UPDATE"))
}
