//! wherecode.c: code generation for one level of the WHERE loop nest
//! (`sqlite3WhereCodeOneLoopStart`) and the `EXPLAIN QUERY PLAN` text.

use super::where_::{expr_covered_by_index, expr_is_table_constant, sqlite3_where_find_term, tix};
use super::*;
use crate::vm::codegen::build::{add_affinity_op, sqlite3_index_affinity_str};
use crate::vm::vdbe::{OPFLAG_USESEEKRESULT, SQLITE_STMTSTATUS_FULLSCAN_STEP};
use alloc::string::String;

/// `explainIndexColumnName`.
fn explain_index_column_name(idx: &Index, tab: &Table, i: usize) -> String {
    let c = idx.ai_column[i];
    if c == XN_EXPR {
        "<expr>".into()
    } else if c == XN_ROWID {
        "rowid".into()
    } else {
        tab.a_col[c as usize].name.clone()
    }
}

/// `%S` of a `SrcItem`: the alias, else `[db.]name`.
pub fn src_item_display(item: &SrcItem) -> String {
    // Subqueries area: `(subquery-N)` / `(join-N)` for unnamed subqueries.
    crate::vm::codegen::subquery::src_item_name(item)
}

/// `explainAppendTerm`.
fn explain_append_term(
    s: &mut String,
    idx: &Index,
    tab: &Table,
    n_term: usize,
    i_term: usize,
    b_and: bool,
    z_op: &str,
) {
    if b_and {
        s.push_str(" AND ");
    }
    if n_term > 1 {
        s.push('(');
    }
    for i in 0..n_term {
        if i > 0 {
            s.push(',');
        }
        s.push_str(&explain_index_column_name(idx, tab, i_term + i));
    }
    if n_term > 1 {
        s.push(')');
    }
    s.push_str(z_op);
    if n_term > 1 {
        s.push('(');
    }
    for i in 0..n_term {
        if i > 0 {
            s.push(',');
        }
        s.push('?');
    }
    if n_term > 1 {
        s.push(')');
    }
}

/// `explainIndexRange`.
fn explain_index_range(s: &mut String, lp: &WhereLoop, tab: &Table) {
    let idx = lp.p_index.as_ref().expect("index");
    let n_eq = lp.n_eq as usize;
    let n_skip = lp.n_skip as usize;
    if n_eq == 0 && lp.ws_flags & (WHERE_BTM_LIMIT | WHERE_TOP_LIMIT) == 0 {
        return;
    }
    s.push_str(" (");
    let mut i = 0;
    while i < n_eq {
        let z = explain_index_column_name(idx, tab, i);
        if i > 0 {
            s.push_str(" AND ");
        }
        if i >= n_skip {
            s.push_str(&alloc::format!("{z}=?"));
        } else {
            s.push_str(&alloc::format!("ANY({z})"));
        }
        i += 1;
    }
    let j = i;
    let mut b_and = i > 0;
    if lp.ws_flags & WHERE_BTM_LIMIT != 0 {
        explain_append_term(s, idx, tab, lp.n_btm as usize, j, b_and, ">");
        b_and = true;
    }
    if lp.ws_flags & WHERE_TOP_LIMIT != 0 {
        explain_append_term(s, idx, tab, lp.n_top as usize, j, b_and, "<");
    }
    s.push(')');
}

/// The text `sqlite3WhereAddExplainText` builds for one level.
pub fn where_explain_text(w: &WhereInfo, i_level: usize, wctrl_flags: u16) -> String {
    let level = &w.levels[i_level];
    let item = &w.p_tab_list.a[level.i_from as usize];
    let tab = item.p_tab.as_ref().expect("table");
    let lp = &level.w_loop;
    let flags = lp.ws_flags;
    let is_search = flags & (WHERE_BTM_LIMIT | WHERE_TOP_LIMIT) != 0
        || (flags & WHERE_VIRTUALTABLE == 0 && lp.n_eq > 0)
        || wctrl_flags & (WHERE_ORDERBY_MIN | WHERE_ORDERBY_MAX) != 0;
    let mut s = alloc::format!(
        "{} {}{}",
        if is_search { "SEARCH" } else { "SCAN" },
        src_item_display(item),
        if item.from_exists { " EXISTS" } else { "" }
    );
    if flags & (WHERE_IPK | WHERE_VIRTUALTABLE) == 0 {
        let idx = lp.p_index.as_ref().expect("index");
        let z_fmt = if !tab.has_rowid() && idx.is_primary_key() {
            is_search.then(|| "PRIMARY KEY".into())
        } else if flags & WHERE_PARTIALIDX != 0 {
            Some("AUTOMATIC PARTIAL COVERING INDEX".into())
        } else if flags & WHERE_AUTO_INDEX != 0 {
            Some("AUTOMATIC COVERING INDEX".into())
        } else if flags & (WHERE_IDX_ONLY | WHERE_EXPRIDX) != 0 {
            Some(alloc::format!("COVERING INDEX {}", idx.name))
        } else {
            Some(alloc::format!("INDEX {}", idx.name))
        };
        if let Some(z_fmt) = z_fmt {
            s.push_str(" USING ");
            s.push_str(&z_fmt);
            explain_index_range(&mut s, lp, tab);
        }
    } else if flags & WHERE_IPK != 0 && flags & WHERE_CONSTRAINT != 0 {
        let z_rowid = "rowid";
        s.push_str(&alloc::format!(" USING INTEGER PRIMARY KEY ({z_rowid}"));
        let c_range_op = if flags & (WHERE_COLUMN_EQ | WHERE_COLUMN_IN) != 0 {
            '='
        } else if flags & WHERE_BOTH_LIMIT == WHERE_BOTH_LIMIT {
            s.push_str(&alloc::format!(">? AND {z_rowid}"));
            '<'
        } else if flags & WHERE_BTM_LIMIT != 0 {
            '>'
        } else {
            '<'
        };
        s.push_str(&alloc::format!("{c_range_op}?)"));
    } else if flags & WHERE_VIRTUALTABLE != 0 {
        let v = &lp.u_vtab;
        let z = v.idx_str.as_deref().unwrap_or("");
        if v.b_idx_num_hex {
            s.push_str(&alloc::format!(
                " VIRTUAL TABLE INDEX 0x{:x}:{z}",
                v.idx_num as u32
            ));
        } else {
            s.push_str(&alloc::format!(" VIRTUAL TABLE INDEX {}:{z}", v.idx_num));
        }
    }
    if item.jointype & JT_LEFT != 0 {
        s.push_str(" LEFT-JOIN");
    }
    s
}

/// `sqlite3WhereExplainOneScan`: the `OP_Explain` of one loop, for
/// `EXPLAIN QUERY PLAN` (`pParse->explain==2`). Returns its address, or 0.
pub fn sqlite3_where_explain_one_scan(
    p: &mut Parse,
    w: &WhereInfo,
    i_level: usize,
    wctrl_flags: u16,
) -> i32 {
    if p.explain_top != 2 && !super::where_::is_stmt_scanstatus(p) {
        return 0;
    }
    let lp = &w.levels[i_level].w_loop;
    if lp.ws_flags & WHERE_MULTI_OR != 0 || wctrl_flags & WHERE_OR_SUBCLAUSE != 0 {
        return 0;
    }
    let addr = p.v.current_addr();
    let ret =
        p.v.add_op3(OP_Explain, addr, p.addr_explain, lp.r_run as i32);
    let z = where_explain_text(w, i_level, wctrl_flags);
    p.v.change_p4(ret, P4::Dynamic(z.into_bytes()));
    ret
}

/// `sqlite3WhereExplainBloomFilter` (always emitted).
pub fn sqlite3_where_explain_bloom_filter(p: &mut Parse, w: &WhereInfo, i_level: usize) {
    let level = &w.levels[i_level];
    let item = &w.p_tab_list.a[level.i_from as usize];
    let tab = item.p_tab.as_ref().expect("table");
    let mut s = alloc::format!("BLOOM FILTER ON {} (", src_item_display(item));
    let lp = &level.w_loop;
    if lp.ws_flags & WHERE_IPK != 0 {
        if tab.i_pkey >= 0 {
            s.push_str(&alloc::format!("{}=?", tab.a_col[tab.i_pkey as usize].name));
        } else {
            s.push_str("rowid=?");
        }
    } else {
        let idx = lp.p_index.as_ref().expect("index");
        for i in lp.n_skip as usize..lp.n_eq as usize {
            let z = explain_index_column_name(idx, tab, i);
            if i > lp.n_skip as usize {
                s.push_str(" AND ");
            }
            s.push_str(&alloc::format!("{z}=?"));
        }
    }
    s.push(')');
    let addr = p.v.current_addr();
    let parent = p.addr_explain;
    p.v.add_op4(OP_Explain, addr, parent, 0, P4::Dynamic(s.into_bytes()));
    let at = p.v.current_addr() - 1;
    super::where_::sqlite3_vdbe_scan_status(p, at, 0, 0, 0, None);
}

/// `sqlite3WhereAddScanStatus`: the `aScan[]` entry of loop `i_level`,
/// whose `OP_Explain` is at `addr_explain`.
pub fn sqlite3_where_add_scan_status(
    p: &mut Parse,
    w: &WhereInfo,
    i_level: usize,
    addr_explain: i32,
) {
    use super::where_::{sqlite3_vdbe_scan_status, sqlite3_vdbe_scan_status_range};
    if !super::where_::is_stmt_scanstatus(p) {
        return;
    }
    let lvl = &w.levels[i_level];
    let lp = &lvl.w_loop;
    let ws_flags = lp.ws_flags;
    let item = &w.p_tab_list.a[lvl.i_from as usize];
    let (z_obj, via_coroutine) = match &lp.p_index {
        Some(ix) if ws_flags & WHERE_VIRTUALTABLE == 0 => (Some(ix.name.clone()), false),
        _ => (
            (!item.z_name.is_empty()).then(|| item.z_name.clone()),
            item.via_coroutine,
        ),
    };
    let (addr_body, addr_visit, n_out) = (lvl.addr_body, lvl.addr_visit, lp.n_out);
    let (i_tab_cur, i_idx_cur) = (lvl.i_tab_cur, lvl.i_idx_cur);
    let addr_fill = item.subq_addr_fill_sub;
    sqlite3_vdbe_scan_status(p, addr_explain, addr_body, addr_visit, n_out, z_obj);
    if !via_coroutine {
        if ws_flags & (WHERE_MULTI_OR | WHERE_AUTO_INDEX) == 0 {
            sqlite3_vdbe_scan_status_range(p, addr_explain, -1, i_tab_cur);
        }
        if ws_flags & WHERE_INDEXED != 0 {
            sqlite3_vdbe_scan_status_range(p, addr_explain, -1, i_idx_cur);
        }
    } else {
        // The co-routine's body: from its first instruction to the one
        // before the end its OP_InitCoroutine jumps to.
        let end = p.v.get_op(addr_fill - 1).p2;
        sqlite3_vdbe_scan_status_range(p, addr_explain, addr_fill, end - 1);
    }
}

/// The virtual-table case of `sqlite3WhereCodeOneLoopStart`.
fn code_vtab_loop(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
    lp: &WhereLoop,
    i_cur: i32,
) -> Result<()> {
    use crate::vm::codegen::vtab::SQLITE_INDEX_CONSTRAINT_OFFSET;
    let n_constraint = lp.a_l_term.len();
    let terms: Vec<usize> = lp.a_l_term.iter().map(|&u| tix(&w.wc, u)).collect();
    if lp.u_vtab.m_handle_in != 0 {
        // OP_VInitIn (sqlite3_vtab_in): no module sets `mHandleIn` — the
        // VM's own modules never call it, and the public trait
        // (`crate::vtab::VTabModule::best_index`, adapted by `vm_app`) has
        // no way to ask for it — so the bit is never set.
        return Err(crate::vm::codegen::internal_error("sqlite3_vtab_in"));
    }
    let b_rev = (w.rev_mask >> i_level) & 1 != 0;
    p.may_abort();
    let i_reg = p.get_temp_range(n_constraint as i32 + 2);
    let mut addr_not_found = w.levels[i_level].addr_brk;
    for (j, &k) in terms.iter().enumerate() {
        let i_target = i_reg + j as i32 + 2;
        let t = &w.wc.a[k];
        if t.e_operator & WO_IN != 0 {
            code_equality_term(p, w, i_level, k, j, b_rev, i_target)?;
            addr_not_found = w.levels[i_level].addr_nxt;
            continue;
        }
        let right = t.p_expr.p_right.clone().expect("constraint value");
        let is_offset = t.e_match_op == SQLITE_INDEX_CONSTRAINT_OFFSET;
        code_expr_or_vector(p, &right, i_target, 1)?;
        if is_offset && lp.u_vtab.b_omit_offset {
            p.v.add_op2(OP_Integer, 0, w.vtab_i_offset);
            p.v.comment("Zero OFFSET counter");
        }
    }
    p.v.add_op2(OP_Integer, lp.u_vtab.idx_num, i_reg);
    p.v.add_op2(OP_Integer, n_constraint as i32, i_reg + 1);
    let p4 = match &lp.u_vtab.idx_str {
        Some(z) => P4::Dynamic(z.clone().into_bytes()),
        None => P4::NotUsed,
    };
    p.v.add_op4(OP_VFilter, i_cur, addr_not_found, i_reg, p4);
    let level = &mut w.levels[i_level];
    level.p1 = i_cur;
    level.op = if w.e_one_pass != 0 { OP_Noop } else { OP_VNext };
    level.p2 = p.v.current_addr();
    for (j, &k) in terms.iter().enumerate() {
        if j < 16 && (lp.u_vtab.omit_mask >> j) & 1 != 0 {
            disable_term(w, i_level, k);
            continue;
        }
        if w.wc.a[k].e_operator & WO_IN != 0 {
            // Reload the constraint value (xFilter may have changed its
            // type), then continue unless the IN constraint holds.
            let r = i_reg + j as i32 + 2;
            let level = &w.levels[i_level];
            for p_in in &level.a_in_loop {
                let op = p.v.get_op(p_in.addr_in_top).clone();
                if (op.opcode == OP_Column && op.p3 == r) || (op.opcode == OP_Rowid && op.p2 == r) {
                    p.v.add_op3(op.opcode, op.p1, op.p2, op.p3);
                    break;
                }
            }
            let t = &w.wc.a[k];
            let left = t.p_expr.left();
            let left = if t.i_field > 0 {
                left.x_list.as_ref().expect("vector").a[(t.i_field - 1) as usize]
                    .p_expr
                    .clone()
            } else {
                left.clone()
            };
            let mut reg = Expr::leaf(TK_REGISTER);
            reg.i_table = r;
            let cmp = Expr::pexpr(TK_EQ, Some(left), Some(reg));
            let addr_cont = w.levels[i_level].addr_cont;
            sqlite3_expr_if_false(p, &cmp, addr_cont, SQLITE_JUMPIFNULL)?;
        }
    }
    Ok(())
}

/// `disableTerm`.
fn disable_term(w: &mut WhereInfo, i_level: usize, mut k: usize) {
    let i_left_join = w.levels[i_level].i_left_join;
    let not_ready = w.levels[i_level].not_ready;
    let mut n_loop = 0;
    loop {
        let t = &mut w.wc.a[k];
        if !(t.wt_flags & TERM_CODED == 0
            && (i_left_join == 0 || t.p_expr.has(EP_OuterON))
            && not_ready & t.prereq_all == 0)
        {
            break;
        }
        if n_loop > 0 && t.wt_flags & TERM_LIKE != 0 {
            t.wt_flags |= TERM_LIKECOND;
        } else {
            t.wt_flags |= TERM_CODED;
        }
        if t.i_parent < 0 {
            break;
        }
        k = t.i_parent as usize;
        let parent = &mut w.wc.a[k];
        parent.n_child -= 1;
        if parent.n_child != 0 {
            break;
        }
        n_loop += 1;
    }
}

/// `whereLikeOptimizationStringFixup`: a LIKE-optimization bound becomes a
/// BLOB on the second pass of the LIKE loop.
fn like_string_fixup(p: &mut Parse, w: &WhereInfo, i_level: usize, k: usize) {
    if w.wc.a[k].wt_flags & TERM_LIKEOPT != 0 {
        let cntr = w.levels[i_level].i_like_rep_cntr;
        let addr = p.v.current_addr() - 1;
        let op = p.v.get_op(addr);
        op.p3 = (cntr >> 1) as i32;
        op.p5 = (cntr & 1) as u16;
    }
}

/// `codeApplyAffinity`.
fn code_apply_affinity(p: &mut Parse, mut base: i32, mut n: i32, z_aff: &[u8]) {
    let mut z = z_aff;
    while n > 0 && !z.is_empty() && z[0] <= SQLITE_AFF_BLOB {
        n -= 1;
        base += 1;
        z = &z[1..];
    }
    while n > 1 && z[(n - 1) as usize] <= SQLITE_AFF_BLOB {
        n -= 1;
    }
    if n > 0 {
        add_affinity_op(p, OP_Affinity, base, n, 0, &z[..n as usize]);
    }
}

/// `updateRangeAffinityStr` (one field).
fn update_range_affinity(right: &Expr, a: &mut u8) {
    if sqlite3_compare_affinity(right, *a) == SQLITE_AFF_BLOB
        || sqlite3_expr_needs_no_affinity_change(right, *a)
    {
        *a = SQLITE_AFF_BLOB;
    }
}

/// `updateRangeAffinityStr`.
fn update_range_affinity_str(right: &Expr, n: i32, z_aff: &mut [u8]) {
    for (i, a) in z_aff.iter_mut().enumerate().take(n.max(0) as usize) {
        let e = crate::vm::codegen::expr::sqlite3_vector_field_subexpr(right, i);
        update_range_affinity(e, a);
    }
}

/// `codeExprOrVector`.
fn code_expr_or_vector(p: &mut Parse, e: &Expr, i_reg: i32, n_reg: i32) -> Result<()> {
    if sqlite3_expr_is_vector(e) {
        if e.x_select.is_some() {
            let i_select = crate::vm::codegen::subquery::sqlite3_code_subselect(p, e)?;
            p.v.add_op3(OP_Copy, i_select, i_reg, n_reg - 1);
            return Ok(());
        }
        let list = e.x_list.as_ref().expect("vector list");
        for i in 0..n_reg {
            let x = list.a[i as usize].p_expr.clone();
            sqlite3_expr_code(p, &x, i_reg + i)?;
        }
        Ok(())
    } else {
        sqlite3_expr_code(p, e, i_reg)
    }
}

/// `codeINTerm`: set up a loop over the values of an `X IN (...)` term,
/// leaving the current value in `i_target`.
fn code_in_term(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
    k: usize,
    i_eq: usize,
    mut b_rev: bool,
    i_target: i32,
) -> Result<()> {
    let lp = w.levels[i_level].w_loop.clone();
    if lp.ws_flags & WHERE_VIRTUALTABLE == 0
        && let Some(ix) = &lp.p_index
        && ix.a_sort_order[i_eq] != 0
    {
        b_rev = !b_rev;
    }
    let x = w.wc.a[k].p_expr.clone();
    // `pLoop->aLTerm[i]->pExpr==pX`: the terms of one vector IN share
    // their parent's expression.
    let key = in_expr_key(&w.wc, w.wc.a[k].uid);
    let same = |wc: &WhereClause, r: TermRef| r != TERM_NONE && in_expr_key(wc, r) == key;
    if lp.a_l_term[..i_eq].iter().any(|&r| same(&w.wc, r)) {
        disable_term(w, i_level, k);
        return Ok(());
    }
    let n_eq = lp.a_l_term[i_eq..]
        .iter()
        .filter(|&&r| same(&w.wc, r))
        .count();
    let mut ai_map: Vec<i32> = Vec::new();
    let (e_type, i_tab) = if x.x_select.as_ref().is_none_or(|s| s.p_e_list.n_expr() == 1) {
        let r = sqlite3_find_in_index(p, &x, IN_INDEX_LOOP, None, None)?;
        // `x` is a copy of the term's expression: hand its EP_Subrtn state
        // back so a later coding of the term reuses the subroutine
        // (OP_OpenDup).
        copy_subrtn_state(&x, &w.wc.a[k].p_expr);
        r
    } else {
        let fields: Vec<usize> = lp.a_l_term[i_eq..]
            .iter()
            .filter(|&&r| same(&w.wc, r))
            .map(|&r| (w.wc.a[tix(&w.wc, r)].i_field - 1) as usize)
            .collect();
        let x_mod = remove_unindexable_in_clause_terms(p, &x, &fields);
        if n_eq > 1 {
            w.levels[i_level].w_loop.ws_flags &= !WHERE_IN_SEEKSCAN;
        }
        let n_col = x
            .x_select
            .as_ref()
            .map_or(0, |s| s.p_e_list.n_expr() as usize);
        ai_map = alloc::vec![0; n_col];
        sqlite3_find_in_index(p, &x_mod, IN_INDEX_LOOP, None, Some(&mut ai_map))?
    };
    if e_type == IN_INDEX_INDEX_DESC {
        b_rev = !b_rev;
    }
    p.v.add_op2(if b_rev { OP_Last } else { OP_Rewind }, i_tab, 0);
    let level = &mut w.levels[i_level];
    level.w_loop.ws_flags |= WHERE_IN_ABLE;
    if level.a_in_loop.is_empty() {
        level.addr_nxt = p.make_label();
    }
    if i_eq > 0 && level.w_loop.ws_flags & WHERE_IN_SEEKSCAN == 0 {
        level.w_loop.ws_flags |= WHERE_IN_EARLYOUT;
    }
    let lbl_null = p.make_label();
    let mut i_map = 0;
    for (i, &r) in lp.a_l_term.iter().enumerate().skip(i_eq) {
        if !same(&w.wc, r) {
            continue;
        }
        let i_out = i_target + (i - i_eq) as i32;
        let addr_in_top = if e_type == IN_INDEX_ROWID {
            p.v.add_op2(OP_Rowid, i_tab, i_out)
        } else {
            let i_col = ai_map.get(i_map).copied().unwrap_or(0);
            i_map += 1;
            p.v.add_op3(OP_Column, i_tab, i_col, i_out)
        };
        p.v.add_op2(OP_IsNull, i_out, lbl_null);
        let p_in = if i == i_eq {
            InLoop {
                i_cur: i_tab,
                addr_in_top,
                i_base: if i_eq > 0 { i_target - i as i32 } else { 0 },
                n_prefix: i_eq as i32,
                lbl_null,
                e_end_loop_op: if b_rev { OP_Prev } else { OP_Next },
            }
        } else {
            InLoop {
                addr_in_top,
                e_end_loop_op: OP_Noop,
                ..InLoop::default()
            }
        };
        w.levels[i_level].a_in_loop.push(p_in);
    }
    let level = &w.levels[i_level];
    if i_eq > 0 && level.w_loop.ws_flags & (WHERE_IN_SEEKSCAN | WHERE_VIRTUALTABLE) == 0 {
        p.v.add_op3(OP_SeekHit, level.i_idx_cur, 0, i_eq as i32);
    }
    Ok(())
}

/// `codeEqualityTerm`.
fn code_equality_term(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
    k: usize,
    i_eq: usize,
    b_rev: bool,
    i_target: i32,
) -> Result<i32> {
    let x = &w.wc.a[k].p_expr;
    let i_reg = if x.op == TK_EQ || x.op == TK_IS {
        // The term's own operand: a subquery coded in it is reused when the
        // term is coded again (`EP_Subrtn`).
        sqlite3_expr_code_target(p, x.p_right.as_deref(), i_target)?
    } else if x.op == TK_ISNULL {
        p.v.add_op2(OP_Null, 0, i_target);
        i_target
    } else {
        code_in_term(p, w, i_level, k, i_eq, b_rev, i_target)?;
        i_target
    };
    if w.levels[i_level].w_loop.ws_flags & WHERE_TRANSCONS == 0
        || w.wc.a[k].e_operator & WO_EQUIV == 0
    {
        disable_term(w, i_level, k);
    }
    Ok(i_reg)
}

/// `sqlite3IndexAffinityStr`, with the affinity of the key expressions of
/// an expression index.
fn index_affinity_str(p: &Parse, tab: &Table, idx: &Index) -> Vec<u8> {
    let mut z = sqlite3_index_affinity_str(tab, idx);
    if !idx.a_col_expr.is_empty()
        && let Some(x) = index_exprs(p, idx)
    {
        for (i, a) in z.iter_mut().enumerate() {
            if idx.ai_column[i] == XN_EXPR
                && let Some(Some(e)) = x.a_col_expr.get(i)
            {
                *a = sqlite3_expr_affinity(e).clamp(SQLITE_AFF_BLOB, SQLITE_AFF_NUMERIC);
            }
        }
    }
    z
}

/// `codeAllEqualityTerms`: returns `(regBase, zAff)`.
fn code_all_equality_terms(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
    b_rev: bool,
    n_extra_reg: i32,
) -> Result<(i32, Vec<u8>)> {
    let lp = w.levels[i_level].w_loop.clone();
    let n_eq = lp.n_eq as i32;
    let n_skip = lp.n_skip as i32;
    let idx = lp.p_index.clone().expect("index");
    let tab = w.p_tab_list.a[w.levels[i_level].i_from as usize]
        .p_tab
        .clone()
        .expect("table");
    let reg_base = p.n_mem + 1;
    p.n_mem += n_eq + n_extra_reg;
    let mut z_aff = index_affinity_str(p, &tab, &idx);
    if n_skip > 0 {
        let i_idx_cur = w.levels[i_level].i_idx_cur;
        p.v.add_op3(OP_Null, 0, reg_base, reg_base + n_skip - 1);
        p.v.add_op1(if b_rev { OP_Last } else { OP_Rewind }, i_idx_cur);
        p.v.comment(alloc::format!("begin skip-scan on {}", idx.name));
        let j = p.v.add_op0(OP_Goto);
        w.levels[i_level].addr_skip = p.v.add_op4_int(
            if b_rev { OP_SeekLT } else { OP_SeekGT },
            i_idx_cur,
            0,
            reg_base,
            n_skip,
        );
        p.v.jump_here(j);
        for j in 0..n_skip {
            p.v.add_op3(OP_Column, i_idx_cur, j, reg_base + j);
            p.v.comment(explain_index_column_name(&idx, &tab, j as usize));
        }
    }
    for j in n_skip as usize..n_eq as usize {
        let k = tix(&w.wc, lp.a_l_term[j]);
        let r1 = code_equality_term(p, w, i_level, k, j, b_rev, reg_base + j as i32)?;
        if r1 != reg_base + j as i32 {
            p.v.add_op2(OP_Copy, r1, reg_base + j as i32);
        }
        let t = &w.wc.a[k];
        if t.e_operator & WO_IN != 0 {
            if t.p_expr.x_select.is_some() {
                z_aff[j] = SQLITE_AFF_BLOB;
            }
        } else if t.e_operator & WO_ISNULL == 0 {
            let right = t.p_expr.right().clone();
            if t.wt_flags & TERM_IS == 0 && sqlite3_expr_can_be_null(&right) {
                p.v.add_op2(OP_IsNull, reg_base + j as i32, w.levels[i_level].addr_brk);
            }
            if sqlite3_compare_affinity(&right, z_aff[j]) == SQLITE_AFF_BLOB {
                z_aff[j] = SQLITE_AFF_BLOB;
            }
            if sqlite3_expr_needs_no_affinity_change(&right, z_aff[j]) {
                z_aff[j] = SQLITE_AFF_BLOB;
            }
        }
    }
    Ok((reg_base, z_aff))
}

/// `filterPullDown`.
fn filter_pull_down(
    p: &mut Parse,
    w: &mut WhereInfo,
    mut i_level: usize,
    addr_nxt: i32,
    not_ready: Bitmask,
) -> Result<()> {
    loop {
        i_level += 1;
        if i_level >= w.levels.len() {
            break;
        }
        let level = &w.levels[i_level];
        if level.reg_filter == 0 || level.w_loop.n_skip != 0 || level.w_loop.prereq & not_ready != 0
        {
            continue;
        }
        let saved_addr_brk = level.addr_brk;
        let reg_filter = level.reg_filter;
        w.levels[i_level].addr_brk = addr_nxt;
        if w.levels[i_level].w_loop.ws_flags & WHERE_IPK != 0 {
            let k = tix(&w.wc, w.levels[i_level].w_loop.a_l_term[0]);
            let reg_rowid = p.get_temp_reg();
            let reg_rowid = code_equality_term(p, w, i_level, k, 0, false, reg_rowid)?;
            p.v.add_op2(OP_MustBeInt, reg_rowid, addr_nxt);
            p.v.add_op4_int(OP_Filter, reg_filter, addr_nxt, reg_rowid, 1);
        } else {
            let n_eq = w.levels[i_level].w_loop.n_eq as i32;
            let (r1, z_aff) = code_all_equality_terms(p, w, i_level, false, 0)?;
            code_apply_affinity(p, r1, n_eq, &z_aff);
            p.v.add_op4_int(OP_Filter, reg_filter, addr_nxt, r1, n_eq);
        }
        w.levels[i_level].reg_filter = 0;
        w.levels[i_level].addr_brk = saved_addr_brk;
    }
    Ok(())
}

/// `sqlite3TableColumnToStorage`.
fn table_column_to_storage(tab: &Table, i_col: i16) -> i16 {
    if i_col < 0 || !tab.a_col.iter().any(|c| c.col_flags & COLFLAG_VIRTUAL != 0) {
        return i_col;
    }
    let i = i_col as usize;
    let n = tab.a_col[..i]
        .iter()
        .filter(|c| c.col_flags & COLFLAG_VIRTUAL == 0)
        .count();
    if tab.a_col[i].col_flags & COLFLAG_VIRTUAL != 0 {
        let n_nv_col = tab
            .a_col
            .iter()
            .filter(|c| c.col_flags & COLFLAG_VIRTUAL == 0)
            .count();
        (n_nv_col + i - n) as i16
    } else {
        n as i16
    }
}

/// `whereExprIsReady`.
fn where_expr_is_ready(w: &WhereInfo, level: &WhereLevel, item: &SrcItem, e: &Expr) -> bool {
    let jtype = item.jointype;
    if jtype & (JT_LEFT | JT_LTORJ | JT_RIGHT) != 0 {
        if !e.has(EP_OuterON | EP_InnerON) || (jtype & JT_LEFT != 0 && !e.has(EP_OuterON)) {
            // Defer WHERE terms until after the outer join; an inner ON
            // term cannot be used on the right table of a LEFT JOIN.
            return false;
        } else {
            let m = w.mask_set.get_mask(e.w_i_join);
            if m & level.not_ready != 0 {
                return false;
            }
        }
    }
    true
}

/// `sqlite3ExprContainsSubquery`.
fn expr_contains_subquery(e: &Expr) -> bool {
    if e.op == TK_SELECT || e.op == TK_EXISTS || e.x_select.is_some() {
        return true;
    }
    e.p_left.as_deref().is_some_and(expr_contains_subquery)
        || e.p_right.as_deref().is_some_and(expr_contains_subquery)
        || e.x_list
            .as_ref()
            .is_some_and(|l| l.a.iter().any(|it| expr_contains_subquery(&it.p_expr)))
}

/// `findNoMatchContinuation`.
fn find_no_match_continuation(p: &mut Parse, w: &mut WhereInfo, i_level: usize) -> i32 {
    if i_level < 2 {
        return 0;
    }
    let lp = &w.levels[i_level].w_loop;
    if lp.ws_flags & WHERE_CONSTRAINT != WHERE_COLUMN_EQ {
        return 0;
    }
    if lp.ws_flags & (WHERE_SKIPSCAN | WHERE_BIGNULL_SORT) != 0 {
        return 0;
    }
    let mut m_key: Bitmask = 0;
    for &r in &lp.a_l_term {
        let t = &w.wc.a[tix(&w.wc, r)];
        if expr_contains_subquery(&t.p_expr) {
            return 0;
        }
        m_key |= t.prereq_right;
    }
    let mut i_parent = i_level - 1;
    while i_parent > 0 && w.levels[i_parent].w_loop.mask_self & m_key == 0 {
        i_parent -= 1;
    }
    for i in i_parent..=i_level {
        if w.p_tab_list.a[w.levels[i].i_from as usize].jointype & JT_OUTER != 0 {
            return 0;
        }
    }
    let parent = &w.levels[i_parent];
    if parent.w_loop.ws_flags & WHERE_AUTO_INDEX != 0
        && m_key & m_key.wrapping_sub(1) == 0
        && !w.might_rerun_after_write()
    {
        let all = lp.a_l_term.iter().all(|&r| {
            let x = &w.wc.a[tix(&w.wc, r)].p_expr;
            x.p_right
                .as_deref()
                .is_some_and(|rr| expr_is_table_constant(rr, parent.i_tab_cur))
        });
        if all {
            if w.levels[i_parent].addr_delete_cont == 0 {
                w.levels[i_parent].addr_delete_cont = p.make_label();
            }
            return w.levels[i_parent].addr_delete_cont;
        }
    }
    w.levels[i_parent].addr_cont
}

/// `whereApplyPartialIndexConstraints`: `truth` (the WHERE clause of the
/// partial index driving the loop) holds, so the terms it implies are coded.
fn where_apply_partial_index_constraints(truth: &Expr, i_tab_cur: i32, wc: &mut WhereClause) {
    let mut truth = truth;
    while truth.op == TK_AND {
        where_apply_partial_index_constraints(truth.left(), i_tab_cur, wc);
        truth = truth.right();
    }
    for t in &mut wc.a {
        if t.wt_flags & TERM_CODED != 0 {
            continue;
        }
        if sqlite3_expr_compare(Some(&t.p_expr), Some(truth), i_tab_cur) == 0 {
            t.wt_flags |= TERM_CODED;
        }
    }
}

/// `whereLoopIsOneRow`.
fn where_loop_is_one_row(w: &WhereInfo, lp: &WhereLoop) -> bool {
    let idx = lp.p_index.as_ref().expect("index");
    if idx.on_error != 0 && lp.n_skip == 0 && lp.n_eq == idx.n_key_col {
        for &r in &lp.a_l_term[..lp.n_eq as usize] {
            if w.wc.a[tix(&w.wc, r)].e_operator & (WO_IS | WO_ISNULL) != 0 {
                return false;
            }
        }
        return true;
    }
    false
}

/// `sqlite3WhereCodeOneLoopStart`.
pub fn sqlite3_where_code_one_loop_start(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
    not_ready: Bitmask,
) -> Result<Bitmask> {
    let lp = w.levels[i_level].w_loop.clone();
    let i_from = w.levels[i_level].i_from as usize;
    let item = w.p_tab_list.a[i_from].clone();
    let tab = item.p_tab.clone().expect("table");
    let i_cur = item.i_cursor;
    w.levels[i_level].not_ready = not_ready & !w.mask_set.get_mask(i_cur);
    let b_rev = (w.rev_mask >> i_level) & 1 != 0;

    let addr_brk = w.levels[i_level].addr_brk;
    w.levels[i_level].addr_nxt = addr_brk;
    let addr_cont = p.make_label();
    w.levels[i_level].addr_cont = addr_cont;
    let mut addr_miss = find_no_match_continuation(p, w, i_level);

    if w.levels[i_level].i_from > 0 && item.jointype & JT_LEFT != 0 {
        p.n_mem += 1;
        w.levels[i_level].i_left_join = p.n_mem;
        p.v.add_op2(OP_Integer, 0, p.n_mem);
        p.v.comment("init LEFT JOIN match flag");
    }

    let mut p_idx: Option<Rc<Index>> = None;
    if item.via_coroutine {
        // Case 1: a co-routine (subqueries area).
        let reg_yield = item.subq_reg_return;
        p.v.add_op3(OP_InitCoroutine, reg_yield, 0, item.subq_addr_fill_sub);
        w.levels[i_level].p2 = p.v.add_op2(OP_Yield, reg_yield, addr_brk);
        p.v.comment(alloc::format!("next row of {}", tab.name));
        w.levels[i_level].op = OP_Goto;
    } else if lp.ws_flags & WHERE_VIRTUALTABLE != 0 {
        // Case 1: a virtual table, read with VFilter and VNext.
        code_vtab_loop(p, w, i_level, &lp, i_cur)?;
    } else if lp.ws_flags & WHERE_IPK != 0 && lp.ws_flags & (WHERE_COLUMN_IN | WHERE_COLUMN_EQ) != 0
    {
        // Case 2: rowid == EXPR.
        let k = tix(&w.wc, lp.a_l_term[0]);
        p.n_mem += 1;
        let i_release_reg = p.n_mem;
        let i_rowid_reg = code_equality_term(p, w, i_level, k, 0, b_rev, i_release_reg)?;
        if i_rowid_reg != i_release_reg {
            p.release_temp_reg(i_release_reg);
        }
        let addr_nxt = w.levels[i_level].addr_nxt;
        if addr_miss == 0 {
            addr_miss = addr_nxt;
        }
        let reg_filter = w.levels[i_level].reg_filter;
        if reg_filter != 0 {
            p.v.add_op2(OP_MustBeInt, i_rowid_reg, addr_miss);
            p.v.add_op4_int(OP_Filter, reg_filter, addr_miss, i_rowid_reg, 1);
            filter_pull_down(p, w, i_level, addr_nxt, not_ready)?;
        }
        p.v.add_op3(OP_SeekRowid, i_cur, addr_miss, i_rowid_reg);
        w.levels[i_level].op = OP_Noop;
    } else if lp.ws_flags & WHERE_IPK != 0 && lp.ws_flags & WHERE_COLUMN_RANGE != 0 {
        // Case 3: rowid range.
        let mut j = 0;
        let mut p_start = None;
        let mut p_end = None;
        if lp.ws_flags & WHERE_BTM_LIMIT != 0 {
            p_start = Some(tix(&w.wc, lp.a_l_term[j]));
            j += 1;
        }
        if lp.ws_flags & WHERE_TOP_LIMIT != 0 {
            p_end = Some(tix(&w.wc, lp.a_l_term[j]));
        }
        if b_rev {
            core::mem::swap(&mut p_start, &mut p_end);
        }
        let mut test_op = OP_Noop;
        let mut mem_end_value = 0;
        if let Some(ks) = p_start {
            const A_MOVE_OP: [u8; 4] = [OP_SeekGT, OP_SeekLE, OP_SeekLT, OP_SeekGE];
            let x = w.wc.a[ks].p_expr.clone();
            let (r1, r_temp, op);
            if sqlite3_expr_is_vector(x.right()) {
                r1 = p.get_temp_reg();
                r_temp = r1;
                // The term's own node: a subquery coded here is reused
                // (EP_Subrtn) when the whole vector comparison is checked.
                code_expr_or_vector(p, w.wc.a[ks].p_expr.right(), r1, 1)?;
                op = A_MOVE_OP[(((x.op - TK_GT).wrapping_sub(1) & 0x3) | 0x1) as usize];
            } else {
                let mut t = 0;
                r1 = sqlite3_expr_code_temp(p, x.right(), &mut t)?;
                r_temp = t;
                disable_term(w, i_level, ks);
                op = A_MOVE_OP[(x.op - TK_GT) as usize];
            }
            p.v.add_op3(op, i_cur, addr_brk, r1);
            p.v.comment("pk");
            p.release_temp_reg(r_temp);
        } else {
            let op = if b_rev { OP_Last } else { OP_Rewind };
            p.v.add_op2(op, i_cur, w.levels[i_level].addr_halt);
        }
        if let Some(ke) = p_end {
            let x = w.wc.a[ke].p_expr.clone();
            let is_vector = sqlite3_expr_is_vector(x.right());
            p.n_mem += 1;
            mem_end_value = p.n_mem;
            code_expr_or_vector(p, w.wc.a[ke].p_expr.right(), mem_end_value, 1)?;
            test_op = match (!is_vector && (x.op == TK_LT || x.op == TK_GT), b_rev) {
                (true, false) => OP_Ge,
                (true, true) => OP_Le,
                (false, false) => OP_Gt,
                (false, true) => OP_Lt,
            };
            if !is_vector {
                disable_term(w, i_level, ke);
            }
        }
        let start = p.v.current_addr();
        let level = &mut w.levels[i_level];
        level.op = if b_rev { OP_Prev } else { OP_Next };
        level.p1 = i_cur;
        level.p2 = start;
        if test_op != OP_Noop {
            p.n_mem += 1;
            let i_rowid_reg = p.n_mem;
            p.v.add_op2(OP_Rowid, i_cur, i_rowid_reg);
            p.v.add_op3(test_op, mem_end_value, addr_brk, i_rowid_reg);
            p.v.change_p5((SQLITE_AFF_NUMERIC | SQLITE_JUMPIFNULL) as u16);
        }
    } else if lp.ws_flags & WHERE_INDEXED != 0 {
        // Case 4: an index.
        const A_START_OP: [u8; 8] = [
            0, 0, OP_Rewind, OP_Last, OP_SeekGT, OP_SeekLT, OP_SeekGE, OP_SeekLE,
        ];
        const A_END_OP: [u8; 4] = [OP_IdxGE, OP_IdxGT, OP_IdxLE, OP_IdxLT];
        let n_eq = lp.n_eq as i32;
        let mut n_btm = lp.n_btm as i32;
        let mut n_top = lp.n_top as i32;
        let idx = lp.p_index.clone().expect("indexed loop");
        let i_idx_cur = w.levels[i_level].i_idx_cur;
        let mut j = n_eq as usize;
        let mut p_range_start = None;
        let mut p_range_end = None;
        let mut n_extra_reg = 0;
        let mut b_seek_past_null = false;
        let mut b_stop_at_null = false;
        if lp.ws_flags & WHERE_BTM_LIMIT != 0 {
            p_range_start = Some(tix(&w.wc, lp.a_l_term[j]));
            j += 1;
            n_extra_reg = n_extra_reg.max(n_btm);
        }
        if lp.ws_flags & WHERE_TOP_LIMIT != 0 {
            let k = tix(&w.wc, lp.a_l_term[j]);
            p_range_end = Some(k);
            n_extra_reg = n_extra_reg.max(n_top);
            if w.wc.a[k].wt_flags & TERM_LIKEOPT != 0 {
                // iLikeRepCntr stores 2x the counter register; the bottom
                // bit is the search order (ASC or DESC).
                p.n_mem += 1;
                let desc = idx.a_sort_order[n_eq as usize] != 0;
                w.levels[i_level].i_like_rep_cntr =
                    ((p.n_mem as u32) << 1) | u32::from(b_rev ^ desc);
            }
            if p_range_start.is_none() {
                let jc = idx.ai_column[n_eq as usize];
                if (jc >= 0 && tab.a_col[jc as usize].not_null == 0) || jc == XN_EXPR {
                    b_seek_past_null = true;
                }
            }
        }
        // WHERE_BIGNULL_SORT: separate ordered scans of the NULL and the
        // non-NULL entries of column nEq.
        let mut reg_bignull = 0;
        if lp.ws_flags & (WHERE_TOP_LIMIT | WHERE_BTM_LIMIT) == 0
            && lp.ws_flags & WHERE_IN_SEEKSCAN == 0
            && lp.ws_flags & WHERE_BIGNULL_SORT != 0
        {
            n_extra_reg = 1;
            b_seek_past_null = true;
            p.n_mem += 1;
            reg_bignull = p.n_mem;
            w.levels[i_level].reg_bignull = reg_bignull;
            if w.levels[i_level].i_left_join != 0 {
                p.v.add_op2(OP_Integer, 0, reg_bignull);
            }
            w.levels[i_level].addr_bignull = p.make_label();
        }
        if (n_eq as u16) < idx.n_column && b_rev == (idx.a_sort_order[n_eq as usize] == 0) {
            core::mem::swap(&mut p_range_end, &mut p_range_start);
            core::mem::swap(&mut b_seek_past_null, &mut b_stop_at_null);
            core::mem::swap(&mut n_btm, &mut n_top);
        }
        if (i_level > 0 || w.wctrl_flags & WHERE_OR_SUBCLAUSE != 0)
            && lp.ws_flags & WHERE_IN_SEEKSCAN != 0
        {
            // OP_SeekScan must not see a valid row on the first iteration.
            p.v.add_op1(OP_NullRow, i_idx_cur);
        }
        let (reg_base, mut z_start_aff) =
            code_all_equality_terms(p, w, i_level, b_rev, n_extra_reg)?;
        // codeINTerm updates the loop flags.
        let lp = w.levels[i_level].w_loop.clone();
        if w.levels[i_level].i_like_rep_cntr != 0 {
            // The LIKE optimization loop needs an addrNxt label, as IN
            // scans do.
            if w.levels[i_level].addr_nxt == w.levels[i_level].addr_brk {
                w.levels[i_level].addr_nxt = p.make_label();
            }
            p.v.add_op2(
                OP_Integer,
                1,
                (w.levels[i_level].i_like_rep_cntr >> 1) as i32,
            );
            p.v.comment("LIKE loop counter");
            w.levels[i_level].addr_like_rep = p.v.current_addr();
        }
        let mut z_end_aff: Option<Vec<u8>> = None;
        if n_top != 0 {
            z_end_aff = Some(z_start_aff[n_eq as usize..].to_vec());
        }
        let addr_nxt = if reg_bignull != 0 {
            w.levels[i_level].addr_bignull
        } else {
            w.levels[i_level].addr_nxt
        };
        if addr_miss == 0 {
            addr_miss = addr_nxt;
        }
        let mut start_eq = match p_range_start {
            None => true,
            Some(k) => w.wc.a[k].e_operator & (WO_LE | WO_GE) != 0,
        };
        let mut end_eq = match p_range_end {
            None => true,
            Some(k) => w.wc.a[k].e_operator & (WO_LE | WO_GE) != 0,
        };
        let mut start_constraints = p_range_start.is_some() || n_eq > 0;
        let mut n_constraint = n_eq;
        if let Some(k) = p_range_start {
            let right = w.wc.a[k].p_expr.right().clone();
            code_expr_or_vector(p, &right, reg_base + n_eq, n_btm)?;
            like_string_fixup(p, w, i_level, k);
            if w.wc.a[k].wt_flags & TERM_VNULL == 0 && sqlite3_expr_can_be_null(&right) {
                p.v.add_op2(OP_IsNull, reg_base + n_eq, addr_nxt);
            }
            update_range_affinity_str(&right, n_btm, &mut z_start_aff[n_eq as usize..]);
            n_constraint += n_btm;
            if sqlite3_expr_is_vector(&right) {
                start_eq = true;
            } else {
                disable_term(w, i_level, k);
            }
            b_seek_past_null = false;
        } else if b_seek_past_null {
            start_eq = false;
            p.v.add_op2(OP_Null, 0, reg_base + n_eq);
            start_constraints = true;
            n_constraint += 1;
        } else if reg_bignull != 0 {
            p.v.add_op2(OP_Null, 0, reg_base + n_eq);
            start_constraints = true;
            n_constraint += 1;
        }
        code_apply_affinity(
            p,
            reg_base,
            n_constraint - i32::from(b_seek_past_null),
            &z_start_aff,
        );
        // The skip-scan prologue already positioned the cursor.
        let skip_seek = lp.n_skip > 0 && n_constraint == lp.n_skip as i32;
        if !skip_seek && reg_bignull != 0 {
            p.v.add_op2(OP_Integer, 1, reg_bignull);
            p.v.comment("NULL-scan pass ctr");
        }
        let reg_filter = if skip_seek {
            0
        } else {
            w.levels[i_level].reg_filter
        };
        if reg_filter != 0 {
            p.v.add_op4_int(OP_Filter, reg_filter, addr_miss, reg_base, n_eq);
            filter_pull_down(p, w, i_level, addr_nxt, not_ready)?;
        }
        let op = A_START_OP
            [((start_constraints as usize) << 2) + ((start_eq as usize) << 1) + b_rev as usize];
        let mut addr_seek_scan = 0;
        if !skip_seek && lp.ws_flags & WHERE_IN_SEEKSCAN != 0 && op == OP_SeekGE {
            // TUNING: steps tried before a seek, from the size of the btree.
            addr_seek_scan =
                p.v.add_op1(OP_SeekScan, (idx.ai_row_log_est[0] as i32 + 9) / 10);
            if p_range_start.is_some() || p_range_end.is_some() {
                p.v.change_p5(1);
                let a = p.v.current_addr() + 1;
                p.v.get_op(addr_seek_scan).p2 = a;
                addr_seek_scan = 0;
            }
        }
        if !skip_seek {
            p.v.add_op4_int(op, i_idx_cur, addr_miss, reg_base, n_constraint);
            if reg_bignull != 0 {
                let a = p.v.current_addr() + 2;
                p.v.add_op2(OP_Goto, 0, a);
                let op = A_START_OP[usize::from(n_constraint > 1) * 4 + 2 + b_rev as usize];
                p.v.add_op4_int(
                    op,
                    i_idx_cur,
                    addr_nxt,
                    reg_base,
                    n_constraint - i32::from(start_eq),
                );
            }
        }

        n_constraint = n_eq;
        if let Some(k) = p_range_end {
            let right = w.wc.a[k].p_expr.right().clone();
            code_expr_or_vector(p, &right, reg_base + n_eq, n_top)?;
            like_string_fixup(p, w, i_level, k);
            if w.wc.a[k].wt_flags & TERM_VNULL == 0 && sqlite3_expr_can_be_null(&right) {
                p.v.add_op2(OP_IsNull, reg_base + n_eq, addr_nxt);
            }
            if let Some(za) = &mut z_end_aff {
                update_range_affinity_str(&right, n_top, za);
                let za = za.clone();
                code_apply_affinity(p, reg_base + n_eq, n_top, &za);
            }
            n_constraint += n_top;
            if sqlite3_expr_is_vector(&right) {
                end_eq = true;
            } else {
                disable_term(w, i_level, k);
            }
        } else if b_stop_at_null {
            if reg_bignull == 0 {
                p.v.add_op2(OP_Null, 0, reg_base + n_eq);
                end_eq = false;
            }
            n_constraint += 1;
        }
        w.levels[i_level].p2 = p.v.current_addr();
        if n_constraint != 0 {
            if reg_bignull != 0 {
                // Skip the end-of-range check during the NULL-scan.
                let a = p.v.current_addr() + 3;
                p.v.add_op2(OP_IfNot, reg_bignull, a);
                p.v.comment("If NULL-scan 2nd pass");
            }
            let op = A_END_OP[(b_rev as usize) * 2 + end_eq as usize];
            p.v.add_op4_int(op, i_idx_cur, addr_nxt, reg_base, n_constraint);
            if addr_seek_scan != 0 {
                p.v.jump_here(addr_seek_scan);
            }
        }
        if reg_bignull != 0 {
            // During a NULL-scan, stop at the end of the NULLs.
            let a = p.v.current_addr() + 2;
            p.v.add_op2(OP_If, reg_bignull, a);
            p.v.comment("If NULL-scan 1st pass");
            let op = A_END_OP[(b_rev as usize) * 2 + b_seek_past_null as usize];
            p.v.add_op4_int(
                op,
                i_idx_cur,
                addr_nxt,
                reg_base,
                n_constraint + i32::from(b_seek_past_null),
            );
        }
        if lp.ws_flags & WHERE_IN_EARLYOUT != 0 {
            p.v.add_op3(OP_SeekHit, i_idx_cur, n_eq, n_eq);
        }
        let omit_table = lp.ws_flags & WHERE_IDX_ONLY != 0
            && w.wctrl_flags & (WHERE_OR_SUBCLAUSE | WHERE_RIGHT_JOIN) == 0;
        if !omit_table && !tab.has_rowid() {
            if i_cur != i_idx_cur {
                // Seek the PRIMARY KEY b-tree of the WITHOUT ROWID table.
                let pk = tab.pk_index().expect("WITHOUT ROWID PRIMARY KEY").clone();
                let n_pk = pk.n_key_col as i32;
                let i_rowid_reg = p.get_temp_range(n_pk);
                for (j, &c) in pk.ai_column[..n_pk as usize].iter().enumerate() {
                    let k = idx.table_column_to_index(c);
                    p.v.add_op3(OP_Column, i_idx_cur, k, i_rowid_reg + j as i32);
                }
                p.v.add_op4_int(OP_NotFound, i_cur, addr_cont, i_rowid_reg, n_pk);
            }
        } else if !omit_table {
            // codeDeferredSeek
            w.b_deferred_seek = true;
            p.v.add_op3(OP_DeferredSeek, i_idx_cur, 0, i_cur);
            if w.wctrl_flags & (WHERE_OR_SUBCLAUSE | WHERE_RIGHT_JOIN) != 0 && p.write_mask == 0 {
                // Map table columns to index columns (P4_INTARRAY).
                let n_col = tab.a_col.len();
                let mut ai = alloc::vec![0u32; n_col + 1];
                ai[0] = n_col as u32;
                for (i, &x1) in idx.ai_column[..idx.n_column as usize - 1]
                    .iter()
                    .enumerate()
                {
                    if x1 >= 0 {
                        let x2 = table_column_to_storage(&tab, x1);
                        ai[x2 as usize + 1] = i as u32 + 1;
                    }
                }
                // P4::IntArray omits the leading element count.
                let a = p.v.current_addr() - 1;
                p.v.change_p4(a, P4::IntArray(ai[1..].to_vec()));
            }
        }
        if w.levels[i_level].i_left_join == 0 {
            // A partial index driving the loop makes the WHERE terms its
            // own WHERE clause implies redundant (not for outer joins).
            if w.levels[i_level].p_rj.is_none()
                && let Some(part) = index_exprs(p, &idx).and_then(|x| x.p_part_idx_where.clone())
            {
                where_apply_partial_index_constraints(&part, i_cur, &mut w.wc);
            }
        }
        let n_in = w.levels[i_level].a_in_loop.len();
        let one_row = n_in > 0 && reg_bignull == 0 && where_loop_is_one_row(w, &lp);
        let level = &mut w.levels[i_level];
        level.op = if lp.ws_flags & WHERE_ONEROW != 0 || one_row {
            OP_Noop
        } else if b_rev {
            OP_Prev
        } else {
            OP_Next
        };
        let level = &mut w.levels[i_level];
        level.p1 = i_idx_cur;
        level.p3 = i32::from(lp.ws_flags & WHERE_UNQ_WANTED != 0);
        if lp.ws_flags & WHERE_CONSTRAINT == 0 {
            level.p5 = SQLITE_STMTSTATUS_FULLSCAN_STEP;
        }
        if !omit_table {
            p_idx = Some(idx);
        }
    } else if lp.ws_flags & WHERE_MULTI_OR != 0 {
        // Case 5: two or more separately indexed terms connected by OR.
        p.n_tab += 1;
        let i_cov_cur = p.n_tab - 1;
        p.n_mem += 1;
        let reg_return = p.n_mem;
        let mut reg_rowset = 0;
        let mut reg_rowid = 0;
        let i_loop_body = p.make_label();
        let mut untested_terms = false;
        let k_term = tix(&w.wc, lp.a_l_term[0]);
        let or_wc = w.wc.a[k_term]
            .or_info
            .as_ref()
            .expect("OR term info")
            .wc
            .clone();
        w.levels[i_level].op = OP_Return;
        w.levels[i_level].p1 = reg_return;

        // The table being scanned in a[0] and the not-ready tables after it.
        let or_tab = if w.levels.len() > 1 || item.from_exists {
            let mut t = w.p_tab_list.clone();
            t.a.clear();
            t.a.push(item.clone());
            // Subqueries area: the EXISTS early exit applies to this loop as
            // a whole, not to the OR sub-loops.
            t.a[0].from_exists = false;
            for k in i_level + 1..w.levels.len() {
                t.a.push(w.p_tab_list.a[w.levels[k].i_from as usize].clone());
            }
            t
        } else {
            w.p_tab_list.clone()
        };

        if w.wctrl_flags & WHERE_DUPLICATES_OK == 0 {
            if tab.has_rowid() {
                p.n_mem += 1;
                reg_rowset = p.n_mem;
                p.v.add_op2(OP_Null, 0, reg_rowset);
            } else {
                let pk = tab.pk_index().expect("WITHOUT ROWID PRIMARY KEY").clone();
                reg_rowset = p.n_tab;
                p.n_tab += 1;
                let a =
                    p.v.add_op2(OP_OpenEphemeral, reg_rowset, pk.n_key_col as i32);
                // The PRIMARY KEY set has no plan line of its own.
                p.sq.eqp_ephemeral.push(a);
                sqlite3_vdbe_set_p4_key_info(p, &pk)?;
            }
            p.n_mem += 1;
            reg_rowid = p.n_mem;
        }
        let i_ret_init = p.v.add_op2(OP_Integer, 0, reg_return);

        // "(x1 OR x2 OR ...) AND y": evaluate each xN AND y.
        let mut p_and_expr: Option<Expr> = None;
        if w.wc.a.len() > 1 {
            for i_term in 0..w.wc.a.len() {
                if i_term == k_term {
                    continue;
                }
                let t = &w.wc.a[i_term];
                if t.wt_flags & (TERM_VIRTUAL | TERM_CODED | TERM_SLICE) != 0 {
                    continue;
                }
                if t.e_operator & WO_ALL == 0 {
                    continue;
                }
                if t.p_expr.has(EP_Subquery) {
                    continue;
                }
                if !where_expr_is_ready(w, &w.levels[i_level], &item, &t.p_expr) {
                    continue;
                }
                let e = t.p_expr.clone();
                p_and_expr = crate::vm::codegen::from::sqlite3_expr_and(p_and_expr, Some(e));
            }
            if let Some(a) = p_and_expr.take() {
                // No AND short-circuit (the C `TK_AND|0x10000`).
                p_and_expr = Some(Expr::pexpr(TK_AND, None, Some(a)));
            }
        }

        super::where_::sqlite3_vdbe_explain(p, 1, String::from("MULTI-INDEX OR"));
        let mut p_cov: Option<Rc<Index>> = None;
        let n_or = or_wc.a.len();
        for (ii, or_term) in or_wc.a.iter().enumerate() {
            if or_term.left_cursor != i_cur && or_term.e_operator & WO_AND == 0 {
                continue;
            }
            let mut or_expr = or_term.p_expr.clone();
            if let Some(a) = &p_and_expr {
                let mut a = a.clone();
                a.p_left = Some(Box::new(or_expr));
                or_expr = a;
            }
            super::where_::sqlite3_vdbe_explain(p, 1, alloc::format!("INDEX {}", ii + 1));
            let sub = sqlite3_where_begin(
                p,
                &or_tab,
                Some(&or_expr),
                None,
                None,
                None,
                WHERE_OR_SUBCLAUSE,
                i_cov_cur,
            )?;
            let addr_explain = sqlite3_where_explain_one_scan(p, &sub, 0, 0);
            sqlite3_where_add_scan_status(p, &sub, 0, addr_explain);
            // C shares the pAndExpr nodes between the sub-WHEREs, so an IN
            // subroutine the first one codes is reused (OP_OpenDup) by the
            // next: carry its EP_Subrtn state back from the coded terms.
            if let Some(a) = &p_and_expr {
                let mut conj = Vec::new();
                and_conjuncts(a.p_right.as_deref(), &mut conj);
                for t in &sub.wc.a {
                    for &c in &conj {
                        if crate::vm::codegen::expr::sqlite3_expr_compare(
                            Some(&t.p_expr),
                            Some(c),
                            -1,
                        ) == 0
                        {
                            copy_subrtn_state(&t.p_expr, c);
                        }
                    }
                }
            }
            let mut jmp1 = 0;
            if w.wctrl_flags & WHERE_DUPLICATES_OK == 0 {
                let i_set = if ii == n_or - 1 { -1 } else { ii as i32 };
                if tab.has_rowid() {
                    sqlite3_expr_code_get_column_of_table(p, &tab, i_cur, -1, reg_rowid)?;
                    jmp1 =
                        p.v.add_op4_int(OP_RowSetTest, reg_rowset, 0, reg_rowid, i_set);
                } else {
                    let pk = tab.pk_index().expect("WITHOUT ROWID PRIMARY KEY").clone();
                    let n_pk = pk.n_key_col as i32;
                    // Read the PK into an array of temp registers.
                    let r = p.get_temp_range(n_pk);
                    for i_pk in 0..n_pk {
                        let i_col = pk.ai_column[i_pk as usize] as i32;
                        sqlite3_expr_code_get_column_of_table(p, &tab, i_cur, i_col, r + i_pk)?;
                    }
                    // Skip a key already in the temp table; record it unless
                    // no later sub-WHERE tests for it.
                    if i_set != 0 {
                        jmp1 = p.v.add_op4_int(OP_Found, reg_rowset, 0, r, n_pk);
                    }
                    if i_set >= 0 {
                        p.v.add_op3(OP_MakeRecord, r, n_pk, reg_rowid);
                        p.v.add_op4_int(OP_IdxInsert, reg_rowset, reg_rowid, r, n_pk);
                        if i_set != 0 {
                            p.v.change_p5(OPFLAG_USESEEKRESULT);
                        }
                    }
                    p.release_temp_range(r, n_pk);
                }
            }
            p.v.add_op2(OP_Gosub, reg_return, i_loop_body);
            if jmp1 != 0 {
                p.v.jump_here(jmp1);
            }
            if sub.untested_terms {
                untested_terms = true;
            }
            let sub_loop = &sub.levels[0].w_loop;
            if sub_loop.ws_flags & WHERE_INDEXED != 0
                && (ii == 0
                    || match (&sub_loop.p_index, &p_cov) {
                        (Some(a), Some(b)) => Rc::ptr_eq(a, b) || a.name == b.name,
                        _ => false,
                    })
                && (tab.has_rowid()
                    || !sub_loop
                        .p_index
                        .as_ref()
                        .is_some_and(|x| x.is_primary_key()))
            {
                p_cov = sub_loop.p_index.clone();
            } else {
                p_cov = None;
            }
            if sub.uses_deferred_seek() {
                w.b_deferred_seek = true;
            }
            sqlite3_where_end(p, sub)?;
            super::where_::sqlite3_vdbe_explain_pop(p);
        }
        super::where_::sqlite3_vdbe_explain_pop(p);
        if p_cov.is_some() {
            w.levels[i_level].i_idx_cur = i_cov_cur;
        }
        w.levels[i_level].p_covering_idx = p_cov;
        let here = p.v.current_addr();
        p.v.get_op(i_ret_init).p1 = here;
        p.v.goto(w.levels[i_level].addr_brk);
        p.resolve_label(i_loop_body);
        w.levels[i_level].p2 = p.v.current_addr();
        if !untested_terms {
            disable_term(w, i_level, k_term);
        }
    } else if item.is_recursive {
        // Case 6, subqueries area: the recursive table of a recursive CTE
        // holds one row in a pseudo-cursor; no Rewind / Next.
        w.levels[i_level].op = OP_Noop;
    } else {
        // Case 6: a full table scan.
        let addr_halt = w.levels[i_level].addr_halt;
        let a =
            p.v.add_op2(if b_rev { OP_Last } else { OP_Rewind }, i_cur, addr_halt);
        let level = &mut w.levels[i_level];
        level.op = if b_rev { OP_Prev } else { OP_Next };
        level.p1 = i_cur;
        level.p2 = 1 + a;
        level.p5 = SQLITE_STMTSTATUS_FULLSCAN_STEP;
    }

    w.levels[i_level].addr_visit = p.v.current_addr();

    // Test every term that can be completely computed by this point.
    let mut i_loop = if p_idx.is_some() { 1 } else { 2 };
    loop {
        let mut i_next = 0;
        for k in 0..w.wc.a.len() {
            let t = &w.wc.a[k];
            if t.wt_flags & (TERM_VIRTUAL | TERM_CODED) != 0 {
                continue;
            }
            if t.prereq_all & w.levels[i_level].not_ready != 0 {
                w.untested_terms = true;
                continue;
            }
            if !where_expr_is_ready(w, &w.levels[i_level], &item, &t.p_expr) {
                continue;
            }
            if i_loop == 1
                && !expr_covered_by_index(
                    &t.p_expr,
                    w.levels[i_level].i_tab_cur,
                    p_idx.as_ref().expect("index"),
                )
            {
                i_next = 2;
                continue;
            }
            if i_loop < 3 && t.wt_flags & TERM_VARSELECT != 0 {
                if i_next == 0 {
                    i_next = 3;
                }
                continue;
            }
            let mut skip_like_addr = 0;
            if t.wt_flags & TERM_LIKECOND != 0 {
                // The range search guarantees the LIKE for strings; only the
                // BLOB pass evaluates it.
                let x = w.levels[i_level].i_like_rep_cntr;
                if x > 0 {
                    let op = if x & 1 != 0 { OP_IfNot } else { OP_If };
                    skip_like_addr = p.v.add_op1(op, (x >> 1) as i32);
                }
            }
            let e = t.p_expr.clone();
            sqlite3_expr_if_false(p, &e, addr_cont, SQLITE_JUMPIFNULL)?;
            copy_subrtn_state(&e, &w.wc.a[k].p_expr);
            if skip_like_addr != 0 {
                p.v.jump_here(skip_like_addr);
            }
            w.wc.a[k].wt_flags |= TERM_CODED;
        }
        i_loop = i_next;
        if i_loop <= 0 {
            break;
        }
    }

    // Implied constraints based on transitivity.
    for k in 0..w.wc.n_base {
        let t = &w.wc.a[k];
        if t.wt_flags & (TERM_VIRTUAL | TERM_CODED) != 0 {
            continue;
        }
        if t.e_operator & (WO_EQ | WO_IS) == 0 {
            continue;
        }
        if t.e_operator & WO_EQUIV == 0 {
            continue;
        }
        if t.left_cursor != i_cur {
            continue;
        }
        if item.jointype & (JT_LEFT | JT_LTORJ | JT_RIGHT) != 0 {
            continue;
        }
        let left_col = t.left_column;
        let e_left = t.p_expr.p_left.clone();
        let Some(alt) = sqlite3_where_find_term(
            p,
            &w.wc,
            i_cur,
            left_col,
            not_ready,
            WO_EQ | WO_IN | WO_IS,
            None,
        )?
        else {
            continue;
        };
        let a = &w.wc.a[alt];
        if a.wt_flags & TERM_CODED != 0 {
            continue;
        }
        if a.p_expr.has(EP_Collate) {
            continue;
        }
        // `sEAlt` is a struct copy, so it keeps the term's EP_Subrtn.
        let mut s_e_alt = a.p_expr.clone();
        s_e_alt.p_left = e_left;
        sqlite3_expr_if_false(p, &s_e_alt, addr_cont, SQLITE_JUMPIFNULL)?;
        w.wc.a[alt].wt_flags |= TERM_CODED;
    }

    // RIGHT JOIN: record that the current row has been matched.
    if let Some(rj) = w.levels[i_level].p_rj.clone() {
        let (r, n_pk);
        if tab.has_rowid() {
            r = p.get_temp_range(2);
            let i_tab_cur = w.levels[i_level].i_tab_cur;
            sqlite3_expr_code_get_column_of_table(p, &tab, i_tab_cur, -1, r + 1)?;
            n_pk = 1;
        } else {
            let pk = tab.pk_index().expect("WITHOUT ROWID PRIMARY KEY").clone();
            n_pk = pk.n_key_col as i32;
            r = p.get_temp_range(n_pk + 1);
            for i_pk in 0..n_pk {
                let i_col = pk.ai_column[i_pk as usize] as i32;
                sqlite3_expr_code_get_column_of_table(p, &tab, i_cur, i_col, r + 1 + i_pk)?;
            }
        }
        let jmp1 = p.v.add_op4_int(OP_Found, rj.i_match, 0, r + 1, n_pk);
        p.v.comment(alloc::format!("match against {}", tab.name));
        p.v.add_op3(OP_MakeRecord, r + 1, n_pk, r);
        p.v.add_op4_int(OP_IdxInsert, rj.i_match, r, r + 1, n_pk);
        if rj.reg_bloom != 0 {
            p.v.add_op4_int(OP_FilterAdd, rj.reg_bloom, 0, r + 1, n_pk);
            p.v.change_p5(OPFLAG_USESEEKRESULT);
        }
        p.v.jump_here(jmp1);
        p.release_temp_range(r, n_pk + 1);
    }

    let has_rj = w.levels[i_level].p_rj.is_some();
    if w.levels[i_level].i_left_join != 0 {
        w.levels[i_level].addr_first = p.v.current_addr();
        p.v.add_op2(OP_Integer, 1, w.levels[i_level].i_left_join);
        p.v.comment("record LEFT JOIN hit");
    }
    if has_rj {
        // A subroutine for all interior loops of the RIGHT JOIN, also
        // invoked for the unmatched rows at the end.
        let reg_return = w.levels[i_level].p_rj.as_ref().expect("rj").reg_return;
        p.v.add_op2(OP_BeginSubrtn, 0, reg_return);
        let a = p.v.current_addr();
        w.levels[i_level].p_rj.as_mut().expect("rj").addr_subrtn = a;
        p.sq.within_rj_subrtn += 1;
    }
    if w.levels[i_level].i_left_join != 0 || has_rj {
        // code_outer_join_constraints:
        for k in 0..w.wc.n_base {
            let t = &w.wc.a[k];
            if t.wt_flags & (TERM_VIRTUAL | TERM_CODED) != 0 {
                continue;
            }
            if t.prereq_all & w.levels[i_level].not_ready != 0 {
                continue;
            }
            if item.jointype & JT_LTORJ != 0 {
                continue;
            }
            let e = t.p_expr.clone();
            sqlite3_expr_if_false(p, &e, addr_cont, SQLITE_JUMPIFNULL)?;
            copy_subrtn_state(&e, &w.wc.a[k].p_expr);
            w.wc.a[k].wt_flags |= TERM_CODED;
        }
    }
    Ok(w.levels[i_level].not_ready)
}

/// `sqlite3WhereRightJoinLoop`: the loop over the rows of the right
/// operand of a RIGHT JOIN that matched nothing, with every table to its
/// left set to NULL.
pub fn sqlite3_where_right_join_loop(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
) -> Result<()> {
    if p.sq.within_rj_subrtn >= 100 {
        // A historical limit (not configurable).
        let msg = String::from("too many RIGHT JOINs");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    let rj = w.levels[i_level].p_rj.clone().expect("right join");
    let i_from = w.levels[i_level].i_from as usize;
    let item = w.p_tab_list.a[i_from].clone();
    let tab = item.p_tab.clone().expect("table");
    super::where_::sqlite3_vdbe_explain(p, 1, alloc::format!("RIGHT-JOIN {}", tab.name));
    let mut m_all: Bitmask = 0;
    for lv in &w.levels[..i_level] {
        m_all |= lv.w_loop.mask_self;
        // A co-routine's result registers are its row: NULL them too.
        let right = &w.p_tab_list.a[lv.i_from as usize];
        if right.via_coroutine
            && let Some(sub) = right.p_select.as_deref()
        {
            let n = sub.p_e_list.n_expr();
            p.v.add_op3(
                OP_Null,
                0,
                right.subq_reg_result,
                right.subq_reg_result + n - 1,
            );
        }
        p.v.add_op1(OP_NullRow, lv.i_tab_cur);
        let i_idx_cur = lv.i_idx_cur;
        if i_idx_cur != 0 {
            p.v.add_op1(OP_NullRow, i_idx_cur);
        }
    }
    let mut p_sub_where: Option<Expr> = None;
    if item.jointype & JT_LTORJ == 0 {
        m_all |= w.levels[i_level].w_loop.mask_self;
        for t in &w.wc.a {
            if t.wt_flags & (TERM_VIRTUAL | TERM_SLICE) != 0 && t.e_operator != WO_ROWVAL {
                break;
            }
            if t.prereq_all & !m_all != 0 {
                continue;
            }
            if t.p_expr.has(EP_OuterON | EP_InnerON) {
                continue;
            }
            p_sub_where =
                crate::vm::codegen::from::sqlite3_expr_and(p_sub_where, Some(t.p_expr.clone()));
        }
    }
    if w.levels[i_level].i_idx_cur != 0 {
        p.v.add_op1(OP_NullRow, w.levels[i_level].i_idx_cur);
    }
    let mut from = w.p_tab_list.clone();
    from.a.clear();
    let mut it = item.clone();
    it.jointype = 0;
    from.a.push(it);
    p.sq.within_rj_subrtn += 1;
    // `if( pSubWInfo )`: a sub-WHERE that fails on an error recorded while
    // coding (`whereBeginError`) is skipped, and coding goes on.
    let sub = match sqlite3_where_begin(
        p,
        &from,
        p_sub_where.as_ref(),
        None,
        None,
        None,
        WHERE_RIGHT_JOIN,
        0,
    ) {
        Ok(sub) => sub,
        Err(Error::Error(_)) if p.select_abort && p.z_err_msg.is_some() => {
            p.select_abort = false;
            super::where_::sqlite3_vdbe_explain_pop(p);
            p.sq.within_rj_subrtn -= 1;
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    let i_cur = w.levels[i_level].i_tab_cur;
    p.n_mem += 1;
    let r = p.n_mem;
    let n_pk;
    let addr_cont = sub.i_continue;
    if tab.has_rowid() {
        sqlite3_expr_code_get_column_of_table(p, &tab, i_cur, -1, r)?;
        n_pk = 1;
    } else {
        let pk = tab.pk_index().expect("WITHOUT ROWID PRIMARY KEY").clone();
        n_pk = pk.n_key_col as i32;
        p.n_mem += n_pk - 1;
        for i_pk in 0..n_pk {
            let i_col = pk.ai_column[i_pk as usize] as i32;
            sqlite3_expr_code_get_column_of_table(p, &tab, i_cur, i_col, r + i_pk)?;
        }
    }
    if rj.reg_bloom != 0 {
        let a = p.v.current_addr() + 2;
        p.v.add_op4_int(OP_Filter, rj.reg_bloom, a, r, n_pk);
    }
    p.v.add_op4_int(OP_Found, rj.i_match, addr_cont, r, n_pk);
    let r2 = p.get_temp_reg();
    p.v.add_op3(OP_MakeRecord, r, n_pk, r2);
    p.v.add_op4_int(OP_IdxInsert, rj.i_match, r2, r, n_pk);
    p.release_temp_reg(r2);
    if rj.reg_bloom != 0 {
        p.v.add_op4_int(OP_FilterAdd, rj.reg_bloom, 0, r, n_pk);
        p.v.change_p5(OPFLAG_USESEEKRESULT);
    }
    p.v.add_op2(OP_Gosub, rj.reg_return, rj.addr_subrtn);
    sqlite3_where_end(p, sub)?;
    super::where_::sqlite3_vdbe_explain_pop(p);
    p.sq.within_rj_subrtn -= 1;
    Ok(())
}

/// Copy the `EP_Subrtn` state of the IN operators coded in `from` onto the
/// matching nodes of its structural twin `to` (which a C pointer to the
/// same node would have seen).
fn copy_subrtn_state(from: &Expr, to: &Expr) {
    if from.op != to.op {
        return;
    }
    if from.sub.done.get() && !to.sub.done.get() {
        to.sub.done.set(true);
        to.sub.reg_return.set(from.sub.reg_return.get());
        to.sub.i_addr.set(from.sub.i_addr.get());
        to.sub.i_table.set(from.sub.i_table.get());
    }
    if let (Some(a), Some(b)) = (&from.p_left, &to.p_left) {
        copy_subrtn_state(a, b);
    }
    if let (Some(a), Some(b)) = (&from.p_right, &to.p_right) {
        copy_subrtn_state(a, b);
    }
    if let (Some(a), Some(b)) = (&from.x_list, &to.x_list) {
        for (x, y) in a.a.iter().zip(b.a.iter()) {
            copy_subrtn_state(&x.p_expr, &y.p_expr);
        }
    }
}

/// The operands of the `TK_AND` tree `e`.
fn and_conjuncts<'a>(e: Option<&'a Expr>, out: &mut Vec<&'a Expr>) {
    let Some(e) = e else { return };
    if e.op == TK_AND {
        and_conjuncts(e.p_left.as_deref(), out);
        and_conjuncts(e.p_right.as_deref(), out);
    } else {
        out.push(e);
    }
}

/// The identity of a term's `pExpr` for `codeINTerm`: the virtual terms of
/// a vector IN (`u.x.iField > 0`) share their parent's expression.
pub(super) fn in_expr_key(wc: &WhereClause, r: TermRef) -> TermRef {
    let t = &wc.a[tix(wc, r)];
    if t.i_field > 0 && t.i_parent >= 0 {
        wc.a[t.i_parent as usize].uid
    } else {
        r
    }
}

/// `removeUnindexableInClauseTerms`: a copy of the vector IN `x` keeping
/// only the fields (`fields`, 0-based, in index order) that drive the loop.
fn remove_unindexable_in_clause_terms(p: &mut Parse, x: &Expr, fields: &[usize]) -> Expr {
    let mut new = x.clone();
    let mut first = true;
    let mut new_left: Option<Expr> = None;
    let mut sel = new.x_select.as_deref_mut();
    let mut clear_subrtn = false;
    while let Some(s) = sel {
        let orig_rhs = core::mem::take(&mut s.p_e_list);
        let n_orig = orig_rhs.a.len();
        let mut rhs = ExprList::default();
        let mut lhs: Vec<Expr> = Vec::new();
        let mut taken = alloc::vec![false; n_orig];
        for &f in fields {
            if f != rhs.a.len() {
                clear_subrtn = true;
            }
            if f >= n_orig || taken[f] {
                continue; // Duplicate PK column
            }
            taken[f] = true;
            let mut item = orig_rhs.a[f].clone();
            item.i_order_by_col = (f + 1) as u16;
            rhs.a.push(item);
            if first && let Some(l) = x.left().x_list.as_ref() {
                lhs.push(l.a[f].p_expr.clone());
            }
        }
        if rhs.a.len() < n_orig {
            clear_subrtn = true;
        }
        adjust_order_by_col(s.p_order_by.as_mut(), &rhs);
        adjust_order_by_col(s.p_group_by.as_mut(), &rhs);
        for it in &mut rhs.a {
            it.i_order_by_col = 0;
        }
        s.p_e_list = rhs;
        s.sel_id = crate::vm::codegen::subquery::next_sel_id(p);
        if first {
            new_left = Some(if lhs.len() == 1 {
                lhs.pop().expect("one field")
            } else {
                let mut v = x.left().clone();
                let mut list = ExprList::default();
                for e in lhs {
                    list.a.push(ExprListItem {
                        p_expr: e,
                        ..Default::default()
                    });
                }
                v.x_list = Some(list);
                v
            });
        }
        first = false;
        sel = s.p_prior.as_deref_mut();
    }
    if clear_subrtn {
        new.sub.done.set(false);
    }
    if let Some(l) = new_left {
        new.p_left = Some(Box::new(l));
    }
    new
}

/// `adjustOrderByCol`.
fn adjust_order_by_col(order_by: Option<&mut ExprList>, e_list: &ExprList) {
    let Some(ob) = order_by else { return };
    for it in &mut ob.a {
        let t = it.i_order_by_col;
        if t == 0 {
            continue;
        }
        it.i_order_by_col = e_list
            .a
            .iter()
            .position(|e| e.i_order_by_col == t)
            .map_or(0, |j| (j + 1) as u16);
    }
}
