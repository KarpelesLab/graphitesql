//! The virtual-table parts of where.c / whereexpr.c: `allocateIndexInfo`,
//! `whereLoopAddVirtualOne`, `whereLoopAddVirtual`, the `WO_AUX` terms of
//! `exprAnalyze` (`isAuxiliaryVtabOperator`) and `sqlite3LogEstFromDouble`.

use super::where_::Builder;
use super::whereexpr::{
    AnalyzeCtx, mark_term_as_child, sqlite3_where_expr_usage, where_clause_insert,
};
use super::*;
use crate::vm::codegen::vtab::*;
use alloc::format;
use alloc::vec;

/// `sqlite3LogEstFromDouble`.
pub fn sqlite3_log_est_from_double(x: f64) -> LogEst {
    if x <= 1.0 {
        return 0;
    }
    if x <= 2000000000.0 {
        return sqlite3_log_est(x as u64);
    }
    let a = x.to_bits();
    let e = ((a >> 52) as i64 - 1022) as LogEst;
    e * 10
}

/// `ExprIsVtab`: a column of a virtual table.
fn expr_is_vtab(e: &Expr) -> bool {
    e.op == TK_COLUMN && e.y_tab.as_ref().is_some_and(|t| t.is_virtual())
}

/// `sqlite3ExprIsLikeOperator`.
fn expr_is_like_operator(e: &Expr) -> u8 {
    let z = e.u_token.as_deref().unwrap_or("");
    [
        ("match", SQLITE_INDEX_CONSTRAINT_MATCH),
        ("glob", SQLITE_INDEX_CONSTRAINT_GLOB),
        ("like", SQLITE_INDEX_CONSTRAINT_LIKE),
        ("regexp", SQLITE_INDEX_CONSTRAINT_REGEXP),
    ]
    .into_iter()
    .find(|(n, _)| z.eq_ignore_ascii_case(n))
    .map_or(0, |(_, op)| op)
}

/// `isAuxiliaryVtabOperator`: `(count, eOp2, left, right)`.
fn is_auxiliary_vtab_operator(e: &Expr) -> (i32, u8, Option<Expr>, Option<Expr>) {
    if e.op == TK_FUNCTION {
        let Some(l) = &e.x_list else {
            return (0, 0, None, None);
        };
        if l.a.len() != 2 {
            return (0, 0, None, None);
        }
        // Built-in operators MATCH, GLOB, LIKE and REGEXP attach to a
        // virtual table on their second argument (the left-hand operand of
        // the infix form): `vtab_column MATCH expression`.
        let col = &l.a[1].p_expr;
        if expr_is_vtab(col) {
            let i = expr_is_like_operator(e);
            if i != 0 {
                return (1, i, Some(col.clone()), Some(l.a[0].p_expr.clone()));
            }
        }
        // The first argument of an overloaded function for which
        // xFindFunction returns at least SQLITE_INDEX_CONSTRAINT_FUNCTION:
        // `OVERLOADED(vtab_column, expression)`. xFindFunction sees the
        // name as written (any case).
        let col = &l.a[0].p_expr;
        if expr_is_vtab(col)
            && let Some(vt) = col.y_tab.as_ref().and_then(|t| t.vtab.as_ref())
            && let Some(f) = vt
                .module
                .find_function(2, e.u_token.as_deref().unwrap_or(""))
            && f.rc >= i32::from(SQLITE_INDEX_CONSTRAINT_FUNCTION)
        {
            return (
                1,
                f.rc as u8,
                Some(col.clone()),
                Some(l.a[1].p_expr.clone()),
            );
        }
        return (0, 0, None, None);
    }
    if e.op >= TK_EQ {
        return (0, 0, None, None);
    }
    if e.op == TK_NE || e.op == TK_ISNOT || e.op == TK_NOTNULL {
        let mut res = 0;
        let mut left = e.p_left.as_deref().cloned();
        let mut right = e.p_right.as_deref().cloned();
        if left.as_ref().is_some_and(expr_is_vtab) {
            res += 1;
        }
        if right.as_ref().is_some_and(expr_is_vtab) {
            res += 1;
            core::mem::swap(&mut left, &mut right);
        }
        let op2 = match e.op {
            TK_NE => SQLITE_INDEX_CONSTRAINT_NE,
            TK_ISNOT => SQLITE_INDEX_CONSTRAINT_ISNOT,
            _ => SQLITE_INDEX_CONSTRAINT_ISNOTNULL,
        };
        return (res, op2, left, right);
    }
    (0, 0, None, None)
}

/// The `WO_AUX` tail of `exprAnalyze`: `column OP expr` terms that only a
/// virtual table's `xBestIndex` can use (MATCH, LIKE, GLOB, REGEXP, !=,
/// IS NOT, NOT NULL).
pub(super) fn expr_analyze_aux(
    cx: &mut AnalyzeCtx<'_>,
    wc: &mut WhereClause,
    idx_term: usize,
    e: &Expr,
    extra_right: Bitmask,
) {
    let (mut res, e_op2, mut left, mut right) = is_auxiliary_vtab_operator(e);
    while res > 0 {
        res -= 1;
        let prereq_expr = sqlite3_where_expr_usage(cx.ms, right.as_ref());
        let prereq_column = sqlite3_where_expr_usage(cx.ms, left.as_ref());
        if prereq_expr & prereq_column == 0 {
            let l = left.as_ref().expect("vtab column");
            let mut new = Expr::pexpr(TK_MATCH, None, right.clone());
            if e.has(EP_OuterON) {
                new.flags |= EP_OuterON;
                new.w_i_join = e.w_i_join;
            }
            let i_new = where_clause_insert(wc, cx.n_uid, new, TERM_VIRTUAL | TERM_DYNAMIC);
            let n = &mut wc.a[i_new];
            n.prereq_right = prereq_expr | extra_right;
            n.left_cursor = l.i_table;
            n.left_column = l.i_column as i32;
            n.e_operator = WO_AUX;
            n.e_match_op = e_op2;
            mark_term_as_child(wc, i_new, idx_term);
            wc.a[idx_term].wt_flags |= TERM_COPIED;
            wc.a[i_new].prereq_all = wc.a[idx_term].prereq_all;
        }
        core::mem::swap(&mut left, &mut right);
    }
}

/// `isLimitTerm`.
fn is_limit_term(t: &WhereTerm) -> bool {
    t.e_operator == WO_AUX
        && (SQLITE_INDEX_CONSTRAINT_LIMIT..=SQLITE_INDEX_CONSTRAINT_OFFSET).contains(&t.e_match_op)
}

/// `allConstraintsUsed`.
fn all_constraints_used(u: &[IndexConstraintUsage], n_cons: usize) -> bool {
    u[..n_cons].iter().all(|x| x.argv_index > 0)
}

/// `SMASKBIT32`.
fn smaskbit32(n: usize) -> u32 {
    if n <= 31 { 1u32 << n } else { 0 }
}

/// `constraintCompatibleWithOuterJoin`.
fn constraint_compatible_with_outer_join(t: &WhereTerm, item: &SrcItem) -> bool {
    let e = &t.p_expr;
    if !e.has(EP_OuterON | EP_InnerON) || e.w_i_join != item.i_cursor {
        return false;
    }
    !(item.jointype & (JT_LEFT | JT_RIGHT) != 0 && e.has(EP_InnerON))
}

/// `allocateIndexInfo`: the constraints and ORDER BY of `src` that are
/// passed to `xBestIndex`. `terms` is the clause chain flattened
/// (`termFromWhereClause` numbering). Returns the index info and
/// `mNoOmit`.
fn allocate_index_info(
    w: &WhereInfo,
    terms: &[&WhereTerm],
    m_unusable: Bitmask,
    src: &SrcItem,
) -> (IndexInfo, u16) {
    let tab = src.p_tab.as_ref().expect("table");
    let mut info = IndexInfo {
        col_used: src.col_used,
        ..IndexInfo::default()
    };
    let mut m_no_omit = 0u16;
    for (i, t) in terms.iter().enumerate() {
        if t.left_cursor != src.i_cursor {
            continue;
        }
        if t.prereq_right & m_unusable != 0 {
            continue;
        }
        if t.e_operator & !WO_EQUIV == 0 {
            continue;
        }
        if t.wt_flags & TERM_VNULL != 0 {
            continue;
        }
        if src.jointype & (JT_LEFT | JT_LTORJ | JT_RIGHT) != 0
            && !constraint_compatible_with_outer_join(t, src)
        {
            continue;
        }
        let j = info.a_constraint.len();
        let mut op = t.e_operator & WO_ALL;
        if op == WO_IN {
            if t.wt_flags & TERM_SLICE == 0 {
                info.m_in |= smaskbit32(j);
            }
            op = WO_EQ;
        }
        let c_op = if op == WO_AUX {
            t.e_match_op
        } else if op & (WO_ISNULL | WO_IS) != 0 {
            if op == WO_ISNULL {
                SQLITE_INDEX_CONSTRAINT_ISNULL
            } else {
                SQLITE_INDEX_CONSTRAINT_IS
            }
        } else {
            // The WO_ and SQLITE_INDEX_CONSTRAINT_ codes are identical.
            let mut c = op as u8;
            if op & (WO_LT | WO_LE | WO_GT | WO_GE) != 0
                && t.p_expr
                    .p_right
                    .as_deref()
                    .is_some_and(sqlite3_expr_is_vector)
            {
                if j < 16 {
                    m_no_omit |= 1 << j;
                }
                if op == WO_LT {
                    c = WO_LE as u8;
                }
                if op == WO_GT {
                    c = WO_GE as u8;
                }
            }
            c
        };
        info.a_constraint.push(IndexConstraint {
            i_column: t.left_column,
            op: c_op,
            usable: false,
            i_term_offset: i as i32,
        });
    }

    // The ORDER BY, if it is made only of columns of this table.
    if let Some(ob) = &w.p_order_by {
        let n = ob.a.len();
        let mut cols: Vec<IndexOrderBy> = Vec::new();
        let mut i = 0;
        while i < n {
            let it = &ob.a[i];
            let e = &it.p_expr;
            if sqlite3_expr_is_constant(e) {
                i += 1;
                continue;
            }
            if it.sort_flags & KEYINFO_ORDER_BIGNULL != 0 {
                break;
            }
            let desc = it.sort_flags & KEYINFO_ORDER_DESC != 0;
            if e.op == TK_COLUMN && e.i_table == src.i_cursor {
                cols.push(IndexOrderBy {
                    i_column: e.i_column as i32,
                    desc,
                });
                i += 1;
                continue;
            }
            if e.op == TK_COLLATE
                && let Some(e2) = e.p_left.as_deref()
                && e2.op == TK_COLUMN
                && e2.i_table == src.i_cursor
            {
                let ic = e2.i_column as i32;
                let ok = ic < 0 || {
                    let z_coll = tab.a_col[ic as usize].z_coll.as_deref().unwrap_or("BINARY");
                    e.u_token
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case(z_coll))
                };
                if ok {
                    cols.push(IndexOrderBy { i_column: ic, desc });
                    i += 1;
                    continue;
                }
            }
            break;
        }
        if i == n {
            let b_sort_by_group = i32::from(w.wctrl_flags & WHERE_SORTBYGROUP != 0);
            info.a_order_by = cols;
            if w.wctrl_flags & WHERE_DISTINCTBY != 0 {
                info.e_distinct = 2 + b_sort_by_group;
            } else if w.wctrl_flags & WHERE_GROUPBY != 0 {
                info.e_distinct = 1 - b_sort_by_group;
            } else if w.wctrl_flags & WHERE_WANT_DISTINCT != 0 {
                info.e_distinct = 3;
            }
        }
    }
    (info, m_no_omit)
}

/// `"%s.xBestIndex malfunction"`.
fn malfunction(tab: &Table) -> Error {
    Error::Error(format!("{}.xBestIndex malfunction", tab.name))
}

impl Builder<'_> {
    /// `whereLoopAddVirtualOne`.
    #[allow(clippy::too_many_arguments)]
    fn add_virtual_one(
        &mut self,
        terms: &[&WhereTerm],
        n_new: &mut WhereLoop,
        m_prereq: Bitmask,
        m_usable: Bitmask,
        m_exclude: u16,
        info: &mut IndexInfo,
        m_no_omit: u16,
        b_in: &mut bool,
        retry_limit: Option<&mut bool>,
    ) -> Result<()> {
        let w = self.w;
        let src = &w.p_tab_list.a[n_new.i_tab as usize];
        let tab = src.p_tab.clone().expect("table");
        let vt = tab.vtab.clone().expect("virtual table");
        let n_constraint = info.a_constraint.len();
        *b_in = false;
        n_new.prereq = m_prereq;
        for c in &mut info.a_constraint {
            let t = terms[c.i_term_offset as usize];
            c.usable = t.prereq_right & m_usable == t.prereq_right
                && t.e_operator & m_exclude == 0
                && (retry_limit.is_some() || !is_limit_term(t));
        }
        info.a_constraint_usage = vec![IndexConstraintUsage::default(); n_constraint];
        info.idx_str = None;
        info.idx_num = 0;
        info.order_by_consumed = false;
        info.estimated_cost = SQLITE_BIG_DBL / 2.0;
        info.estimated_rows = 25;
        info.idx_flags = 0;
        info.m_handle_in = 0;
        // vtabBestIndex.
        if !vt.module.best_index(info)? {
            // SQLITE_CONSTRAINT: this combination of parameters is unusable.
            return Ok(());
        }
        let mut a_l: Vec<Option<TermRef>> = vec![None; n_constraint];
        let mut mx_term: i32 = -1;
        n_new.u_vtab = WhereVtab::default();
        for i in 0..n_constraint {
            let i_term = info.a_constraint_usage[i].argv_index - 1;
            if i_term < 0 {
                continue;
            }
            let c = info.a_constraint[i];
            let j = c.i_term_offset;
            if i_term as usize >= n_constraint
                || j < 0
                || j as usize >= terms.len()
                || a_l[i_term as usize].is_some()
                || !c.usable
            {
                return Err(malfunction(&tab));
            }
            let t = terms[j as usize];
            n_new.prereq |= t.prereq_right;
            a_l[i_term as usize] = Some(t.uid);
            mx_term = mx_term.max(i_term);
            if info.a_constraint_usage[i].omit {
                if i < 16 && i_term < 16 && (1u16 << i) & m_no_omit == 0 {
                    n_new.u_vtab.omit_mask |= 1 << i_term;
                }
                if t.e_match_op == SQLITE_INDEX_CONSTRAINT_OFFSET {
                    n_new.u_vtab.b_omit_offset = true;
                }
            }
            if i_term < 32 && smaskbit32(i) & info.m_handle_in != 0 {
                n_new.u_vtab.m_handle_in |= 1u32 << i_term;
            } else if t.e_operator & WO_IN != 0 {
                // A virtual table constrained by IN may not consume the
                // ORDER BY.
                info.order_by_consumed = false;
                info.idx_flags &= !SQLITE_INDEX_SCAN_UNIQUE;
                *b_in = true;
            }
            if is_limit_term(t) && (*b_in || !all_constraints_used(&info.a_constraint_usage, i)) {
                // Retry with LIMIT and OFFSET disabled.
                if let Some(r) = retry_limit {
                    *r = true;
                }
                return Ok(());
            }
        }
        let mut lterms = Vec::with_capacity((mx_term + 1) as usize);
        for x in a_l.iter().take((mx_term + 1) as usize) {
            match x {
                Some(u) => lterms.push(*u),
                // The non-zero argvIndex values must be contiguous.
                None => return Err(malfunction(&tab)),
            }
        }
        n_new.a_l_term = lterms;
        n_new.u_vtab.idx_num = info.idx_num;
        n_new.u_vtab.idx_str = info.idx_str.take();
        n_new.u_vtab.is_ordered = if info.order_by_consumed {
            info.a_order_by.len() as i8
        } else {
            0
        };
        n_new.u_vtab.b_idx_num_hex = info.idx_flags & SQLITE_INDEX_SCAN_HEX != 0;
        n_new.r_setup = 0;
        n_new.r_run = sqlite3_log_est_from_double(info.estimated_cost);
        n_new.n_out = sqlite3_log_est(info.estimated_rows.max(0) as u64);
        if info.idx_flags & SQLITE_INDEX_SCAN_UNIQUE != 0 {
            n_new.ws_flags |= WHERE_ONEROW;
        } else {
            n_new.ws_flags &= !WHERE_ONEROW;
        }
        let tmpl = n_new.clone();
        self.insert_loop(&tmpl);
        Ok(())
    }

    /// `whereLoopAddVirtual`: the loops of the virtual table
    /// `n_new.i_tab`. `chain` is the clause chain (`pWC` and its
    /// `pOuter`s).
    pub(super) fn add_virtual(
        &mut self,
        chain: &[&WhereClause],
        n_new: &mut WhereLoop,
        m_prereq: Bitmask,
        m_unusable: Bitmask,
    ) -> Result<()> {
        let w = self.w;
        let src = &w.p_tab_list.a[n_new.i_tab as usize];
        let terms: Vec<&WhereTerm> = chain.iter().flat_map(|c| c.a.iter()).collect();
        let (mut info, m_no_omit) = allocate_index_info(w, &terms, m_unusable, src);
        // sqlite3_vtab_collation, for each constraint.
        info.a_coll = info
            .a_constraint
            .iter()
            .map(|c| {
                let x = &terms[c.i_term_offset as usize].p_expr;
                let coll = if x.p_left.is_some() {
                    crate::vm::codegen::expr::sqlite3_expr_compare_coll_seq(self.p, x)
                        .ok()
                        .flatten()
                } else {
                    None
                };
                coll.map_or_else(|| String::from("BINARY"), |c| c.name)
            })
            .collect();
        n_new.r_setup = 0;
        n_new.ws_flags = WHERE_VIRTUALTABLE;
        n_new.a_l_term.clear();
        // u.vtab overlays u.btree.
        n_new.n_eq = 0;
        n_new.n_btm = 0;
        n_new.n_top = 0;
        n_new.n_distinct_col = 0;
        n_new.p_index = None;
        n_new.n_skip = 0;
        n_new.sub_order_by = None;
        let mut b_in = false;
        let mut b_retry = false;
        // First call xBestIndex() with all constraints usable.
        self.add_virtual_one(
            &terms,
            n_new,
            m_prereq,
            ALLBITS,
            0,
            &mut info,
            m_no_omit,
            &mut b_in,
            Some(&mut b_retry),
        )?;
        if b_retry {
            self.add_virtual_one(
                &terms, n_new, m_prereq, ALLBITS, 0, &mut info, m_no_omit, &mut b_in, None,
            )?;
        }
        let m_best = n_new.prereq & !m_prereq;
        if m_best != 0 || b_in {
            let mut seen_zero = false;
            let mut seen_zero_no_in = false;
            let mut m_prev: Bitmask = 0;
            let mut m_best_no_in: Bitmask = 0;
            if b_in {
                self.add_virtual_one(
                    &terms, n_new, m_prereq, ALLBITS, WO_IN, &mut info, m_no_omit, &mut b_in, None,
                )?;
                m_best_no_in = n_new.prereq & !m_prereq;
                if m_best_no_in == 0 {
                    seen_zero = true;
                    seen_zero_no_in = true;
                }
            }
            loop {
                let mut m_next = ALLBITS;
                for c in &info.a_constraint {
                    let i_term = c.i_term_offset as usize;
                    let m_this = terms[i_term].prereq_right & !m_prereq;
                    if m_this > m_prev && m_this < m_next {
                        m_next = m_this;
                    }
                }
                m_prev = m_next;
                if m_next == ALLBITS {
                    break;
                }
                if m_next == m_best || m_next == m_best_no_in {
                    continue;
                }
                self.add_virtual_one(
                    &terms,
                    n_new,
                    m_prereq,
                    m_next | m_prereq,
                    0,
                    &mut info,
                    m_no_omit,
                    &mut b_in,
                    None,
                )?;
                if n_new.prereq == m_prereq {
                    seen_zero = true;
                    if !b_in {
                        seen_zero_no_in = true;
                    }
                }
            }
            if !seen_zero {
                self.add_virtual_one(
                    &terms, n_new, m_prereq, m_prereq, 0, &mut info, m_no_omit, &mut b_in, None,
                )?;
                if !b_in {
                    seen_zero_no_in = true;
                }
            }
            if !seen_zero_no_in {
                self.add_virtual_one(
                    &terms, n_new, m_prereq, m_prereq, WO_IN, &mut info, m_no_omit, &mut b_in, None,
                )?;
            }
        }
        Ok(())
    }
}
