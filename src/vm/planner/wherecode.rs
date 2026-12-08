//! wherecode.c: code generation for one level of the WHERE loop nest
//! (`sqlite3WhereCodeOneLoopStart`) and the `EXPLAIN QUERY PLAN` text.

use super::where_::{expr_covered_by_index, expr_is_table_constant, sqlite3_where_find_term, tix};
use super::*;
use crate::vm::codegen::build::{add_affinity_op, sqlite3_index_affinity_str};
use crate::vm::vdbe::SQLITE_STMTSTATUS_FULLSCAN_STEP;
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
    if let Some(a) = &item.z_alias {
        return a.clone();
    }
    match &item.z_database {
        Some(db) => alloc::format!("{db}.{}", item.z_name),
        None => item.z_name.clone(),
    }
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
        "{} {}",
        if is_search { "SEARCH" } else { "SCAN" },
        src_item_display(item)
    );
    if flags & (WHERE_IPK | WHERE_VIRTUALTABLE) == 0 {
        let idx = lp.p_index.as_ref().expect("index");
        let z_fmt = if flags & WHERE_PARTIALIDX != 0 {
            "AUTOMATIC PARTIAL COVERING INDEX".into()
        } else if flags & WHERE_AUTO_INDEX != 0 {
            "AUTOMATIC COVERING INDEX".into()
        } else if flags & (WHERE_IDX_ONLY | WHERE_EXPRIDX) != 0 {
            alloc::format!("COVERING INDEX {}", idx.name)
        } else {
            alloc::format!("INDEX {}", idx.name)
        };
        s.push_str(" USING ");
        s.push_str(&z_fmt);
        explain_index_range(&mut s, lp, tab);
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
    }
    if item.jointype & JT_LEFT != 0 {
        s.push_str(" LEFT-JOIN");
    }
    s
}

/// `sqlite3WhereExplainOneScan`: the OP_Explain is only emitted for
/// `EXPLAIN QUERY PLAN` (`pParse->explain==2`), which the VM does not
/// produce yet; plain EXPLAIN and normal execution get no opcode.
pub fn sqlite3_where_explain_one_scan(
    _p: &mut Parse,
    _w: &WhereInfo,
    _i_level: usize,
    _wctrl_flags: u16,
) {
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
    p.v.add_op4(OP_Explain, addr, 0, 0, P4::Dynamic(s.into_bytes()));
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

/// `codeEqualityTerm` (`==`, `IS`, `IS NULL`; IN is not ported).
fn code_equality_term(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
    k: usize,
    i_target: i32,
) -> Result<i32> {
    let x = &w.wc.a[k].p_expr;
    let i_reg = if x.op == TK_EQ || x.op == TK_IS {
        let r = x.p_right.clone();
        sqlite3_expr_code_target(p, r.as_deref(), i_target)?
    } else if x.op == TK_ISNULL {
        p.v.add_op2(OP_Null, 0, i_target);
        i_target
    } else {
        return Err(Error::Unsupported("vm: IN operator driving a loop"));
    };
    if w.levels[i_level].w_loop.ws_flags & WHERE_TRANSCONS == 0
        || w.wc.a[k].e_operator & WO_EQUIV == 0
    {
        disable_term(w, i_level, k);
    }
    Ok(i_reg)
}

/// `codeAllEqualityTerms`: returns `(regBase, zAff)`.
fn code_all_equality_terms(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
    n_extra_reg: i32,
) -> Result<(i32, Vec<u8>)> {
    let lp = w.levels[i_level].w_loop.clone();
    let n_eq = lp.n_eq as i32;
    if lp.n_skip > 0 {
        return Err(Error::Unsupported("vm: skip-scan"));
    }
    let idx = lp.p_index.clone().expect("index");
    let tab = w.p_tab_list.a[w.levels[i_level].i_from as usize]
        .p_tab
        .clone()
        .expect("table");
    let reg_base = p.n_mem + 1;
    p.n_mem += n_eq + n_extra_reg;
    let mut z_aff = sqlite3_index_affinity_str(&tab, &idx);
    for j in 0..n_eq as usize {
        let k = tix(&w.wc, lp.a_l_term[j]);
        let r1 = code_equality_term(p, w, i_level, k, reg_base + j as i32)?;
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
            let reg_rowid = code_equality_term(p, w, i_level, k, reg_rowid)?;
            p.v.add_op2(OP_MustBeInt, reg_rowid, addr_nxt);
            p.v.add_op4_int(OP_Filter, reg_filter, addr_nxt, reg_rowid, 1);
        } else {
            let n_eq = w.levels[i_level].w_loop.n_eq as i32;
            let (r1, z_aff) = code_all_equality_terms(p, w, i_level, 0)?;
            code_apply_affinity(p, r1, n_eq, &z_aff);
            p.v.add_op4_int(OP_Filter, reg_filter, addr_nxt, r1, n_eq);
        }
        w.levels[i_level].reg_filter = 0;
        w.levels[i_level].addr_brk = saved_addr_brk;
    }
    Ok(())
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
    if lp.ws_flags & (WHERE_COLUMN_IN | WHERE_MULTI_OR | WHERE_SKIPSCAN) != 0 {
        return Err(Error::Unsupported(
            "vm: IN / multi-index OR / skip-scan loops",
        ));
    }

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
    if lp.ws_flags & WHERE_IPK != 0 && lp.ws_flags & (WHERE_COLUMN_IN | WHERE_COLUMN_EQ) != 0 {
        // Case 2: rowid == EXPR.
        let k = tix(&w.wc, lp.a_l_term[0]);
        p.n_mem += 1;
        let i_release_reg = p.n_mem;
        let i_rowid_reg = code_equality_term(p, w, i_level, k, i_release_reg)?;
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
            if sqlite3_expr_is_vector(x.right()) {
                return Err(Error::Unsupported("vm: vector rowid range"));
            }
            let mut r_temp = 0;
            let r1 = sqlite3_expr_code_temp(p, x.right(), &mut r_temp)?;
            disable_term(w, i_level, ks);
            let op = A_MOVE_OP[(x.op - TK_GT) as usize];
            p.v.add_op3(op, i_cur, addr_brk, r1);
            p.v.comment("pk");
            p.release_temp_reg(r_temp);
        } else {
            let op = if b_rev { OP_Last } else { OP_Rewind };
            p.v.add_op2(op, i_cur, w.levels[i_level].addr_halt);
        }
        if let Some(ke) = p_end {
            let x = w.wc.a[ke].p_expr.clone();
            if sqlite3_expr_is_vector(x.right()) {
                return Err(Error::Unsupported("vm: vector rowid range"));
            }
            p.n_mem += 1;
            mem_end_value = p.n_mem;
            sqlite3_expr_code(p, x.right(), mem_end_value)?;
            test_op = match (x.op == TK_LT || x.op == TK_GT, b_rev) {
                (true, false) => OP_Ge,
                (true, true) => OP_Le,
                (false, false) => OP_Gt,
                (false, true) => OP_Lt,
            };
            disable_term(w, i_level, ke);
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
                return Err(Error::Unsupported("vm: LIKE optimization"));
            }
            if p_range_start.is_none() {
                let jc = idx.ai_column[n_eq as usize];
                if (jc >= 0 && tab.a_col[jc as usize].not_null == 0) || jc == XN_EXPR {
                    b_seek_past_null = true;
                }
            }
        }
        if lp.ws_flags & WHERE_BIGNULL_SORT != 0 {
            return Err(Error::Unsupported("vm: NULLS FIRST/LAST scans"));
        }
        if (n_eq as u16) < idx.n_column && b_rev == (idx.a_sort_order[n_eq as usize] == 0) {
            core::mem::swap(&mut p_range_end, &mut p_range_start);
            core::mem::swap(&mut b_seek_past_null, &mut b_stop_at_null);
            core::mem::swap(&mut n_btm, &mut n_top);
        }
        let (reg_base, mut z_start_aff) = code_all_equality_terms(p, w, i_level, n_extra_reg)?;
        let mut z_end_aff: Option<Vec<u8>> = None;
        if n_top != 0 {
            z_end_aff = Some(z_start_aff[n_eq as usize..].to_vec());
        }
        let addr_nxt = w.levels[i_level].addr_nxt;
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
            if sqlite3_expr_is_vector(&right) {
                return Err(Error::Unsupported("vm: vector index range"));
            }
            sqlite3_expr_code(p, &right, reg_base + n_eq)?;
            if w.wc.a[k].wt_flags & TERM_VNULL == 0 && sqlite3_expr_can_be_null(&right) {
                p.v.add_op2(OP_IsNull, reg_base + n_eq, addr_nxt);
            }
            update_range_affinity(&right, &mut z_start_aff[n_eq as usize]);
            n_constraint += n_btm;
            disable_term(w, i_level, k);
            b_seek_past_null = false;
        } else if b_seek_past_null {
            start_eq = false;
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
        let reg_filter = w.levels[i_level].reg_filter;
        if reg_filter != 0 {
            p.v.add_op4_int(OP_Filter, reg_filter, addr_miss, reg_base, n_eq);
            filter_pull_down(p, w, i_level, addr_nxt, not_ready)?;
        }
        let op = A_START_OP
            [((start_constraints as usize) << 2) + ((start_eq as usize) << 1) + b_rev as usize];
        p.v.add_op4_int(op, i_idx_cur, addr_miss, reg_base, n_constraint);

        n_constraint = n_eq;
        if let Some(k) = p_range_end {
            let right = w.wc.a[k].p_expr.right().clone();
            if sqlite3_expr_is_vector(&right) {
                return Err(Error::Unsupported("vm: vector index range"));
            }
            sqlite3_expr_code(p, &right, reg_base + n_eq)?;
            if w.wc.a[k].wt_flags & TERM_VNULL == 0 && sqlite3_expr_can_be_null(&right) {
                p.v.add_op2(OP_IsNull, reg_base + n_eq, addr_nxt);
            }
            if let Some(za) = &mut z_end_aff {
                update_range_affinity(&right, &mut za[0]);
                let za = za.clone();
                code_apply_affinity(p, reg_base + n_eq, n_top, &za);
            }
            n_constraint += n_top;
            disable_term(w, i_level, k);
        } else if b_stop_at_null {
            p.v.add_op2(OP_Null, 0, reg_base + n_eq);
            end_eq = false;
            n_constraint += 1;
        }
        w.levels[i_level].p2 = p.v.current_addr();
        if n_constraint != 0 {
            let op = A_END_OP[(b_rev as usize) * 2 + end_eq as usize];
            p.v.add_op4_int(op, i_idx_cur, addr_nxt, reg_base, n_constraint);
        }
        let omit_table = lp.ws_flags & WHERE_IDX_ONLY != 0
            && w.wctrl_flags & (WHERE_OR_SUBCLAUSE | WHERE_RIGHT_JOIN) == 0;
        if !omit_table {
            // codeDeferredSeek
            w.b_deferred_seek = true;
            p.v.add_op3(OP_DeferredSeek, i_idx_cur, 0, i_cur);
            if w.wctrl_flags & (WHERE_OR_SUBCLAUSE | WHERE_RIGHT_JOIN) != 0 && p.write_mask == 0 {
                return Err(Error::Unsupported("vm: deferred seek column map"));
            }
        }
        let n_in = w.levels[i_level].a_in_loop.len();
        let one_row = n_in > 0 && where_loop_is_one_row(w, &lp);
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
            if t.wt_flags & TERM_LIKECOND != 0 {
                return Err(Error::Unsupported("vm: LIKE optimization"));
            }
            let e = t.p_expr.clone();
            sqlite3_expr_if_false(p, &e, addr_cont, SQLITE_JUMPIFNULL)?;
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
        if a.e_operator & WO_IN != 0 && a.p_expr.x_select.is_some() {
            return Err(Error::Unsupported("vm: transitive IN (SELECT)"));
        }
        let mut s_e_alt = a.p_expr.clone();
        s_e_alt.p_left = e_left;
        sqlite3_expr_if_false(p, &s_e_alt, addr_cont, SQLITE_JUMPIFNULL)?;
        w.wc.a[alt].wt_flags |= TERM_CODED;
    }

    if w.levels[i_level].i_left_join != 0 {
        w.levels[i_level].addr_first = p.v.current_addr();
        p.v.add_op2(OP_Integer, 1, w.levels[i_level].i_left_join);
        p.v.comment("record LEFT JOIN hit");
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
            w.wc.a[k].wt_flags |= TERM_CODED;
        }
    }
    Ok(w.levels[i_level].not_ready)
}
