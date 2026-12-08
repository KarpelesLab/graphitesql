//! whereexpr.c: splitting the WHERE clause into [`WhereTerm`]s and
//! analyzing each term (`exprAnalyze`).

use super::*;
use crate::vm::codegen::tree::Select;

/// `whereClauseInsert`: append `e` (after `sqlite3ExprSkipCollateAndLikely`)
/// as a new term; returns its index.
pub fn where_clause_insert(wc: &mut WhereClause, n_uid: &mut u32, e: Expr, wt_flags: u16) -> usize {
    let truth_prob = if e.has(EP_Unlikely) {
        sqlite3_log_est(e.i_table.max(0) as u64) - 270
    } else {
        1
    };
    let e = skip_collate_and_likely_owned(e);
    wc.a.push(WhereTerm {
        p_expr: e,
        truth_prob,
        wt_flags,
        i_parent: -1,
        uid: *n_uid,
        ..WhereTerm::default()
    });
    *n_uid += 1;
    if wt_flags & TERM_VIRTUAL == 0 {
        wc.n_base = wc.a.len();
    }
    wc.a.len() - 1
}

/// The owned form of `sqlite3ExprSkipCollateAndLikely`.
fn skip_collate_and_likely_owned(mut e: Expr) -> Expr {
    while e.has(EP_Skip | EP_Unlikely) {
        if e.has(EP_Unlikely) && e.op == TK_FUNCTION {
            match e.x_list.take() {
                Some(mut l) if !l.a.is_empty() => e = l.a.swap_remove(0).p_expr,
                _ => break,
            }
        } else if e.op == TK_COLLATE {
            e = *e.p_left.take().expect("COLLATE operand");
        } else {
            break;
        }
    }
    e
}

/// `sqlite3WhereSplit`.
pub fn sqlite3_where_split(wc: &mut WhereClause, n_uid: &mut u32, e: Option<&Expr>, op: u8) {
    wc.op = op;
    let Some(e) = e else { return };
    let e2 = sqlite3_expr_skip_collate_and_likely(e);
    if e2.op != op {
        where_clause_insert(wc, n_uid, e.clone(), 0);
    } else {
        sqlite3_where_split(wc, n_uid, e2.p_left.as_deref(), op);
        sqlite3_where_split(wc, n_uid, e2.p_right.as_deref(), op);
    }
}

/// `exprSelectUsage`.
fn expr_select_usage(ms: &mut WhereMaskSet, s: &Select) -> Bitmask {
    let mut mask = sqlite3_where_expr_list_usage(ms, Some(&s.p_e_list));
    mask |= sqlite3_where_expr_list_usage(ms, s.p_group_by.as_ref());
    mask |= sqlite3_where_expr_list_usage(ms, s.p_order_by.as_ref());
    mask |= sqlite3_where_expr_usage(ms, s.p_where.as_ref());
    mask |= sqlite3_where_expr_usage(ms, s.p_having.as_ref());
    for it in &s.p_src.a {
        if it.using.is_none() {
            mask |= sqlite3_where_expr_usage(ms, it.p_on.as_ref());
        }
    }
    mask
}

/// `sqlite3WhereExprUsageNN`.
pub fn sqlite3_where_expr_usage_nn(ms: &mut WhereMaskSet, e: &Expr) -> Bitmask {
    if e.op == TK_COLUMN && !e.has(EP_FixedCol) {
        return ms.get_mask(e.i_table);
    } else if e.has(EP_TokenOnly | EP_Leaf) {
        return 0;
    }
    // sqlite3WhereExprUsageFull
    let mut mask = if e.op == TK_IF_NULL_ROW {
        ms.get_mask(e.i_table)
    } else {
        0
    };
    if let Some(l) = &e.p_left {
        mask |= sqlite3_where_expr_usage_nn(ms, l);
    }
    if let Some(r) = &e.p_right {
        mask |= sqlite3_where_expr_usage_nn(ms, r);
    } else if let Some(s) = &e.x_select {
        if e.has(EP_VarSelect) {
            ms.b_var_select = true;
        }
        mask |= expr_select_usage(ms, s);
    } else if e.x_list.is_some() {
        mask |= sqlite3_where_expr_list_usage(ms, e.x_list.as_ref());
    }
    mask
}

/// `sqlite3WhereExprUsage`.
pub fn sqlite3_where_expr_usage(ms: &mut WhereMaskSet, e: Option<&Expr>) -> Bitmask {
    e.map_or(0, |e| sqlite3_where_expr_usage_nn(ms, e))
}

/// `sqlite3WhereExprListUsage`.
pub fn sqlite3_where_expr_list_usage(ms: &mut WhereMaskSet, l: Option<&ExprList>) -> Bitmask {
    let mut mask = 0;
    if let Some(l) = l {
        for it in &l.a {
            mask |= sqlite3_where_expr_usage(ms, Some(&it.p_expr));
        }
    }
    mask
}

/// `allowedOp`.
pub fn allowed_op(op: u8) -> bool {
    if op > TK_GE {
        return false;
    }
    if op >= TK_EQ {
        return true;
    }
    op == TK_IN || op == TK_ISNULL || op == TK_IS
}

/// `operatorMask`.
pub fn operator_mask(op: u8) -> u16 {
    if op >= TK_EQ {
        WO_EQ << (op - TK_EQ)
    } else if op == TK_IN {
        WO_IN
    } else if op == TK_ISNULL {
        WO_ISNULL
    } else {
        WO_IS
    }
}

/// `exprCommute`.
pub fn expr_commute(p: &Parse, e: &mut Expr) -> Result<()> {
    let differ = if e.left().op == TK_VECTOR || e.right().op == TK_VECTOR {
        true
    } else {
        let a = sqlite3_binary_compare_coll_seq(p, e.left(), e.p_right.as_deref())?;
        let b = sqlite3_binary_compare_coll_seq(p, e.right(), e.p_left.as_deref())?;
        a.as_ref().map(|c| &c.name) != b.as_ref().map(|c| &c.name)
    };
    if differ {
        e.flags ^= EP_Commuted;
    }
    core::mem::swap(&mut e.p_left, &mut e.p_right);
    if e.op >= TK_GT {
        e.op = ((e.op - TK_GT) ^ 2) + TK_GT;
    }
    Ok(())
}

/// `exprMightBeIndexed` (expression indexes are not in the VM schema):
/// the cursor and column of a plain column reference.
fn expr_might_be_indexed(e: &Expr, op: u8) -> Option<(i32, i32)> {
    let mut e = e;
    if e.op == TK_VECTOR
        && (TK_GT..=TK_GE).contains(&op)
        && let Some(l) = &e.x_list
    {
        e = &l.a[0].p_expr;
    }
    if e.op == TK_COLUMN {
        Some((e.i_table, e.i_column as i32))
    } else {
        None
    }
}

/// `sqlite3ExprCollSeqMatch`.
fn expr_coll_seq_match(p: &Parse, a: &Expr, b: &Expr) -> Result<bool> {
    let c1 = sqlite3_expr_coll_seq(p, a)?;
    let c2 = sqlite3_expr_coll_seq(p, b)?;
    let n1 = c1.as_ref().map_or("BINARY", |c| c.name.as_str());
    let n2 = c2.as_ref().map_or("BINARY", |c| c.name.as_str());
    Ok(n1.eq_ignore_ascii_case(n2))
}

/// `termIsEquivalence`.
fn term_is_equivalence(p: &Parse, e: &Expr, src: &SrcList) -> Result<bool> {
    if e.op != TK_EQ && e.op != TK_IS {
        return Ok(false);
    }
    if e.has(EP_OuterON | EP_Collate) {
        return Ok(false);
    }
    if e.op == TK_IS && src.a.len() >= 2 && src.a[0].jointype & JT_LTORJ != 0 {
        return Ok(false);
    }
    let aff1 = sqlite3_expr_affinity(e.left());
    let aff2 = sqlite3_expr_affinity(e.right());
    if aff1 != aff2 && (!is_numeric_affinity(aff1) || !is_numeric_affinity(aff2)) {
        return Ok(false);
    }
    expr_coll_seq_match(p, e.left(), e.right())
}

/// `transferJoinMarkings`.
fn transfer_join_markings(derived: &mut Expr, base: &Expr) {
    if base.has(EP_OuterON | EP_InnerON) {
        derived.flags |= base.flags & (EP_OuterON | EP_InnerON);
        derived.w_i_join = base.w_i_join;
    }
}

/// `markTermAsChild`.
fn mark_term_as_child(wc: &mut WhereClause, i_child: usize, i_parent: usize) {
    wc.a[i_child].i_parent = i_parent as i32;
    wc.a[i_child].truth_prob = wc.a[i_parent].truth_prob;
    wc.a[i_parent].n_child += 1;
}

/// The context `exprAnalyze` needs (`pWC->pWInfo`).
pub struct AnalyzeCtx<'a> {
    /// `pWInfo->pTabList`.
    pub src: &'a SrcList,
    /// `pWInfo->sMaskSet`.
    pub ms: &'a mut WhereMaskSet,
    /// The term-uid allocator.
    pub n_uid: &'a mut u32,
}

/// `exprAnalyze`.
pub fn expr_analyze(
    p: &mut Parse,
    cx: &mut AnalyzeCtx<'_>,
    wc: &mut WhereClause,
    idx_term: usize,
) -> Result<()> {
    let mut extra_right: Bitmask = 0;
    loop {
        // exprAnalyze_restart:
        cx.ms.b_var_select = false;
        let e = wc.a[idx_term].p_expr.clone();
        let prereq_left = sqlite3_where_expr_usage(cx.ms, e.p_left.as_deref());
        let op = e.op;
        let mut prereq_all;
        if op == TK_IN {
            let r = if let Some(s) = &e.x_select {
                expr_select_usage(cx.ms, s)
            } else {
                sqlite3_where_expr_list_usage(cx.ms, e.x_list.as_ref())
            };
            wc.a[idx_term].prereq_right = r;
            prereq_all = prereq_left | r;
        } else {
            let r = sqlite3_where_expr_usage(cx.ms, e.p_right.as_deref());
            wc.a[idx_term].prereq_right = r;
            if e.p_left.is_none()
                || e.has(EP_xIsSelect | EP_IfNullRow)
                || e.x_list.is_some()
                || e.x_select.is_some()
            {
                prereq_all = sqlite3_where_expr_usage_nn(cx.ms, &e);
            } else {
                prereq_all = prereq_left | r;
            }
        }
        if cx.ms.b_var_select {
            wc.a[idx_term].wt_flags |= TERM_VARSELECT;
        }
        let e = &mut wc.a[idx_term].p_expr;
        if e.has(EP_OuterON | EP_InnerON) {
            let x = cx.ms.get_mask(e.w_i_join);
            if e.has(EP_OuterON) {
                prereq_all |= x;
                extra_right = x.wrapping_sub(1);
            } else if (prereq_all >> 1) >= x {
                e.flags &= !EP_InnerON;
            }
        }
        let t = &mut wc.a[idx_term];
        t.prereq_all = prereq_all;
        t.left_cursor = -1;
        t.i_parent = -1;
        t.e_operator = 0;
        if allowed_op(op) {
            let e = &t.p_expr;
            let left = sqlite3_expr_skip_collate(e.left());
            let right = e.p_right.as_deref().map(sqlite3_expr_skip_collate);
            let op_mask = if t.prereq_right & prereq_left == 0 {
                WO_ALL
            } else {
                WO_EQUIV
            };
            let mut left = left;
            if t.i_field > 0
                && let Some(l) = &left.x_list
            {
                left = &l.a[(t.i_field - 1) as usize].p_expr;
            }
            let left_cc = expr_might_be_indexed(left, op);
            let right_cc = right
                .filter(|r| !r.has(EP_FixedCol))
                .and_then(|r| expr_might_be_indexed(r, op));
            if let Some((c, col)) = left_cc {
                t.left_cursor = c;
                t.left_column = col;
                t.e_operator = operator_mask(op) & op_mask;
            }
            if op == TK_IS {
                t.wt_flags |= TERM_IS;
            }
            if let Some((c, col)) = right_cc {
                let mut e_extra_op = 0u16;
                let i_new;
                if t.left_cursor >= 0 {
                    let dup = t.p_expr.clone();
                    i_new = where_clause_insert(wc, cx.n_uid, dup, TERM_VIRTUAL | TERM_DYNAMIC);
                    mark_term_as_child(wc, i_new, idx_term);
                    if op == TK_IS {
                        wc.a[i_new].wt_flags |= TERM_IS;
                    }
                    wc.a[idx_term].wt_flags |= TERM_COPIED;
                    if term_is_equivalence(p, &wc.a[i_new].p_expr, cx.src)? {
                        wc.a[idx_term].e_operator |= WO_EQUIV;
                        e_extra_op = WO_EQUIV;
                    }
                } else {
                    i_new = idx_term;
                }
                let n = &mut wc.a[i_new];
                expr_commute(p, &mut n.p_expr)?;
                n.left_cursor = c;
                n.left_column = col;
                n.prereq_right = prereq_left | extra_right;
                n.prereq_all = prereq_all;
                n.e_operator = (operator_mask(n.p_expr.op) + e_extra_op) & op_mask;
            } else if op == TK_ISNULL
                && !t.p_expr.has(EP_OuterON)
                && !sqlite3_expr_can_be_null(left)
            {
                let e = &mut t.p_expr;
                e.op = TK_TRUEFALSE;
                e.u_token = Some("false".into());
                e.flags |= EP_IsFalse;
                t.prereq_all = 0;
                t.e_operator = 0;
            }
        } else if op == TK_BETWEEN && wc.op == TK_AND {
            let e = wc.a[idx_term].p_expr.clone();
            let list = e.x_list.as_ref().expect("BETWEEN operands");
            for (i, &o) in [TK_GE, TK_LE].iter().enumerate() {
                let mut ne = Expr::pexpr(o, Some(e.left().clone()), Some(list.a[i].p_expr.clone()));
                transfer_join_markings(&mut ne, &e);
                let i_new = where_clause_insert(wc, cx.n_uid, ne, TERM_VIRTUAL | TERM_DYNAMIC);
                expr_analyze(p, cx, wc, i_new)?;
                mark_term_as_child(wc, i_new, idx_term);
            }
        } else if op == TK_OR && !wc.a[idx_term].p_expr.has(EP_Collate) {
            let e = &wc.a[idx_term].p_expr;
            let alt = sqlite3_expr_simplified_and_or(e);
            if !core::ptr::eq(alt, e) {
                let alt = sqlite3_expr_skip_collate_and_likely(alt).clone();
                wc.a[idx_term].p_expr = alt;
                continue;
            }
            if prereq_all != 0 {
                // exprAnalyzeOrTerm (OR-to-IN, two-way combination and the
                // multi-index OR optimization) is not ported.
                return Err(Error::Unsupported("vm: OR terms in WHERE"));
            }
        } else if op == TK_NOTNULL {
            let e = wc.a[idx_term].p_expr.clone();
            let l = e.left();
            if l.op == TK_COLUMN && l.i_column >= 0 && !e.has(EP_OuterON) {
                let ne = Expr::pexpr(TK_GT, Some(l.clone()), Some(Expr::leaf(TK_NULL)));
                let i_new =
                    where_clause_insert(wc, cx.n_uid, ne, TERM_VIRTUAL | TERM_DYNAMIC | TERM_VNULL);
                let n = &mut wc.a[i_new];
                n.prereq_right = 0;
                n.left_cursor = l.i_table;
                n.left_column = l.i_column as i32;
                n.e_operator = WO_GT;
                mark_term_as_child(wc, i_new, idx_term);
                wc.a[idx_term].wt_flags |= TERM_COPIED;
                wc.a[i_new].prereq_all = wc.a[idx_term].prereq_all;
            }
        } else if op == TK_FUNCTION && wc.op == TK_AND {
            let z = wc.a[idx_term].p_expr.u_token.as_deref().unwrap_or("");
            if ["like", "glob", "regexp", "match"]
                .iter()
                .any(|n| z.eq_ignore_ascii_case(n))
            {
                return Err(Error::Unsupported("vm: LIKE/GLOB optimization"));
            }
        }
        break;
    }

    // Vector == / IS terms are split into one term per field.
    let e = &wc.a[idx_term].p_expr;
    if (e.op == TK_EQ || e.op == TK_IS)
        && (e.left().op == TK_VECTOR || e.left().op == TK_SELECT)
        && wc.op == TK_AND
    {
        return Err(Error::Unsupported("vm: vector comparison terms"));
    }
    if e.op == TK_IN && e.left().op == TK_VECTOR {
        return Err(Error::Unsupported("vm: vector IN terms"));
    }
    wc.a[idx_term].prereq_right |= extra_right;
    Ok(())
}

/// `sqlite3WhereExprAnalyze`: analyze the terms from last to first, so the
/// virtual terms added on the way are not reanalyzed.
pub fn sqlite3_where_expr_analyze(p: &mut Parse, w: &mut WhereInfo) -> Result<()> {
    let mut cx = AnalyzeCtx {
        src: &w.p_tab_list,
        ms: &mut w.mask_set,
        n_uid: &mut w.n_uid,
    };
    for i in (0..w.wc.a.len()).rev() {
        expr_analyze(p, &mut cx, &mut w.wc, i)?;
    }
    Ok(())
}
