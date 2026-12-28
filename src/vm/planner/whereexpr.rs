//! whereexpr.c: splitting the WHERE clause into [`WhereTerm`]s and
//! analyzing each term (`exprAnalyze`).

use super::*;
use crate::vm::codegen::subquery::sqlite3_expr_for_vector_field;
use crate::vm::codegen::tree::Select;
use alloc::string::String;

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
        // `fg.isSubquery`: a FROM-clause subquery may be correlated too.
        if let Some(sub) = &it.p_select {
            mask |= expr_select_usage(ms, sub);
        }
        if it.using.is_none() {
            mask |= sqlite3_where_expr_usage(ms, it.p_on.as_ref());
        }
        // Virtual-table area: `fg.isTabFunc`.
        if it.func_args.is_some() {
            mask |= sqlite3_where_expr_list_usage(ms, it.func_args.as_ref());
        }
    }
    // The other arms of a compound (`pS = pS->pPrior`).
    if let Some(prior) = &s.p_prior {
        mask |= expr_select_usage(ms, prior);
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

/// `exprMightBeIndexed`: the cursor and column of a column reference, or
/// `(cursor, XN_EXPR)` when `e` is the key expression of an index.
fn expr_might_be_indexed(p: &Parse, src: &SrcList, e: &Expr, op: u8) -> Option<(i32, i32)> {
    let mut e = e;
    if e.op == TK_VECTOR
        && (TK_GT..=TK_GE).contains(&op)
        && let Some(l) = &e.x_list
    {
        e = &l.a[0].p_expr;
    }
    if e.op == TK_COLUMN {
        return Some((e.i_table, e.i_column as i32));
    }
    // exprMightBeIndexed2: the first FROM term with an index on `e`.
    for item in &src.a {
        let Some(tab) = &item.p_tab else { continue };
        for ix in &tab.p_index {
            if ix.a_col_expr.is_empty() {
                continue;
            }
            let Some(x) = index_exprs(p, ix) else {
                continue;
            };
            for (i, &c) in ix.ai_column[..ix.n_key_col as usize].iter().enumerate() {
                if c != XN_EXPR {
                    continue;
                }
                if let Some(Some(c)) = x.a_col_expr.get(i)
                    && super::where_::sqlite3_expr_compare_skip(Some(e), Some(c), item.i_cursor)
                        == 0
                    && !sqlite3_expr_is_constant(c)
                {
                    return Some((item.i_cursor, XN_EXPR as i32));
                }
            }
        }
    }
    None
}

/// `sqlite3ExprCollSeqMatch`.
pub(crate) fn expr_coll_seq_match(p: &Parse, a: &Expr, b: &Expr) -> Result<bool> {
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
pub(super) fn mark_term_as_child(wc: &mut WhereClause, i_child: usize, i_parent: usize) {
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
            // `if( sqlite3ExprCheckIN(pParse, pExpr) ) return;` (the error
            // is recorded; coding goes on).
            match crate::vm::codegen::expr::sqlite3_expr_check_in(p, &e) {
                Ok(()) => {}
                Err(crate::error::Error::Error(m)) => {
                    crate::vm::codegen::expr::soft_error(p, m);
                    return Ok(());
                }
                Err(err) => return Err(err),
            }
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
            let left_cc = expr_might_be_indexed(p, cx.src, left, op);
            let right_cc = right
                .and_then(|r| expr_might_be_indexed(p, cx.src, r, op))
                .filter(|_| !right.is_some_and(|r| r.has(EP_FixedCol)));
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
            expr_analyze_or_term(p, cx, wc, idx_term)?;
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
            let e = wc.a[idx_term].p_expr.clone();
            if let Some((str1, is_complete, no_case)) = is_like_or_glob(p, &e)? {
                expr_analyze_like(p, cx, wc, idx_term, &e, str1, is_complete, no_case)?;
            }
        }
        break;
    }

    // tag-20220128a: a vector == or IS term is split into one term per
    // field, which completely replace the original.
    let e = wc.a[idx_term].p_expr.clone();
    let n_left = if e.op == TK_EQ || e.op == TK_IS {
        sqlite3_expr_vector_size(e.left())
    } else {
        0
    };
    if n_left > 1
        && sqlite3_expr_vector_size(e.right()) == n_left
        && (!e.left().has(EP_xIsSelect) || !e.right().has(EP_xIsSelect))
        && wc.op == TK_AND
    {
        let (mut kl, mut kr) = (0, 0);
        for i in 0..n_left as usize {
            let l = sqlite3_expr_for_vector_field(p, e.left(), i, n_left, &mut kl);
            let r = sqlite3_expr_for_vector_field(p, e.right(), i, n_left, &mut kr);
            let mut ne = Expr::pexpr(e.op, Some(l), Some(r));
            transfer_join_markings(&mut ne, &e);
            let i_new = where_clause_insert(wc, cx.n_uid, ne, TERM_DYNAMIC | TERM_SLICE);
            expr_analyze(p, cx, wc, i_new)?;
        }
        let t = &mut wc.a[idx_term];
        t.wt_flags |= TERM_CODED | TERM_VIRTUAL;
        t.e_operator = WO_ROWVAL;
    } else if e.op == TK_IN
        && wc.a[idx_term].i_field == 0
        && e.left().op == TK_VECTOR
        && e.x_select.as_ref().is_some_and(|s| {
            (s.p_prior.is_none() || s.sel_flags & SF_Values != 0)
                && s.p_win.is_empty()
                // A min()/max() query's bare columns belong to its row
                // (bug 2026-11-04T00:59:22Z), as do a LIMIT's.
                && s.sel_flags & crate::vm::codegen::tree::SF_MinMaxAgg == 0
                && s.p_limit.is_none()
                && s.p_e_list.a.len() <= usize::from(u8::MAX)
        })
        && wc.op == TK_AND
    {
        // One virtual term per field of the vector IN, each sharing the
        // term's expression (the parent stands in for C's `pExpr` pointer).
        for i in 0..sqlite3_expr_vector_size(e.left()) {
            let i_new = where_clause_insert(wc, cx.n_uid, e.clone(), TERM_VIRTUAL | TERM_SLICE);
            wc.a[i_new].i_field = i + 1;
            expr_analyze(p, cx, wc, i_new)?;
            mark_term_as_child(wc, i_new, idx_term);
        }
    } else if wc.op == TK_AND {
        // Virtual-table area: WO_AUX terms for xBestIndex.
        super::wherevtab::expr_analyze_aux(cx, wc, idx_term, &e, extra_right);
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

/// `sqlite3WhereExprAnalyze` on an arbitrary clause (the OR / AND
/// sub-clauses of `exprAnalyzeOrTerm`).
fn where_clause_analyze(
    p: &mut Parse,
    cx: &mut AnalyzeCtx<'_>,
    wc: &mut WhereClause,
) -> Result<()> {
    for i in (0..wc.a.len()).rev() {
        expr_analyze(p, cx, wc, i)?;
    }
    Ok(())
}

/// `isNumericPrefix`: whether `z` (a LIKE prefix) could be the prefix of
/// the text rendering of a number.
fn is_numeric_prefix(z: &[u8], b_has_space: bool) -> bool {
    use crate::util::fpdecode::atof;
    let pos = |z: &[u8]| (atof(z).1 as i32) > 0;
    if pos(z) {
        return true;
    }
    if b_has_space {
        let mut t = z.to_vec();
        t.push(b'0');
        if pos(&t) {
            return true;
        }
    }
    let z = if z.first() == Some(&b'-') { &z[1..] } else { z };
    let n = z.len();
    n > 0 && n <= 3 && z.eq_ignore_ascii_case(&b"inf"[..n])
}

/// `sqlite3IsLikeFunction`: the wildcards (`matchAll`, `matchOne`,
/// `matchSet`, escape) and the no-case flag of a LIKE-type call.
fn sqlite3_is_like_function(p: &Parse, e: &Expr) -> Option<([u8; 4], bool)> {
    use crate::vm::codegen::func::{SQLITE_FUNC_CASE, SQLITE_FUNC_LIKE, sqlite3_find_function_db};
    let list = e.x_list.as_ref()?;
    let n_expr = list.a.len();
    let def = sqlite3_find_function_db(p, e.u_token.as_deref()?, n_expr as i32)?;
    if def.func_flags & SQLITE_FUNC_LIKE == 0 {
        return None;
    }
    // The wildcards of the compareInfo in pUserData: globInfo for GLOB,
    // likeInfoNorm / likeInfoAlt (PRAGMA case_sensitive_like) for LIKE.
    let no_case = def.func_flags & SQLITE_FUNC_CASE == 0;
    let mut wc: [u8; 4] = if def.name.eq_ignore_ascii_case("glob") {
        [b'*', b'?', b'[', 0]
    } else {
        [b'%', b'_', 0, 0]
    };
    if n_expr >= 3 {
        let esc = &list.a[2].p_expr;
        if esc.op != TK_STRING {
            return None;
        }
        let z = esc.u_token.as_deref().unwrap_or("").as_bytes();
        if z.len() != 1 || z[0] == wc[0] || z[0] == wc[1] {
            return None;
        }
        wc[3] = z[0];
    }
    Some((wc, no_case))
}

/// `sqlite3Utf8Read` of the character starting at `z[0]`: the code point and
/// its length in bytes.
fn utf8_read(z: &[u8]) -> (u32, usize) {
    let c = z[0] as u32;
    if c < 0xc0 {
        return (c, 1);
    }
    // sqlite3Utf8Trans1
    let mut c = match c - 0xc0 {
        x if x < 0x20 => x,
        x if x < 0x30 => x - 0x20,
        x if x < 0x38 => x - 0x30,
        x => x - 0x38,
    };
    let mut i = 1;
    while i < z.len() && z[i] & 0xc0 == 0x80 {
        c = (c << 6) + (z[i] & 0x3f) as u32;
        i += 1;
    }
    if c < 0x80 || c & 0xFFFF_F800 == 0xD800 || c & 0xFFFF_FFFE == 0xFFFE {
        c = 0xFFFD;
    }
    (c, i)
}

/// `isLikeOrGlob`: for a LIKE/GLOB that can be optimized with inequality
/// constraints, the pattern prefix (a `TK_STRING`), `isComplete` and
/// `noCase`.
fn is_like_or_glob(p: &Parse, e: &Expr) -> Result<Option<(Expr, bool, bool)>> {
    // `ENC(db)`: SQLITE_UTF16LE / SQLITE_UTF16BE.
    let enc = p.enc();
    let (utf16le, utf16be) = (enc == 2, enc == 3);
    let Some((wc, no_case)) = sqlite3_is_like_function(p, e) else {
        return Ok(None);
    };
    let list = e.x_list.as_ref().expect("LIKE arguments");
    let left = &list.a[1].p_expr;
    let right = sqlite3_expr_skip_collate(&list.a[0].p_expr);
    // A bound parameter's value is not known when the statement is prepared
    // (no pReprepare), so only a string literal qualifies.
    if right.op != TK_STRING {
        return Ok(None);
    }
    let z = right.u_token.as_deref().unwrap_or("").as_bytes();
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    let mut cnt = 0usize;
    let mut i_last = 0usize;
    let mut c;
    loop {
        c = at(cnt);
        if c == 0 || c == wc[0] || c == wc[1] || c == wc[2] {
            break;
        }
        let i_this = cnt;
        cnt += 1;
        if c == wc[3] && at(cnt) > 0 && at(cnt) < 0x80 {
            cnt += 1;
        } else if c >= 0x80 {
            let (u, len) = utf8_read(&z[cnt - 1..]);
            // (5): UTF16LE does not compare in sorted order.
            if c == 0xff || u >= 0xfffd || u == 0x7ff || u == 0xd7ff || utf16le {
                cnt -= 1;
                break;
            }
            cnt = cnt - 1 + len;
        }
        i_last = i_this;
    }
    // In UTF16BE, the prefix may not end with U+007F.
    if cnt > 0 && z[cnt - 1] == 0x7f && utf16be {
        cnt = i_last;
        c = at(cnt);
    }
    if !((cnt > 1 || (cnt > 0 && z[0] != wc[3])) && z[cnt - 1] != 255) {
        return Ok(None);
    }
    // A "complete" match if the pattern ends with "*" or "%".
    let is_complete = c == wc[0] && at(cnt + 1) == 0 && !utf16le;
    // The pattern prefix, escapes removed.
    let mut prefix: Vec<u8> = Vec::with_capacity(cnt);
    let mut i = 0;
    while i < cnt {
        if z[i] == wc[3] {
            i += 1;
        }
        prefix.push(at(i));
        i += 1;
    }
    if left.op != TK_COLUMN
        || sqlite3_expr_affinity(left) != SQLITE_AFF_TEXT
        // A virtual-table column might be numeric.
        || left.y_tab.as_ref().is_some_and(|t| t.is_virtual())
    {
        let b_has_space = prefix.len() < z.len();
        let mut x = is_numeric_prefix(&prefix, b_has_space);
        if !x {
            let n = prefix.len();
            prefix[n - 1] = prefix[n - 1].wrapping_add(1);
            x = is_numeric_prefix(&prefix, b_has_space);
            prefix[n - 1] = prefix[n - 1].wrapping_sub(1);
        }
        if x {
            return Ok(None);
        }
    }
    // The prefix stops before any byte >= 0x80 and before an invalid
    // character, so it is ASCII; were it not, skip the optimization (the
    // LIKE itself still filters).
    let Ok(token) = String::from_utf8(prefix) else {
        return Ok(None);
    };
    let mut s = Expr::leaf(TK_STRING);
    s.u_token = Some(token);
    Ok(Some((s, is_complete, no_case)))
}

/// `sqlite3ExprAddCollateString`.
pub fn expr_add_collate_string(e: Expr, z_coll: &str) -> Expr {
    Expr::add_collate(e, z_coll)
}

/// The LIKE-optimization part of `exprAnalyze`: `x LIKE 'aBc%'` gets the
/// virtual terms `x>='ABC' AND x<'abd'`.
#[allow(clippy::too_many_arguments)]
fn expr_analyze_like(
    p: &mut Parse,
    cx: &mut AnalyzeCtx<'_>,
    wc: &mut WhereClause,
    idx_term: usize,
    e: &Expr,
    str1: Expr,
    mut is_complete: bool,
    no_case: bool,
) -> Result<()> {
    let wt_flags = TERM_LIKEOPT | TERM_VIRTUAL | TERM_DYNAMIC;
    let left = e.x_list.as_ref().expect("LIKE arguments").a[1]
        .p_expr
        .clone();
    let mut s1 = str1.u_token.clone().unwrap_or_default().into_bytes();
    let mut s2 = s1.clone();
    if no_case {
        wc.a[idx_term].wt_flags |= TERM_LIKE;
        for i in 0..s1.len() {
            let c = s1[i];
            s1[i] = c.to_ascii_uppercase();
            s2[i] = c.to_ascii_lowercase();
        }
    }
    let mut pc = s2.len() - 1;
    if no_case {
        if s2[pc] == b'A' - 1 {
            is_complete = false;
        }
        s2[pc] = s2[pc].to_ascii_lowercase();
    }
    // Increment the value of the last utf8 character in the prefix.
    while s2[pc] == 0xBF && pc > 0 {
        s2[pc] = 0x80;
        pc -= 1;
    }
    s2[pc] = s2[pc].wrapping_add(1);
    // A prefix ending in U+007F makes the upper bound the lone byte 0x80,
    // which SQLite codes as such; a string constant here is UTF-8 text, so
    // the bounds are left out (the LIKE itself still filters, the plan is a
    // scan instead of a range).
    let (Ok(z1), Ok(z2)) = (String::from_utf8(s1), String::from_utf8(s2)) else {
        wc.a[idx_term].wt_flags &= !TERM_LIKE;
        return Ok(());
    };
    let mut str1 = str1;
    str1.u_token = Some(z1);
    let mut str2 = Expr::leaf(TK_STRING);
    str2.u_token = Some(z2);
    let z_coll = if no_case { "NOCASE" } else { "BINARY" };
    let mut e1 = Expr::pexpr(
        TK_GE,
        Some(expr_add_collate_string(left.clone(), z_coll)),
        Some(str1),
    );
    transfer_join_markings(&mut e1, e);
    let idx_new1 = where_clause_insert(wc, cx.n_uid, e1, wt_flags);
    let mut e2 = Expr::pexpr(
        TK_LT,
        Some(expr_add_collate_string(left, z_coll)),
        Some(str2),
    );
    transfer_join_markings(&mut e2, e);
    let idx_new2 = where_clause_insert(wc, cx.n_uid, e2, wt_flags);
    expr_analyze(p, cx, wc, idx_new1)?;
    expr_analyze(p, cx, wc, idx_new2)?;
    if is_complete {
        mark_term_as_child(wc, idx_new1, idx_term);
        mark_term_as_child(wc, idx_new2, idx_term);
    }
    Ok(())
}

/// `whereNthSubterm`.
fn where_nth_subterm(t: &WhereTerm, n: usize) -> Option<&WhereTerm> {
    if t.e_operator != WO_AND {
        return if n == 0 { Some(t) } else { None };
    }
    t.and_info.as_ref().and_then(|w| w.a.get(n))
}

/// `whereCombineDisjuncts`.
fn where_combine_disjuncts(
    p: &mut Parse,
    cx: &mut AnalyzeCtx<'_>,
    wc: &mut WhereClause,
    one: &WhereTerm,
    two: &WhereTerm,
) -> Result<()> {
    let mut e_op = one.e_operator | two.e_operator;
    if (one.wt_flags | two.wt_flags) & (TERM_VNULL | TERM_LIKEOPT) != 0 {
        return Ok(());
    }
    let m = WO_EQ | WO_LT | WO_LE | WO_GT | WO_GE;
    if one.e_operator & m == 0 || two.e_operator & m == 0 {
        return Ok(());
    }
    if e_op & (WO_EQ | WO_LT | WO_LE) != e_op && e_op & (WO_EQ | WO_GT | WO_GE) != e_op {
        return Ok(());
    }
    let (a, b) = (&one.p_expr, &two.p_expr);
    if sqlite3_expr_compare(a.p_left.as_deref(), b.p_left.as_deref(), -1) != 0 {
        return Ok(());
    }
    if sqlite3_expr_compare(a.p_right.as_deref(), b.p_right.as_deref(), -1) != 0 {
        return Ok(());
    }
    if a.has(EP_Commuted) != b.has(EP_Commuted) {
        return Ok(());
    }
    if e_op & e_op.wrapping_sub(1) != 0 {
        e_op = if e_op & (WO_LT | WO_LE) != 0 {
            WO_LE
        } else {
            WO_GE
        };
    }
    let mut ne = a.clone();
    let mut op = TK_EQ;
    while e_op != WO_EQ << (op - TK_EQ) {
        op += 1;
    }
    ne.op = op;
    let i_new = where_clause_insert(wc, cx.n_uid, ne, TERM_VIRTUAL | TERM_DYNAMIC);
    expr_analyze(p, cx, wc, i_new)
}

/// Whether two optional collating-sequence names are the same `CollSeq`.
fn same_coll(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        _ => false,
    }
}

/// `exprAnalyzeOrTerm`: analyze an OR term for the OR-to-IN conversion
/// (case 1), the two-way disjunct combination (case 2) and the multi-index
/// OR optimization (case 3).
fn expr_analyze_or_term(
    p: &mut Parse,
    cx: &mut AnalyzeCtx<'_>,
    wc: &mut WhereClause,
    idx_term: usize,
) -> Result<()> {
    let e = wc.a[idx_term].p_expr.clone();
    wc.a[idx_term].wt_flags |= TERM_ORINFO;
    let mut or_wc = WhereClause::default();
    sqlite3_where_split(&mut or_wc, cx.n_uid, Some(&e), TK_OR);
    where_clause_analyze(p, cx, &mut or_wc)?;

    // The set of tables that might satisfy cases 1 or 3.
    let mut indexable: Bitmask = !0;
    let mut chng_to_in: Bitmask = !0;
    let n = or_wc.a.len();
    let mut k = 0;
    while k < n && indexable != 0 {
        let t = &or_wc.a[k];
        if t.e_operator & WO_SINGLE == 0 {
            chng_to_in = 0;
            let mut and_wc = WhereClause::default();
            let te = t.p_expr.clone();
            sqlite3_where_split(&mut and_wc, cx.n_uid, Some(&te), TK_AND);
            where_clause_analyze(p, cx, &mut and_wc)?;
            let mut b: Bitmask = 0;
            for at in &and_wc.a {
                if allowed_op(at.p_expr.op) || at.e_operator == WO_AUX {
                    b |= cx.ms.get_mask(at.left_cursor);
                }
            }
            indexable &= b;
            let t = &mut or_wc.a[k];
            t.and_info = Some(Box::new(and_wc));
            t.wt_flags |= TERM_ANDINFO;
            t.e_operator = WO_AND;
            t.left_cursor = -1;
        } else if t.wt_flags & TERM_COPIED != 0 {
            // Revisited with the corresponding TERM_VIRTUAL term.
        } else {
            let mut b = cx.ms.get_mask(t.left_cursor);
            if t.wt_flags & TERM_VIRTUAL != 0 {
                let other = &or_wc.a[t.i_parent as usize];
                b |= cx.ms.get_mask(other.left_cursor);
            }
            indexable &= b;
            if t.e_operator & WO_EQ == 0 {
                chng_to_in = 0;
            } else {
                chng_to_in &= b;
            }
        }
        k += 1;
    }

    // Record the set of tables that satisfy case 3.
    {
        let t = &mut wc.a[idx_term];
        t.e_operator = WO_OR;
        t.left_cursor = -1;
    }
    if indexable != 0 {
        wc.has_or = true;
    }

    // Case 2: a two-way OR.
    if indexable != 0 && or_wc.a.len() == 2 {
        let mut i_one = 0;
        while let Some(one) = where_nth_subterm(&or_wc.a[0], i_one) {
            i_one += 1;
            let one = one.clone();
            let mut i_two = 0;
            while let Some(two) = where_nth_subterm(&or_wc.a[1], i_two) {
                i_two += 1;
                let two = two.clone();
                where_combine_disjuncts(p, cx, wc, &one, &two)?;
            }
        }
    }

    // Case 1: the OR-to-IN conversion.
    let mut new_in: Option<Expr> = None;
    if chng_to_in != 0 {
        let mut ok_to_chng_to_in = false;
        let mut i_column = -1;
        let mut i_cursor = -1;
        let mut p_left: Option<Expr> = None;
        let n = or_wc.a.len();
        let mut j = 0;
        while j < 2 && !ok_to_chng_to_in {
            let mut i = 0;
            let mut found = false;
            while i < n {
                let t = &mut or_wc.a[i];
                t.wt_flags &= !TERM_OK;
                if t.left_cursor == i_cursor {
                    i += 1;
                    continue;
                }
                if chng_to_in & cx.ms.get_mask(t.left_cursor) == 0 {
                    i += 1;
                    continue;
                }
                i_column = t.left_column;
                i_cursor = t.left_cursor;
                p_left = t.p_expr.p_left.as_deref().cloned();
                found = true;
                break;
            }
            if !found {
                break;
            }
            ok_to_chng_to_in = true;
            while i < n && ok_to_chng_to_in {
                let t = &mut or_wc.a[i];
                if t.left_cursor != i_cursor {
                    t.wt_flags &= !TERM_OK;
                } else if t.left_column != i_column
                    || (i_column == XN_EXPR as i32
                        && sqlite3_expr_compare(t.p_expr.p_left.as_deref(), p_left.as_ref(), -1)
                            != 0)
                {
                    ok_to_chng_to_in = false;
                } else {
                    let aff_right = sqlite3_expr_affinity(t.p_expr.right());
                    let aff_left = sqlite3_expr_affinity(t.p_expr.left());
                    if aff_right != 0 && aff_right != aff_left {
                        ok_to_chng_to_in = false;
                    } else {
                        t.wt_flags |= TERM_OK;
                    }
                }
                i += 1;
            }
            j += 1;
        }
        if ok_to_chng_to_in {
            let mut list = ExprList::default();
            let mut left: Option<Expr> = None;
            let mut coll: Option<String> = None;
            let mut mismatch = false;
            for t in &or_wc.a {
                if t.wt_flags & TERM_OK == 0 {
                    continue;
                }
                list.append(t.p_expr.right().clone());
                let c = sqlite3_expr_compare_coll_seq(p, &t.p_expr)?.map(|c| c.name);
                if left.is_none() {
                    left = Some(t.p_expr.left().clone());
                    coll = c;
                } else if !same_coll(&coll, &c) {
                    mismatch = true;
                    break;
                }
            }
            if !mismatch && let Some(l) = left {
                let l_coll = sqlite3_expr_coll_seq(p, &l)?.map(|c| c.name);
                let mut dup = l;
                if let Some(cn) = &coll
                    && !same_coll(&l_coll, &coll)
                {
                    dup = expr_add_collate_string(dup, cn);
                }
                let mut ne = Expr::pexpr(TK_IN, Some(dup), None);
                ne.x_list = Some(list);
                ne.set_height_and_flags();
                new_in = Some(ne);
            }
        }
    }
    wc.a[idx_term].or_info = Some(Box::new(WhereOrInfo {
        wc: or_wc,
        indexable,
    }));
    if let Some(mut ne) = new_in {
        transfer_join_markings(&mut ne, &e);
        let i_new = where_clause_insert(wc, cx.n_uid, ne, TERM_VIRTUAL | TERM_DYNAMIC);
        expr_analyze(p, cx, wc, i_new)?;
        mark_term_as_child(wc, i_new, idx_term);
    }
    Ok(())
}
