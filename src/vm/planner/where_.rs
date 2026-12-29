//! where.c: the `WhereLoop` builder and cost model, the N-way join solver,
//! and the automatic-index constructor.

use super::whereexpr::{sqlite3_where_expr_list_usage, sqlite3_where_expr_usage};
use super::*;
use crate::vm::codegen::delete::sqlite3_generate_index_key;
use alloc::string::String;
use alloc::vec;

/// `SQLITE_QUERY_PLANNER_LIMIT`.
const SQLITE_QUERY_PLANNER_LIMIT: u32 = 20000;
/// `SQLITE_QUERY_PLANNER_LIMIT_INCR`.
const SQLITE_QUERY_PLANNER_LIMIT_INCR: u32 = 1000;

/// `sqlite3LogEstAdd`.
pub fn sqlite3_log_est_add(a: LogEst, b: LogEst) -> LogEst {
    const X: [u8; 32] = [
        10, 10, 9, 9, 8, 8, 7, 7, 7, 6, 6, 6, 5, 5, 5, 4, 4, 4, 4, 3, 3, 3, 3, 3, 3, 2, 2, 2, 2, 2,
        2, 2,
    ];
    let (hi, lo) = if a >= b { (a, b) } else { (b, a) };
    if hi > lo + 49 {
        hi
    } else if hi > lo + 31 {
        hi + 1
    } else {
        hi + X[(hi - lo) as usize] as LogEst
    }
}

/// `estLog`.
pub fn est_log(n: LogEst) -> LogEst {
    if n <= 10 {
        0
    } else {
        sqlite3_log_est(n as u64) - 33
    }
}

/// `SQLITE_StmtScanStatus` (`db->flags`): `sqlite3_stmt_scanstatus()`
/// counters are compiled in (`SQLITE_DBCONFIG_STMT_SCANSTATUS`).
pub const SQLITE_StmtScanStatus: u32 = 0x0000_0400;

/// `IS_STMT_SCANSTATUS(db)`.
pub fn is_stmt_scanstatus(p: &Parse) -> bool {
    p.trig.db_flags & SQLITE_StmtScanStatus != 0
}

/// `sqlite3VdbeExplain`: an `OP_Explain` (for `EXPLAIN QUERY PLAN`,
/// `pParse->explain==2`, or when the scan status is compiled in). Returns
/// its address, or 0.
pub fn sqlite3_vdbe_explain(p: &mut Parse, b_push: u8, z: String) -> i32 {
    if p.explain != 2 && !is_stmt_scanstatus(p) {
        return 0;
    }
    let i_this = p.v.current_addr();
    let addr = p.v.add_op4(
        OP_Explain,
        i_this,
        p.addr_explain,
        0,
        P4::Dynamic(z.into_bytes()),
    );
    if b_push != 0 {
        p.addr_explain = i_this;
    }
    sqlite3_vdbe_scan_status(p, i_this, -1, -1, 0, None);
    addr
}

/// `sqlite3VdbeScanStatus`: a new `aScan[]` entry.
pub fn sqlite3_vdbe_scan_status(
    p: &mut Parse,
    addr_explain: i32,
    addr_loop: i32,
    addr_visit: i32,
    n_est: LogEst,
    z_name: Option<String>,
) {
    if is_stmt_scanstatus(p) {
        p.v.a_scan.push(crate::vm::vdbe::scanstatus::ScanStatus {
            addr_explain,
            addr_loop,
            addr_visit,
            n_est,
            z_name,
            ..Default::default()
        });
    }
}

/// The last `aScan[]` entry of the `OP_Explain` at `addr_explain`.
fn scan_entry(
    p: &mut Parse,
    addr_explain: i32,
) -> Option<&mut crate::vm::vdbe::scanstatus::ScanStatus> {
    if !is_stmt_scanstatus(p) {
        return None;
    }
    p.v.a_scan
        .iter_mut()
        .rev()
        .find(|s| s.addr_explain == addr_explain)
}

/// `sqlite3VdbeScanStatusRange`: instructions `addr_start..=addr_end`
/// (`addr_end < 0`: up to the last one coded) count towards the cycles
/// of the entry of `addr_explain`.
pub fn sqlite3_vdbe_scan_status_range(
    p: &mut Parse,
    addr_explain: i32,
    addr_start: i32,
    addr_end: i32,
) {
    let end = if addr_end < 0 {
        p.v.current_addr() - 1
    } else {
        addr_end
    };
    if let Some(s) = scan_entry(p, addr_explain) {
        for pair in s.a_addr_range.chunks_mut(2) {
            if pair[0] == 0 {
                pair[0] = addr_start;
                pair[1] = end;
                break;
            }
        }
    }
}

/// `sqlite3VdbeScanStatusCounters`.
pub fn sqlite3_vdbe_scan_status_counters(
    p: &mut Parse,
    addr_explain: i32,
    addr_loop: i32,
    addr_visit: i32,
) {
    if let Some(s) = scan_entry(p, addr_explain) {
        if addr_loop > 0 {
            s.addr_loop = addr_loop;
        }
        if addr_visit > 0 {
            s.addr_visit = addr_visit;
        }
    }
}

/// `sqlite3VdbeExplainParent`.
pub fn sqlite3_vdbe_explain_parent(p: &mut Parse) -> i32 {
    if p.addr_explain == 0 {
        return 0;
    }
    let a = p.addr_explain;
    p.v.get_op(a).p2
}

/// `sqlite3VdbeExplainPop`.
pub fn sqlite3_vdbe_explain_pop(p: &mut Parse) {
    p.addr_explain = sqlite3_vdbe_explain_parent(p);
}

/// `sqlite3ExprIsInteger` (no bound-parameter lookup).
fn expr_is_integer(mut e: &Expr) -> Option<i32> {
    let mut sign = 1i64;
    loop {
        if e.has(EP_IntValue) {
            return Some((e.i_value * sign) as i32);
        }
        if e.op == TK_UPLUS {
            e = e.left();
            continue;
        }
        if e.op == TK_UMINUS {
            sign = -sign;
            e = e.left();
            continue;
        }
        return None;
    }
}

/// `sqlite3ExprIsTableConstant` (`bAllowSubq == 0`): `e` reads no column
/// other than those of cursor `i_cur`.
pub fn expr_is_table_constant(e: &Expr, i_cur: i32) -> bool {
    match e.op {
        TK_ID | TK_COLUMN | TK_AGG_FUNCTION | TK_AGG_COLUMN => {
            if !(e.has(EP_FixedCol) || (e.op == TK_COLUMN && e.i_table == i_cur)) {
                return false;
            }
        }
        TK_IF_NULL_ROW | TK_REGISTER | TK_RAISE => return false,
        TK_FUNCTION => {
            if !e.has(EP_ConstFunc) || e.has(EP_WinFunc) {
                return false;
            }
        }
        TK_SELECT | TK_EXISTS => return false,
        _ => {}
    }
    if e.x_select.is_some() {
        return false;
    }
    e.p_left
        .as_deref()
        .is_none_or(|l| expr_is_table_constant(l, i_cur))
        && e.p_right
            .as_deref()
            .is_none_or(|r| expr_is_table_constant(r, i_cur))
        && e.x_list.as_ref().is_none_or(|l| {
            l.a.iter()
                .all(|it| expr_is_table_constant(&it.p_expr, i_cur))
        })
}

/// `sqlite3ExprIsSingleTableConstraint` (`bAllowSubq == 0`).
pub fn expr_is_single_table_constraint(e: &Expr, src: &SrcList, i_src: usize) -> bool {
    let item = &src.a[i_src];
    if item.jointype & JT_LTORJ != 0 {
        return false;
    }
    if item.jointype & JT_LEFT != 0 {
        if !e.has(EP_OuterON) || e.w_i_join != item.i_cursor {
            return false;
        }
    } else if e.has(EP_OuterON) {
        return false;
    }
    if e.has(EP_OuterON | EP_InnerON) && src.a[0].jointype & JT_LTORJ != 0 {
        for jj in &src.a[..i_src] {
            if e.w_i_join == jj.i_cursor {
                if jj.jointype & JT_LTORJ != 0 {
                    return false;
                }
                break;
            }
        }
    }
    expr_is_table_constant(e, item.i_cursor)
}

/// The index of term `r` in `wc` (terms of the main clause have
/// `uid == index` unless OR sub-clauses allocated ids in between).
pub fn tix(wc: &WhereClause, r: TermRef) -> usize {
    let i = r as usize;
    if i < wc.a.len() && wc.a[i].uid == r {
        return i;
    }
    wc.a.iter().position(|t| t.uid == r).expect("term")
}

/// `struct WhereScan`: iterates the terms of a clause that constrain one
/// column, following `WO_EQUIV` equivalence classes.
///
/// A scan runs over a *clause chain*: `chain[0]` is `pWC` and each next
/// element its `pOuter` (the OR / AND sub-clauses of the multi-index OR
/// optimization see the terms of their enclosing clauses). Matches are
/// `(clause, term)` index pairs into the chain.
pub struct WhereScan {
    ci: usize,
    k: usize,
    i_equiv: usize,
    n_equiv: usize,
    ai_cur: [i32; 11],
    ai_column: [i32; 11],
    idxaff: u8,
    z_coll_name: Option<String>,
    op_mask: u16,
    /// `pIdxExpr`: the key expression of an expression-index column.
    p_idx_expr: Option<Expr>,
}

/// `whereRightSubexprIsColumn`.
fn where_right_subexpr_is_column(e: &Expr) -> Option<&Expr> {
    e.p_right
        .as_deref()
        .map(sqlite3_expr_skip_collate_and_likely)
        .filter(|x| x.op == TK_COLUMN && !x.has(EP_FixedCol))
}

/// `whereVectorTermCollSeq`.
fn where_vector_term_coll_seq(p: &Parse, x: &Expr) -> Result<Option<CollSeq>> {
    if x.op == TK_IN {
        return sqlite3_expr_compare_coll_seq(p, x);
    }
    let mut l = sqlite3_vector_field_coll_expr(x.left(), 0);
    let mut r = sqlite3_vector_field_coll_expr(x.right(), 0);
    if x.has(EP_Commuted) {
        core::mem::swap(&mut l, &mut r);
    }
    sqlite3_binary_compare_coll_seq(p, l, Some(r))
}

/// `indexInAffinityOk`: the collating-sequence name of an IN term that is
/// compatible with an index column of affinity `idxaff`.
fn index_in_affinity_ok(p: &Parse, t: &WhereTerm, idxaff: u8) -> Result<Option<String>> {
    let x = &t.p_expr;
    let tmp;
    let x = if let Some(sel) = &x.x_select {
        let mut i_field = 0;
        let left = if sqlite3_expr_is_vector(x.left()) {
            i_field = (t.i_field - 1) as usize;
            x.left().x_list.as_ref().expect("vector").a[i_field]
                .p_expr
                .clone()
        } else {
            x.left().clone()
        };
        tmp = Expr {
            op: TK_EQ,
            p_left: Some(Box::new(left)),
            p_right: Some(Box::new(sel.p_e_list.a[i_field].p_expr.clone())),
            ..Expr::default()
        };
        &tmp
    } else {
        x
    };
    if sqlite3_index_affinity_ok(x, idxaff) {
        let c = sqlite3_expr_compare_coll_seq(p, x)?;
        return Ok(Some(c.map_or_else(|| String::from("BINARY"), |c| c.name)));
    }
    Ok(None)
}

impl WhereScan {
    /// `whereScanInit` over a single clause: returns the scanner and its
    /// first match (a term index of `wc`).
    pub fn init(
        p: &Parse,
        wc: &WhereClause,
        i_cur: i32,
        i_column: i32,
        op_mask: u16,
        idx: Option<(&Index, &Table)>,
    ) -> Result<(WhereScan, Option<usize>)> {
        let (s, m) = Self::init_chain(p, &[wc], i_cur, i_column, op_mask, idx)?;
        Ok((s, m.map(|(_, k)| k)))
    }

    /// `whereScanInit` over a clause chain.
    pub fn init_chain(
        p: &Parse,
        chain: &[&WhereClause],
        i_cur: i32,
        mut i_column: i32,
        op_mask: u16,
        idx: Option<(&Index, &Table)>,
    ) -> Result<(WhereScan, Option<(usize, usize)>)> {
        let mut s = WhereScan {
            ci: 0,
            k: 0,
            i_equiv: 1,
            n_equiv: 1,
            ai_cur: [0; 11],
            ai_column: [0; 11],
            idxaff: 0,
            z_coll_name: None,
            op_mask,
            p_idx_expr: None,
        };
        s.ai_cur[0] = i_cur;
        if let Some((ix, tab)) = idx {
            let j = i_column as usize;
            i_column = ix.ai_column[j] as i32;
            if i_column == tab.i_pkey as i32 {
                i_column = XN_ROWID as i32;
            } else if i_column >= 0 {
                s.idxaff = tab.a_col[i_column as usize].affinity;
                s.z_coll_name = Some(ix.coll_name(j).into());
            } else if i_column == XN_EXPR as i32 {
                // whereScanInitIndexExpr
                let Some(e) = index_col_expr(p, ix, j) else {
                    return Ok((s, None));
                };
                s.idxaff = sqlite3_expr_affinity(&e);
                s.p_idx_expr = Some(e);
                s.z_coll_name = Some(ix.coll_name(j).into());
                s.ai_column[0] = XN_EXPR as i32;
                let first = s.next_chain(p, chain)?;
                return Ok((s, first));
            }
        } else if i_column == XN_EXPR as i32 {
            return Ok((s, None));
        }
        s.ai_column[0] = i_column;
        let first = s.next_chain(p, chain)?;
        Ok((s, first))
    }

    /// The `iEquiv` of the last match.
    pub fn i_equiv(&self) -> usize {
        self.i_equiv
    }

    /// `whereScanNext` over a single clause.
    pub fn next(&mut self, p: &Parse, wc: &WhereClause) -> Result<Option<usize>> {
        Ok(self.next_chain(p, &[wc])?.map(|(_, k)| k))
    }

    /// `whereScanNext` over a clause chain.
    pub fn next_chain(
        &mut self,
        p: &Parse,
        chain: &[&WhereClause],
    ) -> Result<Option<(usize, usize)>> {
        let mut k = self.k;
        let mut ci = self.ci;
        loop {
            let i_column = self.ai_column[self.i_equiv - 1];
            let i_cur = self.ai_cur[self.i_equiv - 1];
            loop {
                let wc = chain[ci];
                while k < wc.a.len() {
                    let t = &wc.a[k];
                    if t.left_cursor == i_cur
                        && t.left_column == i_column
                        && (i_column != XN_EXPR as i32
                            || sqlite3_expr_compare_skip(
                                t.p_expr.p_left.as_deref(),
                                self.p_idx_expr.as_ref(),
                                i_cur,
                            ) == 0)
                        && (self.i_equiv <= 1 || !t.p_expr.has(EP_OuterON))
                    {
                        if t.e_operator & WO_EQUIV != 0
                            && self.n_equiv < self.ai_cur.len()
                            && let Some(x) = where_right_subexpr_is_column(&t.p_expr)
                            && self.equiv_coll_ok(p, t)?
                        {
                            let n = self.n_equiv;
                            if !(0..n).any(|j| {
                                self.ai_cur[j] == x.i_table
                                    && self.ai_column[j] == x.i_column as i32
                            }) {
                                self.ai_cur[n] = x.i_table;
                                self.ai_column[n] = x.i_column as i32;
                                self.n_equiv += 1;
                            }
                        }
                        if t.e_operator & self.op_mask != 0 {
                            let mut ok = true;
                            if let Some(zc) = &self.z_coll_name
                                && t.e_operator & WO_ISNULL == 0
                            {
                                let x = &t.p_expr;
                                let name = if t.e_operator & WO_IN != 0 {
                                    index_in_affinity_ok(p, t, self.idxaff)?
                                } else if !sqlite3_index_affinity_ok(x, self.idxaff) {
                                    None
                                } else {
                                    let c = if x.left().op == TK_VECTOR {
                                        where_vector_term_coll_seq(p, x)?
                                    } else {
                                        sqlite3_expr_compare_coll_seq(p, x)?
                                    };
                                    Some(c.map_or_else(|| String::from("BINARY"), |c| c.name))
                                };
                                if !name.is_some_and(|n| n.eq_ignore_ascii_case(zc)) {
                                    ok = false;
                                }
                            }
                            if ok
                                && t.e_operator & (WO_EQ | WO_IS) != 0
                                && let Some(x) = &t.p_expr.p_right
                                && x.op == TK_COLUMN
                                && x.i_table == self.ai_cur[0]
                                && x.i_column as i32 == self.ai_column[0]
                            {
                                ok = false;
                            }
                            if ok {
                                self.ci = ci;
                                self.k = k + 1;
                                return Ok(Some((ci, k)));
                            }
                        }
                    }
                    k += 1;
                }
                ci += 1;
                k = 0;
                if ci >= chain.len() {
                    break;
                }
            }
            if self.i_equiv >= self.n_equiv {
                break;
            }
            ci = 0;
            k = 0;
            self.i_equiv += 1;
        }
        self.ci = ci.min(chain.len() - 1);
        self.k = chain[self.ci].a.len();
        Ok(None)
    }

    /// `whereScanEquivCollOk`.
    fn equiv_coll_ok(&self, p: &Parse, t: &WhereTerm) -> Result<bool> {
        let c = sqlite3_expr_compare_coll_seq(p, &t.p_expr)?;
        let name = c.as_ref().map_or("BINARY", |c| c.name.as_str());
        if name.eq_ignore_ascii_case("BINARY") {
            return Ok(true);
        }
        Ok(match &self.z_coll_name {
            None => false,
            Some(z) => name.eq_ignore_ascii_case(z),
        })
    }
}

/// The key expression of column `j` of an expression index
/// (`pIdx->aColExpr->a[j].pExpr`), resolved against the index's table.
pub fn index_col_expr(p: &Parse, ix: &Index, j: usize) -> Option<Expr> {
    index_exprs(p, ix).and_then(|x| x.a_col_expr.get(j).cloned().flatten())
}

/// `sqlite3ExprCompareSkip`.
pub fn sqlite3_expr_compare_skip(a: Option<&Expr>, b: Option<&Expr>, i_tab: i32) -> i32 {
    sqlite3_expr_compare(
        a.map(sqlite3_expr_skip_collate),
        b.map(sqlite3_expr_skip_collate),
        i_tab,
    )
}

/// `sqlite3WhereFindTerm`.
pub fn sqlite3_where_find_term(
    p: &Parse,
    wc: &WhereClause,
    i_cur: i32,
    i_column: i32,
    not_ready: Bitmask,
    op: u16,
    idx: Option<(&Index, &Table)>,
) -> Result<Option<usize>> {
    let mut result = None;
    let (mut scan, mut cur) = WhereScan::init(p, wc, i_cur, i_column, op, idx)?;
    let op = op & (WO_EQ | WO_IS);
    while let Some(k) = cur {
        let t = &wc.a[k];
        if t.prereq_right & not_ready == 0 {
            if t.prereq_right == 0 && t.e_operator & op != 0 {
                return Ok(Some(k));
            }
            if result.is_none() {
                result = Some(k);
            }
        }
        cur = scan.next(p, wc)?;
    }
    Ok(result)
}

/// `findIndexCol`.
fn find_index_col(
    p: &Parse,
    list: &ExprList,
    i_base: i32,
    idx: &Index,
    i_col: usize,
) -> Result<bool> {
    let z_coll = idx.coll_name(i_col);
    for it in &list.a {
        let e = sqlite3_expr_skip_collate_and_likely(&it.p_expr);
        if (e.op == TK_COLUMN || e.op == TK_AGG_COLUMN)
            && e.i_column == idx.ai_column[i_col]
            && e.i_table == i_base
        {
            let c = sqlite3_expr_coll_seq(p, &it.p_expr)?;
            let name = c.as_ref().map_or("BINARY", |c| c.name.as_str());
            if name.eq_ignore_ascii_case(z_coll) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `pIdx->aiRowLogEst[i]`: the entries past `nKeyCol` are zero.
fn row_log_est(idx: &Index, i: usize) -> LogEst {
    idx.ai_row_log_est.get(i).copied().unwrap_or(0)
}

/// `indexColumnNotNull`.
fn index_column_not_null(tab: &Table, idx: &Index, i_col: usize) -> bool {
    let j = idx.ai_column[i_col];
    if j >= 0 {
        tab.a_col[j as usize].not_null != 0
    } else {
        j == -1
    }
}

/// `isDistinctRedundant`.
pub fn is_distinct_redundant(p: &Parse, w: &WhereInfo, distinct: &ExprList) -> Result<bool> {
    if w.p_tab_list.a.len() != 1 {
        return Ok(false);
    }
    let i_base = w.p_tab_list.a[0].i_cursor;
    let tab = w.p_tab_list.a[0].p_tab.clone().expect("table");
    for it in &distinct.a {
        let e = sqlite3_expr_skip_collate_and_likely(&it.p_expr);
        if e.op != TK_COLUMN && e.op != TK_AGG_COLUMN {
            continue;
        }
        if e.i_table == i_base && e.i_column < 0 {
            return Ok(true);
        }
    }
    for ix in &tab.p_index {
        if !ix.is_unique() || ix.p_part_idx_where.is_some() {
            continue;
        }
        let mut i = 0;
        while i < ix.n_key_col as usize {
            if sqlite3_where_find_term(p, &w.wc, i_base, i as i32, !0, WO_EQ, Some((ix, &tab)))?
                .is_none()
            {
                if !find_index_col(p, distinct, i_base, ix, i)? {
                    break;
                }
                if !index_column_not_null(&tab, ix, i) {
                    break;
                }
            }
            i += 1;
        }
        if i == ix.n_key_col as usize {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `constraintCompatibleWithOuterJoin`.
fn constraint_compatible_with_outer_join(t: &WhereTerm, item: &SrcItem) -> bool {
    let e = &t.p_expr;
    if !e.has(EP_OuterON | EP_InnerON) || e.w_i_join != item.i_cursor {
        return false;
    }
    !(item.jointype & (JT_LEFT | JT_RIGHT) != 0 && e.has(EP_InnerON))
}

/// `columnIsGoodIndexCandidate`.
fn column_is_good_index_candidate(tab: &Table, i_col: i32) -> bool {
    for ix in &tab.p_index {
        for j in 0..ix.n_key_col as usize {
            if ix.ai_column[j] as i32 == i_col {
                if j == 0 {
                    return false;
                }
                if ix.has_stat1 && ix.ai_row_log_est[j + 1] > 20 {
                    return false;
                }
                break;
            }
        }
    }
    true
}

/// `termCanDriveIndex`.
fn term_can_drive_index(t: &WhereTerm, item: &SrcItem, not_ready: Bitmask) -> bool {
    if t.left_cursor != item.i_cursor {
        return false;
    }
    if t.e_operator & (WO_EQ | WO_IS) == 0 {
        return false;
    }
    if item.jointype & (JT_LEFT | JT_LTORJ | JT_RIGHT) != 0
        && !constraint_compatible_with_outer_join(t, item)
    {
        return false;
    }
    if t.prereq_right & not_ready != 0 {
        return false;
    }
    let left_col = t.left_column;
    if left_col < 0 {
        return false;
    }
    let tab = item.p_tab.as_ref().expect("table");
    let aff = tab.a_col[left_col as usize].affinity;
    if !sqlite3_index_affinity_ok(&t.p_expr, aff) {
        return false;
    }
    column_is_good_index_candidate(tab, left_col)
}

/// The pseudo-index `sPk` of `whereLoopAddBtree` for a rowid table.
fn ipk_index(tab: &Table) -> Index {
    Index {
        name: String::new(),
        table_name: tab.name.clone(),
        tnum: tab.tnum,
        ai_column: vec![-1],
        az_coll: vec![None],
        a_sort_order: vec![0],
        ai_row_log_est: vec![tab.n_row_log_est, 0],
        n_key_col: 1,
        n_column: 1,
        on_error: OE_REPLACE,
        idx_type: SQLITE_IDXTYPE_IPK,
        uniq_not_null: false,
        is_covering: false,
        sz_idx_row: 3,
        p_part_idx_where: None,
        b_has_expr: false,
        a_col_expr: Vec::new(),
        has_stat1: false,
        col_not_idxed: 0,
        b_unordered: false,
        no_skip_scan: false,
        b_no_query: core::cell::Cell::new(false),
    }
}

/// `sqlite3ExprCoveredByIndex`. The walker has no select callback: a
/// subquery is not looked into (only the operands around it are).
pub fn expr_covered_by_index(e: &Expr, i_cur: i32, idx: &Index) -> bool {
    if e.op == TK_COLUMN && e.i_table == i_cur && idx.table_column_to_index(e.i_column) < 0 {
        return false;
    }
    if e.has(EP_TokenOnly | EP_Leaf) {
        return true;
    }
    e.p_left
        .as_deref()
        .is_none_or(|l| expr_covered_by_index(l, i_cur, idx))
        && e.p_right
            .as_deref()
            .is_none_or(|r| expr_covered_by_index(r, i_cur, idx))
        && e.x_list.as_ref().is_none_or(|l| {
            l.a.iter()
                .all(|it| expr_covered_by_index(&it.p_expr, i_cur, idx))
        })
}

/// `whereLoopCheaperProperSubset`.
fn where_loop_cheaper_proper_subset(x: &WhereLoop, y: &WhereLoop) -> bool {
    if x.r_run > y.r_run && x.n_out > y.n_out {
        return false;
    }
    let same_idx = match (&x.p_index, &y.p_index) {
        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    };
    if x.n_eq < y.n_eq && same_idx && x.n_skip == 0 && y.n_skip == 0 {
        return true;
    }
    if x.a_l_term.len() as i32 - x.n_skip as i32 >= y.a_l_term.len() as i32 - y.n_skip as i32 {
        return false;
    }
    if y.n_skip > x.n_skip {
        return false;
    }
    for &t in x.a_l_term.iter().rev() {
        if t == TERM_NONE {
            continue;
        }
        if !y.a_l_term.contains(&t) {
            return false;
        }
    }
    !(x.ws_flags & WHERE_IDX_ONLY != 0 && y.ws_flags & WHERE_IDX_ONLY == 0)
}

/// `whereLoopAdjustCost`.
fn where_loop_adjust_cost(loops: &[WhereLoop], t: &mut WhereLoop) {
    if t.ws_flags & WHERE_INDEXED == 0 {
        return;
    }
    for pl in loops {
        if pl.i_tab != t.i_tab {
            continue;
        }
        if pl.ws_flags & WHERE_INDEXED == 0 {
            continue;
        }
        if where_loop_cheaper_proper_subset(pl, t) {
            t.r_run = pl.r_run.min(t.r_run);
            t.n_out = (pl.n_out - 1).min(t.n_out);
        } else if where_loop_cheaper_proper_subset(t, pl) {
            t.r_run = pl.r_run.max(t.r_run);
            t.n_out = (pl.n_out + 1).max(t.n_out);
        }
    }
}

/// `whereLoopFindLesser`: `None` to discard `t`; `Some(i)` to overwrite
/// `loops[i]` (or append when `i == loops.len()`).
fn where_loop_find_lesser(loops: &[WhereLoop], start: usize, t: &WhereLoop) -> Option<usize> {
    for (i, pl) in loops.iter().enumerate().skip(start) {
        if pl.i_tab != t.i_tab || pl.i_sort_idx != t.i_sort_idx {
            continue;
        }
        if pl.ws_flags & WHERE_AUTO_INDEX != 0
            && t.n_skip == 0
            && t.ws_flags & WHERE_INDEXED != 0
            && t.ws_flags & WHERE_COLUMN_EQ != 0
            && pl.prereq & t.prereq == t.prereq
        {
            return Some(i);
        }
        if pl.prereq & t.prereq == pl.prereq
            && pl.r_setup <= t.r_setup
            && pl.r_run <= t.r_run
            && pl.n_out <= t.n_out
        {
            return None;
        }
        if pl.prereq & t.prereq == t.prereq && pl.r_run >= t.r_run && pl.n_out >= t.n_out {
            return Some(i);
        }
    }
    Some(loops.len())
}

/// `N_OR_COST`.
const N_OR_COST: usize = 3;

/// `struct WhereOrCost`.
#[derive(Clone, Copy, Debug)]
pub struct WhereOrCost {
    prereq: Bitmask,
    r_run: LogEst,
    n_out: LogEst,
}

/// `whereOrInsert`: add a cost to a `WhereOrSet` (at most [`N_OR_COST`]).
fn where_or_insert(set: &mut Vec<WhereOrCost>, prereq: Bitmask, r_run: LogEst, n_out: LogEst) {
    let mut slot = None;
    for (i, p) in set.iter().enumerate() {
        if r_run <= p.r_run && prereq & p.prereq == prereq {
            slot = Some(i);
            break;
        }
        if p.r_run <= r_run && p.prereq & prereq == p.prereq {
            return;
        }
    }
    let i = match slot {
        Some(i) => i,
        None => {
            if set.len() < N_OR_COST {
                set.push(WhereOrCost {
                    prereq,
                    r_run,
                    n_out,
                });
                set.len() - 1
            } else {
                let mut m = 0;
                for i in 1..set.len() {
                    if set[m].r_run < set[i].r_run {
                        m = i;
                    }
                }
                if set[m].r_run <= r_run {
                    return;
                }
                set[m].n_out = n_out;
                m
            }
        }
    };
    let p = &mut set[i];
    p.prereq = prereq;
    p.r_run = r_run;
    if p.n_out > n_out {
        p.n_out = n_out;
    }
}

/// The term with id `r` in a clause chain.
pub fn chain_term<'c>(chain: &[&'c WhereClause], r: TermRef) -> &'c WhereTerm {
    for wc in chain {
        let i = r as usize;
        if i < wc.a.len() && wc.a[i].uid == r {
            return &wc.a[i];
        }
        if let Some(t) = wc.a.iter().find(|t| t.uid == r) {
            return t;
        }
    }
    panic!("term of the clause chain")
}

/// `exprNodePatternLengthEst` / `estLikePatternLength`: the length of the
/// longest string literal of `e`, counted as a LIKE (`like`) or GLOB
/// pattern.
fn est_like_pattern_length(e: &Expr, like: bool) -> i32 {
    let mut sz = 0;
    if e.op == TK_STRING {
        let z = e.u_token.as_deref().unwrap_or("").as_bytes();
        let (c1, c2, c3) = if like {
            (b'%', b'_', 0)
        } else {
            (b'*', b'?', b'[')
        };
        let mut i = 0;
        let mut n = 0;
        while i < z.len() {
            let c = z[i];
            i += 1;
            if c == c3 {
                if i < z.len() {
                    i += 1;
                }
                while i < z.len() && z[i] != b']' {
                    i += 1;
                }
            } else if c != c1 && c != c2 {
                n += 1;
            }
        }
        sz = n;
    }
    for c in [e.p_left.as_deref(), e.p_right.as_deref()]
        .into_iter()
        .flatten()
    {
        sz = sz.max(est_like_pattern_length(c, like));
    }
    if let Some(l) = &e.x_list {
        for it in &l.a {
            sz = sz.max(est_like_pattern_length(&it.p_expr, like));
        }
    }
    sz
}

/// `whereRangeVectorLen`.
fn where_range_vector_len(
    p: &Parse,
    i_cur: i32,
    idx: &Index,
    tab: &Table,
    n_eq: usize,
    t: &WhereTerm,
) -> Result<u16> {
    let e = &t.p_expr;
    let n_cmp = (sqlite3_expr_vector_size(e.left()) as usize).min(idx.n_column as usize - n_eq);
    let mut i = 1;
    while i < n_cmp {
        let lhs = &e.left().x_list.as_ref().expect("vector").a[i].p_expr;
        let r = e.right();
        let rhs = if let Some(sel) = &r.x_select {
            &sel.p_e_list.a[i].p_expr
        } else {
            &r.x_list.as_ref().expect("vector").a[i].p_expr
        };
        if lhs.op != TK_COLUMN
            || lhs.i_table != i_cur
            || lhs.i_column != idx.ai_column[i + n_eq]
            || idx.a_sort_order[i + n_eq] != idx.a_sort_order[n_eq]
        {
            break;
        }
        let aff = sqlite3_compare_affinity(rhs, sqlite3_expr_affinity(lhs));
        let idxaff = tab.column_affinity(lhs.i_column as i32);
        if aff != idxaff {
            break;
        }
        let mut rhs = sqlite3_vector_field_coll_expr(e.right(), i);
        let mut lhs = lhs;
        if e.has(EP_Commuted) {
            core::mem::swap(&mut rhs, &mut lhs);
        }
        let Some(c) = sqlite3_binary_compare_coll_seq(p, lhs, Some(rhs))? else {
            break;
        };
        if !c.name.eq_ignore_ascii_case(idx.coll_name(i + n_eq)) {
            break;
        }
        i += 1;
    }
    Ok(i as u16)
}

/// The `WhereLoopBuilder`. The clause being planned (`pWC` and its
/// `pOuter` chain) is passed to each method as a clause chain, so that the
/// OR sub-builders of `whereLoopAddOr` can plan sub-clauses.
pub struct Builder<'a> {
    pub(super) p: &'a Parse,
    pub(super) w: &'a WhereInfo,
    /// `pWInfo->pSelect`.
    p_select: Option<&'a Select>,
    /// `pWInfo->pLoops`.
    pub loops: Vec<WhereLoop>,
    i_plan_limit: u32,
    /// `pOrSet`: when set, only the costs of the loops are recorded.
    or_set: Option<Vec<WhereOrCost>>,
}

impl Builder<'_> {
    /// `whereLoopInsert` (virtual-table area entry point).
    pub(super) fn insert_loop(&mut self, t: &WhereLoop) -> bool {
        self.insert(t)
    }

    /// `whereLoopInsert`.
    fn insert(&mut self, t: &WhereLoop) -> bool {
        if self.i_plan_limit == 0 {
            if let Some(s) = &mut self.or_set {
                s.clear();
            }
            return false;
        }
        self.i_plan_limit -= 1;
        cov!(t.ws_flags);
        let mut t = t.clone();
        where_loop_adjust_cost(&self.loops, &mut t);
        if let Some(s) = &mut self.or_set {
            if !t.a_l_term.is_empty() {
                where_or_insert(s, t.prereq, t.r_run, t.n_out);
            }
            return true;
        }
        let Some(i) = where_loop_find_lesser(&self.loops, 0, &t) else {
            return true;
        };
        if t.ws_flags & WHERE_INDEXED == 0 {
            // The IPK pseudo-index is recorded as no index.
            t.p_index = None;
        } else if t
            .p_index
            .as_ref()
            .is_some_and(|x| x.idx_type == SQLITE_IDXTYPE_IPK)
        {
            t.p_index = None;
        }
        if i == self.loops.len() {
            self.loops.push(t);
        } else {
            let mut j = i + 1;
            while j < self.loops.len() {
                match where_loop_find_lesser(&self.loops, j, &t) {
                    None => break,
                    Some(k) if k >= self.loops.len() => break,
                    Some(k) => {
                        self.loops.remove(k);
                        j = k;
                    }
                }
            }
            self.loops[i] = t;
        }
        true
    }

    /// `whereLoopOutputAdjust` (`pWC` is `chain[0]`).
    fn output_adjust(&self, chain: &[&WhereClause], lp: &mut WhereLoop, n_row: LogEst) {
        let w = self.w;
        if w.p_tab_list.a.len() <= 1 && w.p_order_by.is_none() {
            return;
        }
        let wc = chain[0];
        let not_allowed = !(lp.prereq | lp.mask_self);
        let mut i_reduce: LogEst = 0;
        for (i, t) in wc.a[..wc.n_base].iter().enumerate() {
            if t.prereq_all & not_allowed != 0 {
                continue;
            }
            if t.prereq_all & lp.mask_self == 0 {
                continue;
            }
            if t.wt_flags & TERM_VIRTUAL != 0 {
                continue;
            }
            let mut found = false;
            for &x in lp.a_l_term.iter().rev() {
                if x == TERM_NONE {
                    continue;
                }
                if x == t.uid {
                    found = true;
                    break;
                }
                let px = chain_term(chain, x);
                if px.i_parent >= 0 && px.i_parent as usize == i {
                    found = true;
                    break;
                }
            }
            if found {
                continue;
            }
            if lp.mask_self == t.prereq_all
                && (t.e_operator & 0x3f != 0
                    || w.p_tab_list.a[lp.i_tab as usize].jointype & (JT_LEFT | JT_LTORJ) == 0)
            {
                lp.ws_flags |= WHERE_SELFCULL;
            }
            if t.truth_prob <= 0 {
                lp.n_out += t.truth_prob;
            } else {
                lp.n_out -= 1;
                let e = &t.p_expr;
                // TERM_HIGHTRUTH is 0 without STAT4.
                if t.e_operator & (WO_EQ | WO_IS) != 0 {
                    let k = match e.p_right.as_deref().and_then(expr_is_integer) {
                        Some(k) if (-1..=1).contains(&k) => 10,
                        _ => 20,
                    };
                    if i_reduce < k {
                        // TERM_HEURTRUTH only matters for STAT4.
                        i_reduce = k;
                    }
                } else if e.has(EP_InfixFunc) && e.op == TK_FUNCTION {
                    let z = e.u_token.as_deref().unwrap_or("");
                    let like = z.eq_ignore_ascii_case("like");
                    if like
                        || ["match", "glob", "regexp"]
                            .iter()
                            .any(|n| z.eq_ignore_ascii_case(n))
                    {
                        let rhs = &e.x_list.as_ref().expect("LIKE arguments").a[0].p_expr;
                        let sz = est_like_pattern_length(rhs, like);
                        if sz > 0 {
                            lp.n_out -= (sz * 2) as LogEst;
                        }
                    }
                }
            }
        }
        if lp.n_out > n_row - i_reduce {
            lp.n_out = n_row - i_reduce;
        }
    }

    /// `whereRangeScanEst` (no STAT4).
    fn range_scan_est(&self, btm: Option<&WhereTerm>, top: Option<&WhereTerm>, lp: &mut WhereLoop) {
        let mut n_out = lp.n_out as i32;
        let adjust = |t: Option<&WhereTerm>, n: i32| -> i32 {
            match t {
                Some(term) => {
                    if term.truth_prob <= 0 {
                        n + term.truth_prob as i32
                    } else if term.wt_flags & TERM_VNULL == 0 {
                        n - 20
                    } else {
                        n
                    }
                }
                None => n,
            }
        };
        let mut n_new = adjust(btm, n_out);
        n_new = adjust(top, n_new);
        if let (Some(l), Some(u)) = (btm, top)
            && l.truth_prob > 0
            && u.truth_prob > 0
        {
            n_new -= 20;
        }
        n_out -= i32::from(btm.is_some()) + i32::from(top.is_some());
        if n_new < 10 {
            n_new = 10;
        }
        if n_new < n_out {
            n_out = n_new;
        }
        lp.n_out = n_out as LogEst;
    }

    /// `whereLoopAddBtreeIndex`.
    #[allow(clippy::too_many_arguments)]
    fn add_btree_index(
        &mut self,
        chain: &[&WhereClause],
        item: &SrcItem,
        tab: &Table,
        probe: &Rc<Index>,
        n_in_mul: LogEst,
        n_new: &mut WhereLoop,
    ) -> Result<()> {
        let p = self.p;
        let mut op_mask = if n_new.ws_flags & WHERE_BTM_LIMIT != 0 {
            WO_LT | WO_LE
        } else {
            WO_EQ | WO_IN | WO_GT | WO_GE | WO_LT | WO_LE | WO_ISNULL | WO_IS
        };
        if probe.b_unordered {
            op_mask &= !(WO_GT | WO_GE | WO_LT | WO_LE);
        }
        let saved = n_new.clone();
        let saved_n_eq = saved.n_eq as usize;
        let (mut scan, mut cur) = WhereScan::init_chain(
            p,
            chain,
            item.i_cursor,
            saved_n_eq as i32,
            op_mask,
            Some((probe, tab)),
        )?;
        n_new.r_setup = 0;
        let r_size = probe.ai_row_log_est[0];
        let r_log_size = est_log(r_size);
        while let Some((ci, k)) = cur {
            let i_equiv = scan.i_equiv();
            let term = &chain[ci].a[k];
            cur = scan.next_chain(p, chain)?;
            let e_op = term.e_operator;
            let mut n_in: LogEst = 0;
            if (e_op == WO_ISNULL || term.wt_flags & TERM_VNULL != 0)
                && index_column_not_null(tab, probe, saved_n_eq)
            {
                continue;
            }
            if term.prereq_right & n_new.mask_self != 0 {
                continue;
            }
            if term.wt_flags & TERM_LIKEOPT != 0 && e_op == WO_LT {
                continue;
            }
            if item.jointype & (JT_LEFT | JT_LTORJ | JT_RIGHT) != 0
                && !constraint_compatible_with_outer_join(term, item)
            {
                continue;
            }
            n_new.ws_flags = saved.ws_flags;
            n_new.n_eq = saved.n_eq;
            n_new.n_btm = saved.n_btm;
            n_new.n_top = saved.n_top;
            n_new.a_l_term.truncate(saved.a_l_term.len());
            n_new.a_l_term.push(term.uid);
            n_new.prereq = (saved.prereq | term.prereq_right) & !n_new.mask_self;

            let mut btm: Option<&WhereTerm> = None;
            let mut top: Option<&WhereTerm> = None;
            if e_op & WO_IN != 0 {
                let e = &term.p_expr;
                if e.x_select.is_some() {
                    n_in = 46;
                    let mut b_redundant = false;
                    for &x in &n_new.a_l_term[..n_new.a_l_term.len() - 1] {
                        if x != TERM_NONE {
                            // The same IN expression on another column: the
                            // same term (an index naming its column twice),
                            // or another field of the same vector IN.
                            let o = chain_term(chain, x);
                            if x == term.uid
                                || (o.e_operator & WO_IN != 0
                                    && o.i_parent == term.i_parent
                                    && o.i_parent >= 0)
                            {
                                n_in = 0;
                                if o.i_field == term.i_field {
                                    b_redundant = true;
                                }
                            }
                        }
                    }
                    if b_redundant {
                        n_new.a_l_term.pop();
                        continue;
                    }
                } else if let Some(l) = &e.x_list
                    && !l.a.is_empty()
                {
                    n_in = sqlite3_log_est(l.a.len() as u64);
                }
                if probe.has_stat1 && r_log_size >= 10 {
                    let m = row_log_est(probe, saved_n_eq);
                    let log_k = est_log(n_in);
                    let x = m + log_k + 10 - (n_in + r_log_size);
                    if x >= 0 {
                        // Prefers the indexed lookup.
                    } else if n_in_mul < 2 {
                        n_new.ws_flags |= WHERE_IN_SEEKSCAN;
                    } else {
                        continue;
                    }
                }
                n_new.ws_flags |= WHERE_COLUMN_IN;
            } else if e_op & (WO_EQ | WO_IS) != 0 {
                let i_col = probe.ai_column[saved_n_eq];
                n_new.ws_flags |= WHERE_COLUMN_EQ;
                if i_col == XN_ROWID
                    || (i_col >= 0 && n_in_mul == 0 && saved_n_eq == probe.n_key_col as usize - 1)
                {
                    if i_col == XN_ROWID
                        || probe.uniq_not_null
                        || (probe.n_key_col == 1 && probe.on_error != 0 && e_op & WO_EQ != 0)
                    {
                        n_new.ws_flags |= WHERE_ONEROW;
                    } else {
                        n_new.ws_flags |= WHERE_UNQ_WANTED;
                    }
                }
                if i_equiv > 1 {
                    n_new.ws_flags |= WHERE_TRANSCONS;
                }
            } else if e_op & WO_ISNULL != 0 {
                n_new.ws_flags |= WHERE_COLUMN_NULL;
            } else {
                let n_vec_len =
                    where_range_vector_len(p, item.i_cursor, probe, tab, saved_n_eq, term)?;
                if e_op & (WO_GT | WO_GE) != 0 {
                    n_new.ws_flags |= WHERE_COLUMN_RANGE | WHERE_BTM_LIMIT;
                    n_new.n_btm = n_vec_len;
                    btm = Some(term);
                    top = None;
                    if term.wt_flags & TERM_LIKEOPT != 0 {
                        // LIKE-optimization range constraints are used in
                        // pairs: the upper bound is the next term.
                        let t2 = &chain[ci].a[k + 1];
                        top = Some(t2);
                        n_new.a_l_term.push(t2.uid);
                        n_new.ws_flags |= WHERE_TOP_LIMIT;
                        n_new.n_top = 1;
                    }
                } else {
                    n_new.ws_flags |= WHERE_COLUMN_RANGE | WHERE_TOP_LIMIT;
                    n_new.n_top = n_vec_len;
                    top = Some(term);
                    if n_new.ws_flags & WHERE_BTM_LIMIT != 0 {
                        let r = n_new.a_l_term[n_new.a_l_term.len() - 2];
                        btm = Some(chain_term(chain, r));
                    }
                }
            }

            if n_new.ws_flags & WHERE_COLUMN_RANGE != 0 {
                self.range_scan_est(btm, top, n_new);
            } else {
                n_new.n_eq += 1;
                let n_eq = n_new.n_eq as usize;
                if term.truth_prob <= 0 && probe.ai_column[saved_n_eq] >= 0 {
                    n_new.n_out += term.truth_prob;
                    n_new.n_out -= n_in;
                } else {
                    n_new.n_out += row_log_est(probe, n_eq) - row_log_est(probe, n_eq - 1);
                    if e_op & WO_ISNULL != 0 {
                        n_new.n_out += 10;
                    }
                }
            }

            let mut r_cost_idx: LogEst = if probe.idx_type == SQLITE_IDXTYPE_IPK {
                n_new.n_out + 16
            } else {
                n_new.n_out + 1 + (15 * probe.sz_idx_row) / tab.sz_tab_row
            };
            r_cost_idx = sqlite3_log_est_add(r_log_size, r_cost_idx);
            n_new.r_run = r_cost_idx;
            if n_new.ws_flags & (WHERE_IDX_ONLY | WHERE_IPK | WHERE_EXPRIDX) == 0 {
                n_new.r_run = sqlite3_log_est_add(n_new.r_run, n_new.n_out + 16);
            }
            let n_out_unadjusted = n_new.n_out;
            n_new.r_run += n_in_mul + n_in;
            n_new.n_out += n_in_mul + n_in;
            self.output_adjust(chain, n_new, r_size);
            if item.from_exists {
                n_new.n_out = 0;
            }
            let tmpl = n_new.clone();
            if !self.insert(&tmpl) {
                return Ok(());
            }
            if n_new.ws_flags & WHERE_COLUMN_RANGE != 0 {
                n_new.n_out = saved.n_out;
            } else {
                n_new.n_out = n_out_unadjusted;
            }
            if n_new.ws_flags & WHERE_TOP_LIMIT == 0
                && n_new.n_eq < probe.n_column
                && (n_new.n_eq < probe.n_key_col || probe.idx_type != SQLITE_IDXTYPE_PRIMARYKEY)
            {
                self.add_btree_index(chain, item, tab, probe, n_in_mul + n_in, n_new)?;
            }
            n_new.n_out = saved.n_out;
        }
        n_new.prereq = saved.prereq;
        n_new.n_eq = saved.n_eq;
        n_new.n_btm = saved.n_btm;
        n_new.n_top = saved.n_top;
        n_new.n_skip = saved.n_skip;
        n_new.ws_flags = saved.ws_flags;
        n_new.n_out = saved.n_out;
        n_new.a_l_term.truncate(saved.a_l_term.len());

        // Skip-scan: no constraints on the left-most index columns, and
        // enough repeats of them (sqlite_stat1).
        if saved_n_eq == saved.n_skip as usize
            && saved_n_eq + 1 < probe.n_key_col as usize
            && saved_n_eq == n_new.a_l_term.len()
            && !probe.no_skip_scan
            && probe.has_stat1
            && row_log_est(probe, saved_n_eq + 1) >= 42
            && !item.from_exists
        {
            n_new.n_eq += 1;
            n_new.n_skip += 1;
            n_new.a_l_term.push(TERM_NONE);
            n_new.ws_flags |= WHERE_SKIPSCAN;
            let mut n_iter = row_log_est(probe, saved_n_eq) - row_log_est(probe, saved_n_eq + 1);
            n_new.n_out -= n_iter;
            n_iter += 5;
            self.add_btree_index(chain, item, tab, probe, n_iter + n_in_mul, n_new)?;
            n_new.n_out = saved.n_out;
            n_new.n_eq = saved.n_eq;
            n_new.n_skip = saved.n_skip;
            n_new.ws_flags = saved.ws_flags;
            n_new.a_l_term.truncate(saved.a_l_term.len());
        }
        Ok(())
    }

    /// `whereLoopAddBtree`.
    fn add_btree(
        &mut self,
        chain: &[&WhereClause],
        n_new: &mut WhereLoop,
        m_prereq: Bitmask,
    ) -> Result<()> {
        let w = self.w;
        let wc = chain[0];
        let item = &w.p_tab_list.a[n_new.i_tab as usize];
        let tab = item.p_tab.clone().expect("table");
        let mut r_size = tab.n_row_log_est;

        // Automatic indexes.
        if self.or_set.is_none()
            && w.wctrl_flags & (WHERE_RIGHT_JOIN | WHERE_OR_SUBCLAUSE) == 0
            && item.z_indexed_by.is_none()
            && !item.not_indexed
            && !item.is_correlated
            && !item.is_recursive
            && item.jointype & JT_RIGHT == 0
        {
            let r_log_size = est_log(r_size);
            for t in &wc.a {
                if t.prereq_right & n_new.mask_self != 0 {
                    continue;
                }
                if term_can_drive_index(t, item, 0) {
                    n_new.n_eq = 1;
                    n_new.n_skip = 0;
                    n_new.p_index = None;
                    n_new.a_l_term = vec![t.uid];
                    n_new.r_setup = r_log_size + r_size;
                    if tab.tab_flags
                        & (crate::vm::codegen::subquery::TF_Ephemeral
                            | crate::vm::codegen::subquery::TF_IsView)
                        == 0
                    {
                        n_new.r_setup += 28;
                    } else {
                        // Subqueries area: a subquery or view.
                        n_new.r_setup -= 25;
                    }
                    if n_new.r_setup < 0 {
                        n_new.r_setup = 0;
                    }
                    n_new.n_out = 43;
                    n_new.r_run = sqlite3_log_est_add(r_log_size, n_new.n_out);
                    n_new.ws_flags = WHERE_AUTO_INDEX;
                    n_new.prereq = m_prereq | t.prereq_right;
                    let tmpl = n_new.clone();
                    if !self.insert(&tmpl) {
                        return Ok(());
                    }
                }
            }
        }

        let mut probes: Vec<Rc<Index>> = Vec::new();
        if let Some(z) = &item.z_indexed_by {
            // An INDEXED BY clause specifies a particular index to use.
            let ix = tab
                .p_index
                .iter()
                .find(|ix| ix.name.eq_ignore_ascii_case(z))
                .cloned()
                // sqlite3IndexedByLookup raised "no such index" already.
                .ok_or_else(|| crate::vm::codegen::internal_error("INDEXED BY an unknown index"))?;
            probes.push(ix);
        } else if !tab.has_rowid() {
            // A WITHOUT ROWID table: its PRIMARY KEY index is the table.
            if item.not_indexed {
                probes.push(tab.pk_index().expect("WITHOUT ROWID PRIMARY KEY").clone());
            } else {
                probes.extend(tab.p_index.iter().cloned());
            }
        } else {
            probes.push(Rc::new(ipk_index(&tab)));
            if !item.not_indexed {
                probes.extend(tab.p_index.iter().cloned());
            }
        }
        for (i_sort_idx, probe) in probes.into_iter().enumerate() {
            let i_sort_idx = (i_sort_idx + 1) as u8;
            if probe.p_part_idx_where.is_some()
                && !self.where_usable_partial_index(wc, item, &probe)?
            {
                // Partial index inappropriate for this query.
                continue;
            }
            if probe.b_no_query.get() {
                continue;
            }
            r_size = probe.ai_row_log_est[0];
            n_new.n_eq = 0;
            n_new.n_btm = 0;
            n_new.n_top = 0;
            n_new.n_distinct_col = 0;
            n_new.n_skip = 0;
            n_new.a_l_term.clear();
            n_new.i_sort_idx = 0;
            n_new.r_setup = 0;
            n_new.prereq = m_prereq;
            n_new.n_out = r_size;
            n_new.p_index = Some(probe.clone());
            let b = index_might_help_with_order_by(self.p, w, &probe, item.i_cursor);
            n_new.sub_order_by = None;
            if probe.idx_type == SQLITE_IDXTYPE_IPK {
                n_new.ws_flags = WHERE_IPK;
                n_new.i_sort_idx = if b { i_sort_idx } else { 0 };
                n_new.r_run = r_size + 16;
                self.output_adjust(chain, n_new, r_size);
                if let Some(sub) = item.p_select.as_deref() {
                    // Subqueries area.
                    if item.via_coroutine {
                        n_new.ws_flags |= WHERE_COROUTINE;
                    }
                    if sub.sel_flags & SF_Recursive == 0 {
                        n_new.sub_order_by = sub.p_order_by.clone();
                    }
                } else if item.from_exists {
                    n_new.n_out = 0;
                }
                let tmpl = n_new.clone();
                if !self.insert(&tmpl) {
                    return Ok(());
                }
                n_new.n_out = r_size;
            } else {
                let m = if probe.is_covering {
                    n_new.ws_flags = WHERE_IDX_ONLY | WHERE_INDEXED;
                    0
                } else {
                    let mut m = item.col_used & probe.col_not_idxed;
                    // WHERE terms that the partial index's WHERE clause
                    // implies are not evaluated (not for outer joins).
                    let mut part_wc = false;
                    if w.wctrl_flags & WHERE_OR_SUBCLAUSE == 0
                        && let Some(part) =
                            index_exprs(self.p, &probe).and_then(|x| x.p_part_idx_where.clone())
                    {
                        where_part_idx_expr_mask(self.p, &tab, &part, &mut m)?;
                        if item.jointype & (JT_LEFT | JT_LTORJ | JT_RIGHT) == 0
                            && chain.len() == 1
                            && core::ptr::eq(chain[0], &w.wc)
                        {
                            part_wc = true;
                        }
                    }
                    n_new.ws_flags = WHERE_INDEXED;
                    if m == 0 {
                        if tab.has_rowid() || w.has_select {
                            n_new.ws_flags = WHERE_IDX_ONLY | WHERE_INDEXED;
                        }
                    } else if m == TOPBIT
                        || (probe.b_has_expr && !index_has_vcol(&tab, &probe))
                        || part_wc
                    {
                        let is_cov = self.where_is_covering_index(
                            &probe,
                            item.i_cursor,
                            if part_wc { Some(wc) } else { None },
                        );
                        if is_cov != 0 {
                            m = 0;
                            n_new.ws_flags |= is_cov;
                        }
                    }
                    m
                };
                if b || !tab.has_rowid()
                    || probe.p_part_idx_where.is_some()
                    || item.z_indexed_by.is_some()
                    || (m == 0
                        && !probe.b_unordered
                        && probe.sz_idx_row < tab.sz_tab_row
                        && w.wctrl_flags & WHERE_ONEPASS_DESIRED == 0)
                {
                    n_new.i_sort_idx = if b { i_sort_idx } else { 0 };
                    n_new.r_run = r_size + 1 + (15 * probe.sz_idx_row) / tab.sz_tab_row;
                    if m != 0 {
                        let mut n_lookup = r_size + 16;
                        for t in &w.wc.a {
                            if !expr_covered_by_index(&t.p_expr, item.i_cursor, &probe) {
                                break;
                            }
                            if t.truth_prob <= 0 {
                                n_lookup += t.truth_prob;
                            } else {
                                n_lookup -= 1;
                                if t.e_operator & (WO_EQ | WO_IS) != 0 {
                                    n_lookup -= 19;
                                }
                            }
                        }
                        n_new.r_run = sqlite3_log_est_add(n_new.r_run, n_lookup);
                    }
                    self.output_adjust(chain, n_new, r_size);
                    if item.jointype & JT_RIGHT != 0 && !probe.a_col_expr.is_empty() {
                        // No SCAN of an index-on-expression in a RIGHT
                        // JOIN (the no-match loop may not position it).
                    } else {
                        if item.from_exists {
                            n_new.n_out = 0;
                        }
                        let tmpl = n_new.clone();
                        if !self.insert(&tmpl) {
                            return Ok(());
                        }
                    }
                    n_new.n_out = r_size;
                }
            }
            self.add_btree_index(chain, item, &tab, &probe, 0, n_new)?;
        }
        Ok(())
    }

    /// `whereLoopAddOr`.
    fn add_or(
        &mut self,
        chain: &[&WhereClause],
        n_new: &mut WhereLoop,
        m_prereq: Bitmask,
        m_unusable: Bitmask,
    ) -> Result<()> {
        let w = self.w;
        let item = &w.p_tab_list.a[n_new.i_tab as usize];
        let i_cur = item.i_cursor;
        if item.jointype & JT_RIGHT != 0 {
            return Ok(());
        }
        let wc = chain[0];
        for t in &wc.a {
            if t.e_operator & WO_OR == 0 {
                continue;
            }
            let or_info = t.or_info.as_ref().expect("OR term info");
            if or_info.indexable & n_new.mask_self == 0 {
                continue;
            }
            if t.p_expr.has(EP_OuterON) && t.p_expr.w_i_join != i_cur {
                continue;
            }
            let mut s_sum: Vec<WhereOrCost> = Vec::new();
            let mut once = true;
            for or_term in &or_info.wc.a {
                let temp;
                let mut sub: Vec<&WhereClause> = Vec::with_capacity(chain.len() + 1);
                if or_term.e_operator & WO_AND != 0 {
                    sub.push(or_term.and_info.as_deref().expect("AND info"));
                } else if or_term.left_cursor == i_cur {
                    temp = WhereClause {
                        op: TK_AND,
                        has_or: false,
                        n_base: 1,
                        a: vec![or_term.clone()],
                    };
                    sub.push(&temp);
                } else {
                    continue;
                }
                sub.extend_from_slice(chain);
                // sSubBuild = *pBuilder; sSubBuild.pOrSet = &sCur;
                let saved_or_set = self.or_set.replace(Vec::new());
                let saved_limit = self.i_plan_limit;
                let r1 = if item.p_tab.as_ref().is_some_and(|t| t.is_virtual()) {
                    self.add_virtual(&sub, n_new, m_prereq, m_unusable)
                } else {
                    self.add_btree(&sub, n_new, m_prereq)
                };
                let r2 = r1.and_then(|()| self.add_or(&sub, n_new, m_prereq, m_unusable));
                let s_cur = self.or_set.take().unwrap_or_default();
                self.or_set = saved_or_set;
                self.i_plan_limit = saved_limit;
                r2?;
                if s_cur.is_empty() {
                    s_sum.clear();
                    break;
                } else if once {
                    s_sum = s_cur;
                    once = false;
                } else {
                    let prev = core::mem::take(&mut s_sum);
                    for a in &prev {
                        for b in &s_cur {
                            where_or_insert(
                                &mut s_sum,
                                a.prereq | b.prereq,
                                sqlite3_log_est_add(a.r_run, b.r_run),
                                sqlite3_log_est_add(a.n_out, b.n_out),
                            );
                        }
                    }
                }
            }
            n_new.a_l_term = vec![t.uid];
            n_new.ws_flags = WHERE_MULTI_OR;
            n_new.r_setup = 0;
            n_new.i_sort_idx = 0;
            n_new.n_eq = 0;
            n_new.n_btm = 0;
            n_new.n_top = 0;
            n_new.n_distinct_col = 0;
            n_new.p_index = None;
            for c in &s_sum {
                // TUNING: the smallest possible penalty over the sum.
                n_new.r_run = c.r_run + 1;
                n_new.n_out = c.n_out;
                n_new.prereq = c.prereq;
                let tmpl = n_new.clone();
                if !self.insert(&tmpl) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

/// `whereLoopAddAll`.
pub fn where_loop_add_all(
    p: &mut Parse,
    w: &mut WhereInfo,
    p_select: Option<&Select>,
) -> Result<()> {
    let loops = {
        let mut b = Builder {
            p,
            w,
            p_select,
            loops: Vec::new(),
            i_plan_limit: SQLITE_QUERY_PLANNER_LIMIT,
            or_set: None,
        };
        let chain: [&WhereClause; 1] = [&w.wc];
        let mut m_prereq: Bitmask = 0;
        let mut m_prior: Bitmask = 0;
        let mut b_first_past_rj = false;
        let mut has_right_cross_join = false;
        let mut n_new = WhereLoop::default();
        for i_tab in 0..w.levels.len() {
            let item = &w.p_tab_list.a[i_tab];
            n_new.i_tab = i_tab as u8;
            n_new.mask_self = w.mask_set.get_mask(item.i_cursor);
            b.i_plan_limit += SQLITE_QUERY_PLANNER_LIMIT_INCR;
            if b_first_past_rj || item.jointype & (JT_OUTER | JT_CROSS | JT_LTORJ) != 0 {
                if item.jointype & (JT_LTORJ | JT_CROSS) != 0 {
                    has_right_cross_join = true;
                }
                m_prereq |= m_prior;
                b_first_past_rj = item.jointype & JT_RIGHT != 0;
            } else if item.from_exists {
                // Subqueries area: joins that result from the EXISTS-to-JOIN
                // optimization are not moved left of their dependencies.
                for t in &w.wc.a[..w.wc.n_base] {
                    if n_new.mask_self & t.prereq_all != 0 {
                        m_prereq |= t.prereq_all & (n_new.mask_self - 1);
                    }
                }
            } else if !has_right_cross_join {
                m_prereq = 0;
            }
            let mut m_unusable: Bitmask = 0;
            if item.p_tab.as_ref().is_some_and(|t| t.is_virtual()) {
                for p2 in &w.p_tab_list.a[i_tab + 1..w.levels.len()] {
                    if p2.jointype & (JT_OUTER | JT_CROSS) != 0 {
                        m_unusable |= w.mask_set.get_mask(p2.i_cursor);
                    }
                }
                b.add_virtual(&chain, &mut n_new, m_prereq, m_unusable)?;
            } else {
                b.add_btree(&chain, &mut n_new, m_prereq)?;
            }
            if w.wc.has_or {
                b.add_or(&chain, &mut n_new, m_prereq, m_unusable)?;
            }
            m_prior |= n_new.mask_self;
        }
        b.loops
    };
    w.p_loops = loops;
    // vtabBestIndex: sqlite3VtabUsesAllSchemas for a module reading every
    // schema (`sqlite_dbpage`).
    if w.p_tab_list.a[..w.levels.len()].iter().any(|it| {
        it.p_tab
            .as_ref()
            .and_then(|t| t.vtab.as_ref())
            .is_some_and(|v| v.b_all_schemas)
    }) {
        crate::vm::codegen::vtab::sqlite3_vtab_uses_all_schemas(p);
    }
    Ok(())
}

/// `computeMxChoice`.
fn compute_mx_choice(w: &mut WhereInfo) -> usize {
    let n_loop = w.levels.len();
    if n_loop >= 4 && !w.b_star_done {
        w.b_star_done = true;
        let mut m_self_join: Bitmask = 0;
        let mut start = 0usize;
        let mut m: Bitmask = 1;
        for i_from_idx in 0..n_loop {
            let mut n_dep = 0;
            let mut m_seen: Bitmask = 0;
            let fact = &w.p_tab_list.a[i_from_idx];
            if fact.jointype & (JT_OUTER | JT_CROSS) != 0 {
                if i_from_idx + 3 > n_loop {
                    break;
                }
                while start < w.p_loops.len() && w.p_loops[start].i_tab as usize <= i_from_idx {
                    start += 1;
                }
            }
            for lp in &w.p_loops[start..] {
                if w.p_tab_list.a[lp.i_tab as usize].jointype & (JT_OUTER | JT_CROSS) != 0 {
                    break;
                }
                if lp.prereq & m != 0
                    && lp.mask_self & m_seen == 0
                    && lp.mask_self & m_self_join == 0
                {
                    let same = match (&w.p_tab_list.a[lp.i_tab as usize].p_tab, &fact.p_tab) {
                        (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                        _ => false,
                    };
                    if same {
                        m_self_join |= m;
                    } else {
                        n_dep += 1;
                        m_seen |= lp.mask_self;
                    }
                }
            }
            if n_dep > 2 {
                w.b_star_used = true;
                let mut mx_run: LogEst = LogEst::MIN;
                for lp in &w.p_loops[start..] {
                    if (lp.i_tab as usize) < i_from_idx {
                        continue;
                    }
                    if lp.i_tab as usize > i_from_idx {
                        break;
                    }
                    if lp.r_run > mx_run {
                        mx_run = lp.r_run;
                    }
                }
                if mx_run < LogEst::MAX {
                    mx_run += 1;
                }
                for lp in &mut w.p_loops[start..] {
                    if lp.mask_self & m_seen == 0 {
                        continue;
                    }
                    if !lp.a_l_term.is_empty() {
                        continue;
                    }
                    if lp.r_run < mx_run {
                        lp.r_run = mx_run;
                    }
                }
            }
            m <<= 1;
        }
    }
    if w.b_star_used { 18 } else { 12 }
}

/// `whereLoopIsNoBetter`.
fn where_loop_is_no_better(cand: &WhereLoop, base: &WhereLoop) -> bool {
    if cand.ws_flags & WHERE_INDEXED == 0 || base.ws_flags & WHERE_INDEXED == 0 {
        return true;
    }
    match (&cand.p_index, &base.p_index) {
        (Some(c), Some(b)) => c.sz_idx_row >= b.sz_idx_row,
        _ => true,
    }
}

/// `indexMightHelpWithOrderBy`: whether `idx` might be useful in
/// implementing the ORDER BY clause of `w`.
fn index_might_help_with_order_by(p: &Parse, w: &WhereInfo, idx: &Index, i_cursor: i32) -> bool {
    if idx.b_unordered {
        return false;
    }
    let Some(ob) = &w.p_order_by else {
        return false;
    };
    let exprs = index_exprs(p, idx);
    for it in &ob.a {
        let e = sqlite3_expr_skip_collate_and_likely(&it.p_expr);
        if (e.op == TK_COLUMN || e.op == TK_AGG_COLUMN) && e.i_table == i_cursor {
            if e.i_column < 0 {
                return true;
            }
            if idx.ai_column[..idx.n_key_col as usize].contains(&e.i_column) {
                return true;
            }
        } else if let Some(x) = &exprs {
            for (jj, &c) in idx.ai_column[..idx.n_key_col as usize].iter().enumerate() {
                if c != XN_EXPR {
                    continue;
                }
                if let Some(Some(c)) = x.a_col_expr.get(jj)
                    && sqlite3_expr_compare_skip(Some(e), Some(c), i_cursor) == 0
                {
                    return true;
                }
            }
        }
    }
    false
}

/// The collating-sequence name of `e` (`sqlite3ExprNNCollSeq(...)->zName`).
fn expr_nn_coll_name(p: &Parse, e: &Expr) -> Result<String> {
    Ok(sqlite3_expr_coll_seq(p, e)?.map_or_else(|| String::from("BINARY"), |c| c.name))
}

/// `wherePathMatchSubqueryOB` (subqueries area): the ORDER BY terms that
/// the ORDER BY of the subquery scanned by `lp` satisfies.
#[allow(clippy::too_many_arguments)]
fn where_path_match_subquery_ob(
    p: &Parse,
    lp: &WhereLoop,
    i_loop: usize,
    i_cur: i32,
    order_by: &ExprList,
    rev_mask: &mut Bitmask,
    ob_sat: &mut Bitmask,
    wctrl_flags: u16,
) -> Result<bool> {
    let sub_ob = lp.sub_order_by.as_ref().expect("subquery ORDER BY");
    let mut i_ob = 0usize;
    while maskbit(i_ob as i32) & *ob_sat != 0 {
        i_ob += 1;
    }
    let mut rev = 0u8;
    let mut j_sub = 0usize;
    while j_sub < sub_ob.a.len() && i_ob < order_by.a.len() {
        let item = &sub_ob.a[j_sub];
        if item.i_order_by_col == 0 {
            break;
        }
        let ob_expr = &order_by.a[i_ob].p_expr;
        if ob_expr.op != TK_COLUMN && ob_expr.op != TK_AGG_COLUMN {
            break;
        }
        if ob_expr.i_table != i_cur {
            break;
        }
        if ob_expr.i_column as i32 != item.i_order_by_col as i32 - 1 {
            break;
        }
        if !super::whereexpr::expr_coll_seq_match(p, ob_expr, &item.p_expr)? {
            break;
        }
        if wctrl_flags & WHERE_GROUPBY == 0 {
            let sf_ob = order_by.a[i_ob].sort_flags;
            let sf_sub = item.sort_flags;
            if sf_sub & KEYINFO_ORDER_BIGNULL != sf_ob & KEYINFO_ORDER_BIGNULL {
                break;
            }
            let rev_idx = sf_sub & KEYINFO_ORDER_DESC;
            if j_sub > 0 {
                if rev ^ rev_idx != sf_ob & KEYINFO_ORDER_DESC {
                    break;
                }
            } else {
                rev = rev_idx ^ (sf_ob & KEYINFO_ORDER_DESC);
                if rev != 0 {
                    if lp.ws_flags & WHERE_COROUTINE != 0 {
                        // Cannot run a co-routine in reverse order.
                        break;
                    }
                    *rev_mask |= maskbit(i_loop as i32);
                }
            }
        }
        *ob_sat |= maskbit(i_ob as i32);
        j_sub += 1;
        i_ob += 1;
    }
    Ok(j_sub > 0)
}

/// `wherePathSatisfiesOrderBy`: how many terms of `order_by` (an ORDER BY,
/// GROUP BY or DISTINCT list) the path `path` plus the loop `last` deliver
/// in order: `N > 0` terms, `0`, or `-1` (not known yet). Loops are
/// indices into `w.p_loops`; `nDistinctCol` and `WHERE_BIGNULL_SORT` are
/// recorded on them as in SQLite.
#[allow(clippy::too_many_arguments)]
fn where_path_satisfies_order_by(
    p: &Parse,
    w: &mut WhereInfo,
    order_by: &ExprList,
    path: &[usize],
    wctrl_flags: u16,
    n_loop: usize,
    last: usize,
    rev_mask: &mut Bitmask,
) -> Result<i8> {
    let n_order_by = order_by.a.len();
    if n_order_by > BMS as usize - 1 {
        return Ok(0);
    }
    let mut is_order_distinct = true;
    let ob_done: Bitmask = maskbit(n_order_by as i32) - 1;
    let mut ob_sat: Bitmask = 0;
    let mut order_distinct_mask: Bitmask = 0;
    let mut ready: Bitmask = 0;
    let mut eq_op_mask = WO_EQ | WO_IS | WO_ISNULL;
    if wctrl_flags & (WHERE_ORDERBY_LIMIT | WHERE_ORDERBY_MAX | WHERE_ORDERBY_MIN) != 0 {
        eq_op_mask |= WO_IN;
    }
    let mut prev: Option<usize> = None;
    let mut i_loop = 0usize;
    while is_order_distinct && ob_sat < ob_done && i_loop <= n_loop {
        if let Some(pl) = prev {
            ready |= w.p_loops[pl].mask_self;
        }
        let li = if i_loop < n_loop {
            let li = path[i_loop];
            if wctrl_flags & WHERE_ORDERBY_LIMIT != 0 {
                prev = Some(li);
                i_loop += 1;
                continue;
            }
            li
        } else {
            last
        };
        prev = Some(li);
        let lp = w.p_loops[li].clone();
        if lp.ws_flags & WHERE_VIRTUALTABLE != 0 {
            // Virtual-table area. `pWInfo->pOrderBy==pOrderBy`: every caller
            // passes the WhereInfo's ORDER BY except the DISTINCT check
            // (the result set, flags WHERE_DISTINCTBY).
            let same_ob = wctrl_flags != WHERE_DISTINCTBY;
            if lp.u_vtab.is_ordered != 0 && same_ob {
                ob_sat = ob_done;
            } else {
                // No further ORDER BY terms may be matched.
                is_order_distinct = false;
            }
            break;
        }
        let item = &w.p_tab_list.a[lp.i_tab as usize];
        let i_cur = item.i_cursor;
        let tab = item.p_tab.clone().expect("table");

        // ORDER BY terms that are columns of this loop's table constrained
        // by X IS NULL or X=? referencing outer loops only.
        for (i, ob) in order_by.a.iter().enumerate() {
            if maskbit(i as i32) & ob_sat != 0 {
                continue;
            }
            let e = sqlite3_expr_skip_collate_and_likely(&ob.p_expr);
            if e.op != TK_COLUMN && e.op != TK_AGG_COLUMN {
                continue;
            }
            if e.i_table != i_cur {
                continue;
            }
            let Some(k) = sqlite3_where_find_term(
                p,
                &w.wc,
                i_cur,
                i32::from(e.i_column),
                !ready,
                eq_op_mask,
                None,
            )?
            else {
                continue;
            };
            let t = &w.wc.a[k];
            if t.e_operator == WO_IN && !lp.a_l_term.contains(&t.uid) {
                continue;
            }
            if t.e_operator & (WO_EQ | WO_IS) != 0 && e.i_column >= 0 {
                let coll1 = expr_nn_coll_name(p, &ob.p_expr)?;
                let Some(coll2) = sqlite3_expr_compare_coll_seq(p, &t.p_expr)? else {
                    continue;
                };
                if !coll1.eq_ignore_ascii_case(&coll2.name) {
                    continue;
                }
                let aff_right = sqlite3_expr_affinity(t.p_expr.right());
                if aff_right != 0 && aff_right != sqlite3_expr_affinity(t.p_expr.left()) {
                    continue;
                }
            }
            ob_sat |= maskbit(i as i32);
        }

        if lp.ws_flags & WHERE_ONEROW == 0 {
            let p_index: Option<Rc<Index>>;
            let n_key_col: u16;
            let n_column: u16;
            if lp.ws_flags & WHERE_IPK != 0 {
                if lp.sub_order_by.is_some()
                    && where_path_match_subquery_ob(
                        p,
                        &lp,
                        i_loop,
                        i_cur,
                        order_by,
                        rev_mask,
                        &mut ob_sat,
                        wctrl_flags,
                    )?
                {
                    n_column = 0;
                    is_order_distinct = false;
                } else {
                    n_column = 1;
                }
                p_index = None;
                n_key_col = 1;
            } else {
                let Some(ix) = lp.p_index.clone() else {
                    return Ok(0);
                };
                if ix.b_unordered {
                    return Ok(0);
                }
                n_key_col = ix.n_key_col;
                n_column = ix.n_column;
                is_order_distinct = ix.is_unique() && lp.ws_flags & WHERE_SKIPSCAN == 0;
                p_index = Some(ix);
            }

            let mut rev = 0u8;
            let mut rev_set = false;
            let mut distinct_columns = false;
            for j in 0..n_column as usize {
                let mut b_once = true;
                if j < lp.n_eq as usize && j >= lp.n_skip as usize {
                    let k = tix(&w.wc, lp.a_l_term[j]);
                    let e_op = w.wc.a[k].e_operator;
                    if e_op & eq_op_mask != 0 {
                        if e_op & (WO_ISNULL | WO_IS) != 0 {
                            is_order_distinct = false;
                        }
                        continue;
                    } else if e_op & WO_IN != 0
                        && lp.a_l_term[j + 1..lp.n_eq as usize].iter().any(|&r| {
                            r != TERM_NONE
                                && super::wherecode::in_expr_key(&w.wc, r)
                                    == super::wherecode::in_expr_key(&w.wc, lp.a_l_term[j])
                        })
                    {
                        b_once = false;
                    }
                }

                // The table column and sort order of the j-th index column.
                let (i_column, rev_idx) = match &p_index {
                    Some(ix) => {
                        let mut c = ix.ai_column[j];
                        if c == tab.i_pkey {
                            c = XN_ROWID;
                        }
                        (c, ix.a_sort_order[j] & KEYINFO_ORDER_DESC)
                    }
                    None => (XN_ROWID, 0),
                };

                // An unconstrained column that might be NULL means that
                // this loop is not well-ordered (tag-20210426-1).
                if is_order_distinct {
                    if i_column >= 0
                        && j >= lp.n_eq as usize
                        && tab.a_col[i_column as usize].not_null == 0
                    {
                        is_order_distinct = false;
                    }
                    if i_column == XN_EXPR {
                        is_order_distinct = false;
                    }
                }

                // Find the ORDER BY term for the j-th index column.
                let mut is_match = false;
                let mut i = 0usize;
                while b_once && i < n_order_by {
                    if maskbit(i as i32) & ob_sat != 0 {
                        i += 1;
                        continue;
                    }
                    let e = sqlite3_expr_skip_collate_and_likely(&order_by.a[i].p_expr);
                    if wctrl_flags & (WHERE_GROUPBY | WHERE_DISTINCTBY) == 0 {
                        b_once = false;
                    }
                    if i_column >= XN_ROWID {
                        if (e.op != TK_COLUMN && e.op != TK_AGG_COLUMN)
                            || e.i_table != i_cur
                            || e.i_column != i_column
                        {
                            i += 1;
                            continue;
                        }
                    } else {
                        let ix = p_index.as_ref().expect("index");
                        let ix_expr = index_col_expr(p, ix, j);
                        if sqlite3_expr_compare_skip(Some(e), ix_expr.as_ref(), i_cur) != 0 {
                            i += 1;
                            continue;
                        }
                    }
                    if i_column != XN_ROWID {
                        let coll = expr_nn_coll_name(p, &order_by.a[i].p_expr)?;
                        let ix = p_index.as_ref().expect("index");
                        if !coll.eq_ignore_ascii_case(ix.coll_name(j)) {
                            i += 1;
                            continue;
                        }
                    }
                    if wctrl_flags & WHERE_DISTINCTBY != 0 {
                        w.p_loops[li].n_distinct_col = j as u16 + 1;
                    }
                    is_match = true;
                    break;
                }
                if is_match && wctrl_flags & WHERE_GROUPBY == 0 {
                    // The sort order must be compatible in an ORDER BY.
                    let sf = order_by.a[i].sort_flags & KEYINFO_ORDER_DESC;
                    if rev_set {
                        if (rev ^ rev_idx) != sf {
                            is_match = false;
                        }
                    } else {
                        rev = rev_idx ^ sf;
                        if rev != 0 {
                            *rev_mask |= maskbit(i_loop as i32);
                        }
                        rev_set = true;
                    }
                }
                if is_match && order_by.a[i].sort_flags & KEYINFO_ORDER_BIGNULL != 0 {
                    let ix_ok = match &p_index {
                        Some(ix) => {
                            j < n_key_col as usize || tab.has_rowid() || !ix.is_primary_key()
                        }
                        None => true,
                    };
                    if j == lp.n_eq as usize && ix_ok {
                        w.p_loops[li].ws_flags |= WHERE_BIGNULL_SORT;
                    } else {
                        is_match = false;
                    }
                }
                if is_match {
                    if i_column == XN_ROWID {
                        distinct_columns = true;
                    }
                    ob_sat |= maskbit(i as i32);
                } else {
                    if j < n_key_col as usize {
                        is_order_distinct = false;
                    }
                    break;
                }
            }
            if distinct_columns {
                is_order_distinct = true;
            }
        }

        // Mark off any other ORDER BY terms that reference this loop.
        if is_order_distinct {
            order_distinct_mask |= lp.mask_self;
            for (i, ob) in order_by.a.iter().enumerate() {
                if maskbit(i as i32) & ob_sat != 0 {
                    continue;
                }
                let m_term = sqlite3_where_expr_usage(&mut w.mask_set, Some(&ob.p_expr));
                if m_term == 0 && !sqlite3_expr_is_constant(&ob.p_expr) {
                    continue;
                }
                if m_term & !order_distinct_mask == 0 {
                    ob_sat |= maskbit(i as i32);
                }
            }
        }
        i_loop += 1;
    }
    if ob_sat == ob_done {
        return Ok(n_order_by as i8);
    }
    if !is_order_distinct {
        for i in (1..n_order_by).rev() {
            let m = maskbit(i as i32) - 1;
            if ob_sat & m == m {
                return Ok(i as i8);
            }
        }
        return Ok(0);
    }
    Ok(-1)
}

/// `whereSortingCost`: the cost of sorting `n_row` rows on `n_order_by`
/// keys of which the first `n_sorted` are already in order.
fn where_sorting_cost(w: &WhereInfo, mut n_row: LogEst, n_order_by: i32, n_sorted: i32) -> LogEst {
    let n_col = sqlite3_log_est(((w.n_select_cols + 59) / 30) as u64);
    let mut r_sort_cost = n_row + n_col;
    if n_sorted > 0 {
        r_sort_cost += sqlite3_log_est(((n_order_by - n_sorted) * 100 / n_order_by) as u64) - 66;
    }
    if w.wctrl_flags & WHERE_USE_LIMIT != 0 {
        r_sort_cost += 10;
        if n_sorted != 0 {
            r_sort_cost += 6;
        }
        if w.i_limit < n_row {
            n_row = w.i_limit;
        }
    } else if w.wctrl_flags & WHERE_WANT_DISTINCT != 0 && n_row > 10 {
        n_row -= 10;
    }
    r_sort_cost += est_log(n_row);
    r_sort_cost
}

/// `struct WherePath`.
#[derive(Clone, Default)]
struct WherePath {
    mask_loop: Bitmask,
    rev_loop: Bitmask,
    n_row: LogEst,
    r_cost: LogEst,
    r_unsort: LogEst,
    is_ordered: i8,
    a_loop: Vec<usize>,
}

/// `wherePathSolver`.
pub fn where_path_solver(p: &mut Parse, w: &mut WhereInfo, n_row_est: LogEst) -> Result<()> {
    let n_loop = w.levels.len();
    let mx_choice = if n_loop <= 1 {
        1
    } else if n_loop == 2 {
        5
    } else {
        compute_mx_choice(w)
    };
    let order_by = w.p_order_by.clone();
    let n_order_by = match &order_by {
        Some(ob) if n_row_est != 0 => ob.a.len(),
        _ => 0,
    };
    let mut a_sort_cost: Vec<LogEst> = vec![0; n_order_by];
    let mut a_from = vec![WherePath {
        n_row: p.n_query_loop.min(48),
        ..WherePath::default()
    }];
    if n_order_by != 0 {
        a_from[0].is_ordered = if n_loop > 0 { -1 } else { n_order_by as i8 };
    }
    let mut mx_cost: LogEst = 0;
    let mut mx_unsort: LogEst = 0;
    let mut mx_i = 0usize;
    for i_loop in 0..n_loop {
        let mut a_to: Vec<WherePath> = Vec::new();
        for from in &a_from {
            for li in 0..w.p_loops.len() {
                let lp = &w.p_loops[li];
                if lp.prereq & !from.mask_loop != 0 {
                    continue;
                }
                if lp.mask_self & from.mask_loop != 0 {
                    continue;
                }
                if lp.ws_flags & WHERE_AUTO_INDEX != 0 && from.n_row < 3 {
                    continue;
                }
                let mut r_unsort = lp.r_run + from.n_row;
                if lp.r_setup != 0 {
                    r_unsort = sqlite3_log_est_add(lp.r_setup, r_unsort);
                }
                r_unsort = sqlite3_log_est_add(r_unsort, from.r_unsort);
                let n_out = from.n_row + lp.n_out;
                let mask_new = from.mask_loop | lp.mask_self;
                let mut is_ordered = from.is_ordered;
                let rev_mask;
                if is_ordered < 0 {
                    let mut m = 0;
                    let ob = order_by.as_ref().expect("ORDER BY");
                    let flags = w.wctrl_flags;
                    is_ordered = where_path_satisfies_order_by(
                        p,
                        w,
                        ob,
                        &from.a_loop,
                        flags,
                        i_loop,
                        li,
                        &mut m,
                    )?;
                    rev_mask = m;
                } else {
                    rev_mask = from.rev_loop;
                }
                let r_cost;
                if is_ordered >= 0 && (is_ordered as usize) < n_order_by {
                    let k = is_ordered as usize;
                    if a_sort_cost[k] == 0 {
                        a_sort_cost[k] =
                            where_sorting_cost(w, n_row_est, n_order_by as i32, is_ordered as i32);
                    }
                    // TUNING: a small extra penalty for sorting.
                    r_cost = sqlite3_log_est_add(r_unsort, a_sort_cost[k]) + 3;
                } else {
                    r_cost = r_unsort;
                    // TUNING: a slight bias to no-sort plans.
                    r_unsort -= 2;
                }
                let lp = &w.p_loops[li];
                let mut jj = a_to
                    .iter()
                    .position(|t| {
                        t.mask_loop == mask_new
                            && (((t.is_ordered ^ is_ordered) as u8 & 0x80) == 0
                                || i_loop == n_loop - 1)
                    })
                    .unwrap_or(a_to.len());
                if jj >= a_to.len() {
                    if a_to.len() >= mx_choice
                        && (r_cost > mx_cost || (r_cost == mx_cost && r_unsort >= mx_unsort))
                    {
                        continue;
                    }
                    if a_to.len() < mx_choice {
                        jj = a_to.len();
                        a_to.push(WherePath::default());
                    } else {
                        jj = mx_i;
                    }
                } else {
                    let to = &a_to[jj];
                    if to.r_cost < r_cost
                        || (to.r_cost == r_cost && to.n_row < n_out)
                        || (to.r_cost == r_cost && to.n_row == n_out && to.r_unsort < r_unsort)
                        || (to.r_cost == r_cost
                            && to.n_row == n_out
                            && to.r_unsort == r_unsort
                            && where_loop_is_no_better(lp, &w.p_loops[to.a_loop[i_loop]]))
                    {
                        continue;
                    }
                }
                let to = &mut a_to[jj];
                to.mask_loop = mask_new;
                to.rev_loop = rev_mask;
                to.n_row = n_out;
                to.r_cost = r_cost;
                to.r_unsort = r_unsort;
                to.is_ordered = is_ordered;
                to.a_loop = from.a_loop[..i_loop].to_vec();
                to.a_loop.push(li);
                if a_to.len() >= mx_choice {
                    mx_i = 0;
                    mx_cost = a_to[0].r_cost;
                    mx_unsort = a_to[0].n_row;
                    for (j, t) in a_to.iter().enumerate().skip(1) {
                        if t.r_cost > mx_cost || (t.r_cost == mx_cost && t.r_unsort > mx_unsort) {
                            mx_cost = t.r_cost;
                            mx_unsort = t.r_unsort;
                            mx_i = j;
                        }
                    }
                }
            }
        }
        a_from = a_to;
    }
    if a_from.is_empty() {
        let msg = String::from("no query solution");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    let from = a_from.swap_remove(0);

    // SQLite runs these checks on the chosen path's loops, which it shares
    // with the levels: do them before the loops are copied into the levels.
    let (prefix, last) = if n_loop > 0 {
        (from.a_loop[..n_loop - 1].to_vec(), from.a_loop[n_loop - 1])
    } else {
        (Vec::new(), 0)
    };
    if w.wctrl_flags & WHERE_WANT_DISTINCT != 0
        && w.wctrl_flags & WHERE_DISTINCTBY == 0
        && w.e_distinct == WHERE_DISTINCT_NOOP
        && n_row_est != 0
    {
        let rs = w.p_result_set.clone().unwrap_or_default();
        let mut not_used = 0;
        let rc = where_path_satisfies_order_by(
            p,
            w,
            &rs,
            &prefix,
            WHERE_DISTINCTBY,
            n_loop - 1,
            last,
            &mut not_used,
        )?;
        if rc >= 0 && rc as usize == rs.a.len() {
            w.e_distinct = WHERE_DISTINCT_ORDERED;
        }
    }
    w.b_ordered_inner_loop = false;
    if let Some(ob) = &order_by {
        let n_ob = ob.a.len();
        w.n_ob_sat = from.is_ordered;
        if w.wctrl_flags & WHERE_DISTINCTBY != 0 {
            if from.is_ordered >= 0 && from.is_ordered as usize == n_ob {
                w.e_distinct = WHERE_DISTINCT_ORDERED;
            }
        } else {
            w.rev_mask = from.rev_loop;
            if w.n_ob_sat <= 0 {
                w.n_ob_sat = 0;
                if n_loop > 0 {
                    let ws_flags = w.p_loops[last].ws_flags;
                    if ws_flags & WHERE_ONEROW == 0
                        && ws_flags & (WHERE_IPK | WHERE_COLUMN_IN) != (WHERE_IPK | WHERE_COLUMN_IN)
                    {
                        let mut m = 0;
                        let rc = where_path_satisfies_order_by(
                            p,
                            w,
                            ob,
                            &prefix,
                            WHERE_ORDERBY_LIMIT,
                            n_loop - 1,
                            last,
                            &mut m,
                        )?;
                        if rc >= 0 && rc as usize == n_ob {
                            w.b_ordered_inner_loop = true;
                            w.rev_mask = m;
                        }
                    }
                }
            } else if n_loop > 0
                && w.n_ob_sat == 1
                && w.wctrl_flags & (WHERE_ORDERBY_MIN | WHERE_ORDERBY_MAX) != 0
            {
                w.b_ordered_inner_loop = true;
            }
        }
        if w.wctrl_flags & WHERE_SORTBYGROUP != 0
            && w.n_ob_sat >= 0
            && w.n_ob_sat as usize == n_ob
            && n_loop > 0
        {
            let mut rev_mask = 0;
            let n_order = where_path_satisfies_order_by(
                p,
                w,
                ob,
                &prefix,
                0,
                n_loop - 1,
                last,
                &mut rev_mask,
            )?;
            if n_order >= 0 && n_order as usize == n_ob {
                w.sorted = true;
                w.rev_mask = rev_mask;
            }
        }
    }

    for i_loop in 0..n_loop {
        let lp = w.p_loops[from.a_loop[i_loop]].clone();
        cov!(lp.ws_flags ^ ((i_loop as u32) << 26) ^ ((lp.i_tab as u32) << 29));
        let level = &mut w.levels[i_loop];
        level.i_from = lp.i_tab;
        level.i_tab_cur = w.p_tab_list.a[lp.i_tab as usize].i_cursor;
        level.w_loop = lp;
    }
    w.n_row_out = from.n_row;
    Ok(())
}

/// `whereInterstageHeuristic`: after the first solver run, disable the
/// unconstrained loops of every leading level that the first solution
/// drives with an equality constraint, so that the second (ORDER BY aware)
/// run keeps those constraints.
pub fn where_interstage_heuristic(w: &mut WhereInfo) {
    for i in 0..w.levels.len() {
        let p = &w.levels[i].w_loop;
        if p.ws_flags & WHERE_VIRTUALTABLE != 0 {
            // A vtab loop that uses no constraints is like a full scan;
            // one that does is treated like an index.
            if p.a_l_term.is_empty() {
                break;
            }
            continue;
        }
        if p.ws_flags & (WHERE_COLUMN_EQ | WHERE_COLUMN_NULL | WHERE_COLUMN_IN) != 0 {
            let i_tab = p.i_tab;
            for lp in &mut w.p_loops {
                if lp.i_tab != i_tab {
                    continue;
                }
                if lp.ws_flags & (WHERE_CONSTRAINT | WHERE_AUTO_INDEX) != 0 {
                    continue;
                }
                lp.prereq = Bitmask::MAX;
            }
        } else {
            break;
        }
    }
}

/// `whereShortCut`.
pub fn where_short_cut(p: &mut Parse, w: &mut WhereInfo) -> Result<bool> {
    if w.wctrl_flags & WHERE_OR_SUBCLAUSE != 0 {
        return Ok(false);
    }
    let item = &w.p_tab_list.a[0];
    let tab = item.p_tab.clone().expect("table");
    if tab.is_virtual() {
        return Ok(false);
    }
    if item.z_indexed_by.is_some() || item.not_indexed {
        return Ok(false);
    }
    let i_cur = item.i_cursor;
    let wc = &w.wc;
    let mut lp = WhereLoop::default();
    let (mut scan, mut t) = WhereScan::init(p, wc, i_cur, -1, WO_EQ | WO_IS, None)?;
    while let Some(k) = t {
        if wc.a[k].prereq_right == 0 {
            break;
        }
        t = scan.next(p, wc)?;
    }
    if let Some(k) = t {
        lp.ws_flags = WHERE_COLUMN_EQ | WHERE_IPK | WHERE_ONEROW;
        lp.a_l_term = vec![wc.a[k].uid];
        lp.n_eq = 1;
        lp.r_run = 33;
    } else {
        for ix in &tab.p_index {
            if !ix.is_unique() || ix.p_part_idx_where.is_some() || ix.n_key_col > 3 {
                continue;
            }
            let op_mask = if ix.uniq_not_null {
                WO_EQ | WO_IS
            } else {
                WO_EQ
            };
            let mut terms = Vec::new();
            for j in 0..ix.n_key_col as usize {
                let (mut s, mut tt) =
                    WhereScan::init(p, wc, i_cur, j as i32, op_mask, Some((ix, &tab)))?;
                while let Some(k) = tt {
                    if wc.a[k].prereq_right == 0 {
                        break;
                    }
                    tt = s.next(p, wc)?;
                }
                scan = s;
                match tt {
                    Some(k) => terms.push(wc.a[k].uid),
                    None => break,
                }
            }
            if terms.len() != ix.n_key_col as usize {
                continue;
            }
            lp.ws_flags = WHERE_COLUMN_EQ | WHERE_ONEROW | WHERE_INDEXED;
            if ix.is_covering || item.col_used & ix.col_not_idxed == 0 {
                lp.ws_flags |= WHERE_IDX_ONLY;
            }
            lp.n_eq = terms.len() as u16;
            lp.a_l_term = terms;
            lp.p_index = Some(ix.clone());
            lp.r_run = 39;
            break;
        }
    }
    if lp.ws_flags == 0 {
        return Ok(false);
    }
    lp.n_out = 1;
    lp.mask_self = 1;
    if scan.i_equiv() > 1 {
        lp.ws_flags |= WHERE_TRANSCONS;
    }
    w.levels[0].i_tab_cur = i_cur;
    w.levels[0].w_loop = lp;
    w.n_row_out = 1;
    if let Some(ob) = &w.p_order_by {
        w.n_ob_sat = ob.n_expr() as i8;
    }
    if w.wctrl_flags & WHERE_WANT_DISTINCT != 0 {
        w.e_distinct = WHERE_DISTINCT_UNIQUE;
    }
    cov!(w.levels[0].w_loop.ws_flags);
    Ok(true)
}

/// `whereOmitNoopJoin`.
pub fn where_omit_noop_join(w: &mut WhereInfo, mut not_ready: Bitmask) -> Bitmask {
    let mut tab_used = sqlite3_where_expr_list_usage(&mut w.mask_set, w.p_result_set.as_ref());
    if w.p_order_by.is_some() {
        tab_used |= sqlite3_where_expr_list_usage(&mut w.mask_set, w.p_order_by.as_ref());
    }
    let has_right_join = w.p_tab_list.a[0].jointype & JT_LTORJ != 0;
    let mut i = w.levels.len() - 1;
    while i >= 1 {
        let lp = &w.levels[i].w_loop;
        let item = &w.p_tab_list.a[lp.i_tab as usize];
        let skip = item.jointype & (JT_LEFT | JT_RIGHT) != JT_LEFT
            || (w.wctrl_flags & WHERE_WANT_DISTINCT == 0 && lp.ws_flags & WHERE_ONEROW == 0)
            || tab_used & lp.mask_self != 0
            || w.wc.a.iter().any(|t| {
                (t.prereq_all & lp.mask_self != 0
                    && (!t.p_expr.has(EP_OuterON) || t.p_expr.w_i_join != item.i_cursor))
                    || (has_right_join
                        && t.p_expr.has(EP_InnerON)
                        && t.p_expr.w_i_join == item.i_cursor)
            });
        if !skip {
            let mask_self = lp.mask_self;
            let m1 = maskbit(i as i32) - 1;
            w.rev_mask = (m1 & w.rev_mask) | ((w.rev_mask >> 1) & !m1);
            not_ready &= !mask_self;
            for t in &mut w.wc.a {
                if t.prereq_all & mask_self != 0 {
                    t.wt_flags |= TERM_CODED;
                    t.prereq_all = 0;
                }
            }
            w.levels.remove(i);
        }
        i -= 1;
    }
    not_ready
}

/// `sqlite3IndexBloomable`: the first `n` columns use BINARY.
pub fn index_bloomable(ix: &Index, n: usize) -> bool {
    (0..n).all(|i| ix.coll_name(i).eq_ignore_ascii_case("BINARY"))
}

/// `sqlite3WhereLoopBloomable`.
pub fn where_loop_bloomable(lp: &WhereLoop) -> bool {
    if lp.ws_flags & WHERE_IPK != 0 {
        return true;
    }
    if lp.ws_flags & WHERE_INDEXED == 0 {
        return false;
    }
    lp.p_index
        .as_ref()
        .is_some_and(|ix| index_bloomable(ix, lp.n_eq as usize))
}

/// `sqlite3LogEstToInt`.
pub fn sqlite3_log_est_to_int(x: LogEst) -> u64 {
    let mut n = (x % 10) as u64;
    let x = x / 10;
    if n >= 5 {
        n -= 2;
    } else if n >= 1 {
        n -= 1;
    }
    if x > 60 {
        return i64::MAX as u64;
    }
    if x >= 3 {
        (n + 8) << (x - 3)
    } else {
        (n + 8) >> (3 - x)
    }
}

/// `whereCheckIfBloomFilterIsUseful`: mark SEARCH loops into tables whose
/// size is known from `sqlite_stat1` and that are probed more often than
/// they have rows.
pub fn where_check_if_bloom_filter_is_useful(w: &mut WhereInfo) {
    let mut n_search: LogEst = 0;
    for i in 0..w.levels.len() {
        let req = WHERE_SELFCULL | WHERE_COLUMN_EQ;
        let i_tab = w.levels[i].w_loop.i_tab as usize;
        let tab = w.p_tab_list.a[i_tab].p_tab.clone().expect("table");
        if tab.tab_flags & TF_HAS_STAT1 == 0 {
            break;
        }
        let lp = &mut w.levels[i].w_loop;
        if i >= 1
            && lp.ws_flags & req == req
            && where_loop_bloomable(lp)
            && n_search > tab.n_row_log_est
        {
            lp.ws_flags |= WHERE_BLOOMFILTER;
            lp.ws_flags &= !WHERE_IDX_ONLY;
        }
        n_search += lp.n_out;
    }
}

/// `sqlite3ConstructBloomFilter`.
pub fn sqlite3_construct_bloom_filter(
    p: &mut Parse,
    w: &mut WhereInfo,
    i_level: usize,
    not_ready: Bitmask,
) -> Result<()> {
    cov!();
    // The filter is built from a scan of the table itself: no column is
    // read from an index or fixed by a partial index (Parse.pIdxEpr and
    // Parse.pIdxPartExpr are set aside).
    let saved_epr = core::mem::take(&mut p.wh.p_idx_epr);
    let saved_part = core::mem::take(&mut p.wh.p_idx_part_expr);
    let r = construct_bloom_filter(p, w, i_level, not_ready);
    p.wh.p_idx_epr = saved_epr;
    p.wh.p_idx_part_expr = saved_part;
    r
}

fn construct_bloom_filter(
    p: &mut Parse,
    w: &mut WhereInfo,
    mut i_level: usize,
    not_ready: Bitmask,
) -> Result<()> {
    let addr_once = p.v.add_op0(OP_Once);
    loop {
        wherecode::sqlite3_where_explain_bloom_filter(p, w, i_level);
        let addr_cont = p.make_label();
        let i_cur = w.levels[i_level].i_tab_cur;
        p.n_mem += 1;
        let reg_filter = p.n_mem;
        w.levels[i_level].reg_filter = reg_filter;
        let i_src = w.levels[i_level].i_from as usize;
        let tab = w.p_tab_list.a[i_src].p_tab.clone().expect("table");
        let sz = sqlite3_log_est_to_int(tab.n_row_log_est).clamp(10_000, 10_000_000);
        p.v.add_op2(OP_Blob, sz as i32, reg_filter);
        let addr_top = p.v.add_op1(OP_Rewind, i_cur);
        for k in 0..w.wc.a.len() {
            let t = &w.wc.a[k];
            if t.wt_flags & TERM_VIRTUAL == 0
                && expr_is_single_table_constraint(&t.p_expr, &w.p_tab_list, i_src)
            {
                let e = t.p_expr.clone();
                sqlite3_expr_if_false(p, &e, addr_cont, SQLITE_JUMPIFNULL)?;
            }
        }
        let lp = w.levels[i_level].w_loop.clone();
        if lp.ws_flags & WHERE_IPK != 0 {
            let r1 = p.get_temp_reg();
            p.v.add_op2(OP_Rowid, i_cur, r1);
            p.v.add_op4_int(OP_FilterAdd, reg_filter, 0, r1, 1);
            p.release_temp_reg(r1);
        } else {
            let idx = lp.p_index.clone().expect("index");
            let n = lp.n_eq as i32;
            let r1 = p.get_temp_range(n);
            for jj in 0..n {
                crate::vm::codegen::delete::sqlite3_expr_code_load_index_column(
                    p,
                    &idx,
                    &tab,
                    i_cur,
                    jj as usize,
                    r1 + jj,
                )?;
            }
            p.v.add_op4_int(OP_FilterAdd, reg_filter, 0, r1, n);
            p.release_temp_range(r1, n);
        }
        p.resolve_label(addr_cont);
        p.v.add_op2(OP_Next, i_cur, addr_top + 1);
        p.v.jump_here(addr_top);
        w.levels[i_level].w_loop.ws_flags &= !WHERE_BLOOMFILTER;
        loop {
            i_level += 1;
            if i_level >= w.levels.len() {
                break;
            }
            let item = &w.p_tab_list.a[w.levels[i_level].i_from as usize];
            if item.jointype & (JT_LEFT | JT_LTORJ) != 0 {
                continue;
            }
            let lp = &w.levels[i_level].w_loop;
            if lp.prereq & not_ready != 0 {
                continue;
            }
            if lp.ws_flags & (WHERE_BLOOMFILTER | WHERE_COLUMN_IN) == WHERE_BLOOMFILTER {
                break;
            }
        }
        if i_level >= w.levels.len() {
            break;
        }
    }
    p.v.jump_here(addr_once);
    Ok(())
}

/// `constructAutomaticIndex`.
pub fn construct_automatic_index(
    p: &mut Parse,
    w: &mut WhereInfo,
    not_ready: Bitmask,
    i_level: usize,
) -> Result<()> {
    cov!();
    let addr_init = p.v.add_op0(OP_Once);
    let i_from = w.levels[i_level].i_from as usize;
    let item = w.p_tab_list.a[i_from].clone();
    let tab = item.p_tab.clone().expect("table");
    let mut n_key_col = 0usize;
    let mut idx_cols: Bitmask = 0;
    let mut pk_cols: Bitmask = 0;
    let mut p_partial: Option<Expr> = None;
    let mut l_terms: Vec<TermRef> = Vec::new();
    for t in &w.wc.a {
        if t.wt_flags & TERM_VIRTUAL == 0
            && expr_is_single_table_constraint(&t.p_expr, &w.p_tab_list, i_from)
        {
            let d = t.p_expr.clone();
            p_partial = Some(match p_partial {
                None => d,
                Some(l) => Expr::pexpr(TK_AND, Some(l), Some(d)),
            });
        }
        if term_can_drive_index(t, &item, not_ready) {
            let i_col = t.left_column;
            let c_mask = if i_col >= BMS {
                maskbit(BMS - 1)
            } else {
                maskbit(i_col)
            };
            if idx_cols & c_mask == 0 {
                l_terms.push(t.uid);
                n_key_col += 1;
                idx_cols |= c_mask;
                // WITHOUT ROWID: the PRIMARY KEY columns keep each entry
                // unique when their collation is the PK's.
                if !tab.has_rowid()
                    && i_col < BMS - 1
                    && tab.a_col[i_col as usize].col_flags & COLFLAG_PRIMKEY != 0
                {
                    let pk = tab.pk_index().expect("WITHOUT ROWID PRIMARY KEY");
                    let x = sqlite3_expr_compare_coll_seq(p, &t.p_expr)?;
                    let mut b_ok = true;
                    if let Some(x) = x.filter(|c| !c.name.eq_ignore_ascii_case("BINARY")) {
                        for i_pk in 0..pk.n_key_col as usize {
                            if pk.ai_column[i_pk] as i32 == i_col
                                && !pk.coll_name(i_pk).eq_ignore_ascii_case(&x.name)
                            {
                                b_ok = false;
                                break;
                            }
                        }
                    }
                    if b_ok {
                        pk_cols |= c_mask;
                    }
                }
            }
        }
    }
    {
        let lp = &mut w.levels[i_level].w_loop;
        lp.n_eq = n_key_col as u16;
        lp.a_l_term = l_terms;
        lp.ws_flags = WHERE_COLUMN_EQ | WHERE_IDX_ONLY | WHERE_INDEXED | WHERE_AUTO_INDEX;
    }
    let mut extra_cols = if tab.tab_flags & crate::vm::codegen::subquery::TF_IsView != 0 {
        // IsView(pTable): a view or FROM-clause subquery.
        ALLBITS & !idx_cols
    } else {
        item.col_used & (!idx_cols | maskbit(BMS - 1))
    };
    let mut b_high_cols = item.col_used & maskbit(BMS - 1) != 0;
    if !tab.has_rowid() {
        // Every PRIMARY KEY column is in pkCols or extraCols (a key column
        // not in pkCols is added again, with BINARY collation).
        for (i, c) in tab.a_col.iter().enumerate() {
            if c.col_flags & COLFLAG_PRIMKEY == 0 {
                continue;
            }
            if i as i32 >= BMS - 1 {
                b_high_cols = true;
                break;
            }
            if pk_cols & maskbit(i as i32) != 0 {
                continue;
            }
            extra_cols |= maskbit(i as i32);
        }
    }
    let mx_bit_col = (BMS - 1).min(tab.n_col());
    for i in 0..mx_bit_col {
        if extra_cols & maskbit(i) != 0 {
            n_key_col += 1;
        }
    }
    if b_high_cols {
        n_key_col += (tab.n_col() - BMS + 1) as usize;
    }

    let mut ai_column: Vec<i16> = Vec::with_capacity(n_key_col + 1);
    let mut az_coll: Vec<Option<String>> = Vec::with_capacity(n_key_col + 1);
    let mut use_bloom_filter = true;
    idx_cols = 0;
    for t in &w.wc.a {
        if term_can_drive_index(t, &item, not_ready) {
            let i_col = t.left_column;
            let c_mask = if i_col >= BMS {
                maskbit(BMS - 1)
            } else {
                maskbit(i_col)
            };
            if idx_cols & c_mask == 0 {
                idx_cols |= c_mask;
                ai_column.push(i_col as i16);
                let coll = sqlite3_expr_compare_coll_seq(p, &t.p_expr)?;
                if coll
                    .as_ref()
                    .is_some_and(|c| !c.name.eq_ignore_ascii_case("BINARY"))
                {
                    use_bloom_filter = false;
                }
                az_coll.push(coll.map(|c| c.name.clone()));
            }
        }
    }
    for i in 0..mx_bit_col {
        if extra_cols & maskbit(i) != 0 {
            ai_column.push(i as i16);
            az_coll.push(None);
        }
    }
    if b_high_cols {
        for i in BMS - 1..tab.n_col() {
            ai_column.push(i as i16);
            az_coll.push(None);
        }
    }
    if tab.has_rowid() {
        ai_column.push(XN_ROWID);
        az_coll.push(None);
    }
    let n_column = ai_column.len();
    let mut col_not_idxed: u64 = 0;
    let _ = &mut col_not_idxed;
    let idx = Rc::new(Index {
        name: "auto-index".into(),
        table_name: tab.name.clone(),
        tnum: 0,
        a_sort_order: vec![0; n_column],
        ai_row_log_est: vec![0; n_column + 1],
        ai_column,
        az_coll,
        // sqlite3AllocateIndexObject: nKeyCol is nColumn-1.
        n_key_col: (n_column - 1) as u16,
        n_column: n_column as u16,
        on_error: OE_NONE,
        idx_type: SQLITE_IDXTYPE_APPDEF,
        uniq_not_null: false,
        is_covering: false,
        sz_idx_row: 0,
        p_part_idx_where: None,
        b_has_expr: false,
        a_col_expr: Vec::new(),
        has_stat1: false,
        col_not_idxed,
        b_unordered: false,
        no_skip_scan: false,
        b_no_query: core::cell::Cell::new(false),
    });
    w.levels[i_level].w_loop.p_index = Some(idx.clone());

    // explainAutomaticIndex: only for the scan status (never for EXPLAIN
    // QUERY PLAN, whose output predates it).
    let mut addr_exp = 0;
    if is_stmt_scanstatus(p) && p.explain != 2 {
        let cols: Vec<&str> = idx.ai_column[..idx.n_column as usize - 1]
            .iter()
            .map(|&c| tab.a_col[c as usize].name.as_str())
            .collect();
        addr_exp = sqlite3_vdbe_explain(
            p,
            0,
            alloc::format!(
                "CREATE AUTOMATIC INDEX ON {}({}){}",
                tab.name,
                cols.join(", "),
                if p_partial.is_some() {
                    " WHERE <expr>"
                } else {
                    ""
                }
            ),
        );
    }
    let i_idx_cur = p.n_tab;
    p.n_tab += 1;
    w.levels[i_level].i_idx_cur = i_idx_cur;
    p.v.add_op2(OP_OpenAutoindex, i_idx_cur, n_key_col as i32 + 1);
    sqlite3_vdbe_set_p4_key_info(p, &idx)?;
    p.v.comment(alloc::format!("for {}", tab.name));
    if use_bloom_filter {
        wherecode::sqlite3_where_explain_bloom_filter(p, w, i_level);
        p.n_mem += 1;
        w.levels[i_level].reg_filter = p.n_mem;
        p.v.add_op2(OP_Blob, 10000, p.n_mem);
    }

    let level = &w.levels[i_level];
    let mut addr_counter = 0;
    let addr_top = if item.via_coroutine {
        // Subqueries area: fill the index from the co-routine.
        let reg_yield = item.subq_reg_return;
        addr_counter = p.v.add_op2(OP_Integer, 0, 0);
        p.v.add_op3(OP_InitCoroutine, reg_yield, 0, item.subq_addr_fill_sub);
        let a = p.v.add_op1(OP_Yield, reg_yield);
        p.v.comment(alloc::format!("next row of {}", tab.name));
        a
    } else {
        p.v.add_op2(OP_Rewind, level.i_tab_cur, level.addr_halt)
    };
    let i_tab_cur = level.i_tab_cur;
    let mut i_continue = 0;
    if let Some(part) = &p_partial {
        i_continue = p.make_label();
        sqlite3_expr_if_false(p, part, i_continue, SQLITE_JUMPIFNULL)?;
        w.levels[i_level].w_loop.ws_flags |= WHERE_PARTIALIDX;
    }
    let reg_record = p.get_temp_reg();
    let reg_base =
        sqlite3_generate_index_key(p, &idx, &tab, i_tab_cur, reg_record, false, None, 0)?;
    let level = &w.levels[i_level];
    if level.reg_filter != 0 {
        p.v.add_op4_int(
            OP_FilterAdd,
            level.reg_filter,
            0,
            reg_base,
            level.w_loop.n_eq as i32,
        );
    }
    let here = p.v.current_addr();
    sqlite3_vdbe_scan_status_counters(p, addr_exp, addr_exp, here);
    p.v.add_op2(OP_IdxInsert, i_idx_cur, reg_record);
    p.v.change_p5(crate::vm::vdbe::OPFLAG_USESEEKRESULT);
    if p_partial.is_some() {
        p.resolve_label(i_continue);
    }
    if item.via_coroutine {
        p.v.change_p2(addr_counter, reg_base + n_key_col as i32);
        super::translate_column_to_copy(p, addr_top, i_tab_cur, item.subq_reg_result, i_idx_cur);
        p.v.goto(addr_top);
        w.p_tab_list.a[i_from].via_coroutine = false;
        p.v.jump_here(addr_top);
    } else {
        p.v.add_op2(OP_Next, i_tab_cur, addr_top + 1);
        p.v.change_p5(SQLITE_STMTSTATUS_AUTOINDEX);
        if item.jointype & JT_LEFT != 0 {
            p.v.jump_here(addr_top);
        }
    }
    p.release_temp_reg(reg_record);
    p.v.jump_here(addr_init);
    sqlite3_vdbe_scan_status_range(p, addr_exp, addr_exp, -1);
    Ok(())
}

// ---------------------------------------------------------------------
// Partial indexes and indexes on expressions.
// ---------------------------------------------------------------------

/// `pIdx->bHasVCol`: some key column is a VIRTUAL generated column.
pub fn index_has_vcol(tab: &Table, ix: &Index) -> bool {
    ix.ai_column
        .iter()
        .any(|&j| j >= 0 && tab.a_col[j as usize].col_flags & COLFLAG_VIRTUAL != 0)
}

/// `exprImpliesNotNull`.
fn expr_implies_not_null(p: &Expr, nn: &Expr, i_tab: i32, seen_not: bool) -> bool {
    if sqlite3_expr_compare(Some(p), Some(nn), i_tab) == 0 {
        return nn.op != TK_NULL;
    }
    match p.op {
        TK_IN => {
            if seen_not && p.x_select.is_some() {
                return false;
            }
            expr_implies_not_null(p.left(), nn, i_tab, true)
        }
        TK_BETWEEN => {
            if seen_not {
                return false;
            }
            let l = p.x_list.as_ref().expect("BETWEEN bounds");
            expr_implies_not_null(&l.a[0].p_expr, nn, i_tab, true)
                || expr_implies_not_null(&l.a[1].p_expr, nn, i_tab, true)
                || expr_implies_not_null(p.left(), nn, i_tab, true)
        }
        TK_EQ | TK_NE | TK_LT | TK_LE | TK_GT | TK_GE | TK_PLUS | TK_MINUS | TK_BITOR
        | TK_LSHIFT | TK_RSHIFT | TK_CONCAT | TK_STAR | TK_REM | TK_BITAND | TK_SLASH => {
            let seen_not = seen_not || !matches!(p.op, TK_STAR | TK_REM | TK_BITAND | TK_SLASH);
            if expr_implies_not_null(p.right(), nn, i_tab, seen_not) {
                return true;
            }
            expr_implies_not_null(p.left(), nn, i_tab, seen_not)
        }
        TK_SPAN | TK_COLLATE | TK_UPLUS | TK_UMINUS => {
            expr_implies_not_null(p.left(), nn, i_tab, seen_not)
        }
        TK_TRUTH => {
            if seen_not || p.op2 != TK_IS {
                return false;
            }
            expr_implies_not_null(p.left(), nn, i_tab, true)
        }
        TK_BITNOT | TK_NOT => expr_implies_not_null(p.left(), nn, i_tab, true),
        _ => false,
    }
}

/// `sqlite3ExprIsNotTrue`.
fn expr_is_not_true(e: &Expr) -> bool {
    if e.op == TK_NULL {
        return true;
    }
    if e.op == TK_TRUEFALSE && !sqlite3_expr_truth_value(e) {
        return true;
    }
    expr_is_integer(e) == Some(0)
}

/// `sqlite3ExprIsIIF`.
fn expr_is_iif(e: &Expr) -> bool {
    if e.op == TK_FUNCTION {
        let z = e.u_token.as_deref().unwrap_or("");
        if !z.starts_with(['i', 'I']) {
            return false;
        }
        let Some(l) = &e.x_list else { return false };
        let Some(def) = crate::vm::codegen::func::sqlite3_find_function(z, l.n_expr()) else {
            return false;
        };
        if def.func_flags & crate::vm::codegen::func::SQLITE_FUNC_INLINE == 0
            || def.i_arg != crate::vm::codegen::func::INLINEFUNC_iif
        {
            return false;
        }
    } else if e.op == TK_CASE {
        if e.p_left.is_some() {
            return false;
        }
    } else {
        return false;
    }
    let Some(l) = &e.x_list else { return false };
    l.n_expr() == 2 || (l.n_expr() == 3 && expr_is_not_true(&l.a[2].p_expr))
}

/// `sqlite3ExprImpliesExpr`: `e1` true proves `e2` true (columns of `e2`
/// with `iTable < 0` stand for cursor `i_tab`).
pub fn sqlite3_expr_implies_expr(e1: &Expr, e2: &Expr, i_tab: i32) -> bool {
    if sqlite3_expr_compare(Some(e1), Some(e2), i_tab) == 0 {
        return true;
    }
    if e2.op == TK_OR
        && (sqlite3_expr_implies_expr(e1, e2.left(), i_tab)
            || sqlite3_expr_implies_expr(e1, e2.right(), i_tab))
    {
        return true;
    }
    if e2.op == TK_NOTNULL && expr_implies_not_null(e1, e2.left(), i_tab, false) {
        return true;
    }
    if expr_is_iif(e1) {
        let a0 = &e1.x_list.as_ref().expect("iif arguments").a[0].p_expr;
        return sqlite3_expr_implies_expr(a0, e2, i_tab);
    }
    false
}

/// `whereUsablePartialIndex`.
fn where_usable_partial_index(i_tab: i32, jointype: u8, wc: &WhereClause, mut w: &Expr) -> bool {
    if jointype & JT_LTORJ != 0 {
        return false;
    }
    while w.op == TK_AND {
        if !where_usable_partial_index(i_tab, jointype, wc, w.left()) {
            return false;
        }
        w = w.right();
    }
    wc.a.iter().any(|t| {
        let e = &t.p_expr;
        (!e.has(EP_OuterON) || e.w_i_join == i_tab)
            && (jointype & JT_OUTER == 0 || e.has(EP_OuterON))
            && sqlite3_expr_implies_expr(e, w, i_tab)
            && !sqlite3_expr_implies_expr(e, w, -1)
            && t.wt_flags & TERM_VNULL == 0
    })
}

/// The `column = constant` terms of a partial index's WHERE clause that
/// `wherePartIdxExpr` uses: `(column, constant, column affinity)`, in the
/// order the C recursion visits them.
fn part_idx_const_terms(
    p: &Parse,
    tab: &Table,
    part: &Expr,
    out: &mut Vec<(i16, Expr, u8)>,
) -> Result<()> {
    let mut part = part;
    if part.op == TK_AND {
        part_idx_const_terms(p, tab, part.right(), out)?;
        part = part.left();
    }
    if part.op != TK_EQ && part.op != TK_IS {
        return Ok(());
    }
    let left = part.left();
    let right = part.right();
    if left.op != TK_COLUMN || !sqlite3_expr_is_constant(right) {
        return Ok(());
    }
    let coll = sqlite3_expr_compare_coll_seq(p, part)?;
    if !coll
        .as_ref()
        .is_none_or(|c| c.name.eq_ignore_ascii_case("BINARY"))
    {
        return Ok(());
    }
    if left.i_column < 0 {
        return Ok(());
    }
    let aff_left = tab.a_col[left.i_column as usize].affinity;
    if aff_left < SQLITE_AFF_TEXT {
        return Ok(());
    }
    let aff_right = sqlite3_expr_affinity(right);
    if aff_right != 0 && aff_right != aff_left {
        return Ok(());
    }
    out.push((left.i_column, right.clone(), aff_left));
    Ok(())
}

/// `wherePartIdxExpr` for the covering-index check (`pMask`): clear the
/// bits of the columns the partial index's WHERE clause fixes to a constant.
fn where_part_idx_expr_mask(p: &Parse, tab: &Table, part: &Expr, m: &mut Bitmask) -> Result<()> {
    let mut terms = Vec::new();
    part_idx_const_terms(p, tab, part, &mut terms)?;
    for (i_col, _, _) in terms {
        if (i_col as i32) < BMS - 1 {
            *m &= !maskbit(i_col as i32);
        }
    }
    Ok(())
}

/// `wherePartIdxExpr` for a loop driven by partial index `ix` (cursor
/// `i_idx_cur`): the columns its WHERE clause fixes to a constant are coded
/// as that constant (`Parse.pIdxPartExpr`).
pub fn where_part_idx_expr(
    p: &mut Parse,
    ix: &Index,
    tab: &Table,
    i_idx_cur: i32,
    item: &SrcItem,
) -> Result<()> {
    let Some(part) = index_exprs(p, ix).and_then(|x| x.p_part_idx_where.clone()) else {
        return Ok(());
    };
    let mut terms = Vec::new();
    part_idx_const_terms(p, tab, &part, &mut terms)?;
    let b_null_row = item.jointype & (JT_LEFT | JT_LTORJ) != 0;
    for (i_col, right, aff) in terms {
        let e = if tab.tab_flags & TF_STRICT != 0 {
            let col = &tab.a_col[i_col as usize];
            let mut c = Expr::pexpr(TK_CAST, Some(right), None);
            c.u_token = Some(col.z_type.clone().unwrap_or_default());
            c
        } else {
            right
        };
        p.wh.p_idx_part_expr.push(IndexedExpr {
            p_expr: e,
            i_data_cur: item.i_cursor,
            i_idx_cur,
            i_idx_col: i32::from(i_col),
            b_maybe_null_row: b_null_row,
            aff,
            z_idx_name: ix.name.clone(),
        });
    }
    Ok(())
}

/// `whereAddIndexedExpr`: the expressions of index `ix` (cursor
/// `i_idx_cur`) are read from the index (`Parse.pIdxEpr`).
pub fn where_add_indexed_expr(
    p: &mut Parse,
    ix: &Index,
    tab: &Table,
    i_idx_cur: i32,
    item: &SrcItem,
) -> Result<()> {
    let exprs = index_exprs(p, ix);
    for i in 0..ix.n_column as usize {
        let j = ix.ai_column[i];
        let (e, aff) = if j == XN_EXPR {
            match exprs
                .as_ref()
                .and_then(|x| x.a_col_expr.get(i).cloned().flatten())
            {
                Some(e) => {
                    let aff = sqlite3_expr_affinity(&e);
                    (e, aff)
                }
                // load_index_exprs resolved every index of the FROM terms.
                None => {
                    return Err(crate::vm::codegen::internal_error(
                        "unresolved index expression",
                    ));
                }
            }
        } else if j >= 0 && tab.a_col[j as usize].col_flags & COLFLAG_VIRTUAL != 0 {
            let col_aff = tab.a_col[j as usize].affinity;
            let e = crate::vm::codegen::generated::sqlite3_column_gen_expr(p, tab, j as usize)?;
            // The index affinity string does not distinguish REAL from the
            // other numeric affinities, so check for that mismatch here.
            if (col_aff == SQLITE_AFF_REAL) != (sqlite3_expr_affinity(&e) == SQLITE_AFF_REAL) {
                continue;
            }
            // CAST(x AS NUMERIC) leaves a large REAL value unchanged, but
            // storing that value in the column converts it to INTEGER.
            let x = sqlite3_expr_skip_collate_and_likely(&e);
            if x.op == TK_CAST && sqlite3_expr_affinity(x) == SQLITE_AFF_NUMERIC {
                continue;
            }
            (e, col_aff)
        } else {
            continue;
        };
        if sqlite3_expr_is_constant(&e) {
            continue;
        }
        let aff = aff.clamp(SQLITE_AFF_BLOB, SQLITE_AFF_NUMERIC);
        p.wh.p_idx_epr.push(IndexedExpr {
            p_expr: e,
            i_data_cur: item.i_cursor,
            i_idx_cur,
            i_idx_col: i as i32,
            b_maybe_null_row: item.jointype & (JT_LEFT | JT_LTORJ | JT_RIGHT) != 0,
            aff,
            z_idx_name: ix.name.clone(),
        });
    }
    Ok(())
}

/// `struct CoveringIndexCheck` and the `whereIsCoveringIndex` walker.
struct CoveringIndexCheck<'a> {
    idx: &'a Index,
    exprs: Option<Rc<IndexExprs>>,
    i_tab_cur: i32,
    /// The terms of `pWC` (as nodes of the SELECT tree), when `pIdx` is a
    /// partial index whose implied terms are ignored.
    terms: Vec<*const Expr>,
    b_expr: bool,
    b_unidx: bool,
}

impl CoveringIndexCheck<'_> {
    /// `whereTermImpliedByPartialIndex`.
    fn term_implied_by_partial_index(&self, e: &Expr) -> bool {
        if !self.terms.contains(&(e as *const Expr)) {
            return false;
        }
        let Some(part) = self
            .exprs
            .as_ref()
            .and_then(|x| x.p_part_idx_where.as_ref())
        else {
            return false;
        };
        // The walk is over the select's own WHERE clause, whose terms
        // exprAnalyze did not commute (the C tree shares the nodes): a
        // `constant = column` term is also tried as `column = constant`.
        let commuted = (matches!(e.op, TK_EQ | TK_IS | TK_NE) || (TK_GT..=TK_GE).contains(&e.op))
            .then_some((e.p_left.as_deref(), e.p_right.as_deref()))
            .and_then(|(l, r)| Some((l?, r?)))
            .filter(|(l, r)| {
                r.op == TK_COLUMN
                    && r.i_table == self.i_tab_cur
                    && !(l.op == TK_COLUMN && l.i_table == self.i_tab_cur)
            })
            .map(|_| {
                let mut c = e.clone();
                core::mem::swap(&mut c.p_left, &mut c.p_right);
                if c.op >= TK_GT {
                    c.op = ((c.op - TK_GT) ^ 2) + TK_GT;
                }
                c
            });
        let implied = |e: &Expr| {
            let mut part = part;
            while part.op == TK_AND {
                if sqlite3_expr_compare(Some(e), Some(part.right()), self.i_tab_cur) == 0 {
                    return true;
                }
                part = part.left();
            }
            sqlite3_expr_compare(Some(e), Some(part), self.i_tab_cur) == 0
        };
        implied(e) || commuted.as_ref().is_some_and(implied)
    }

    /// `exprIsCoveredByIndex`.
    fn expr_is_covered_by_index(&self, e: &Expr) -> bool {
        let Some(x) = &self.exprs else { return false };
        (0..self.idx.n_column as usize).any(|i| {
            self.idx.ai_column[i] == XN_EXPR
                && x.a_col_expr
                    .get(i)
                    .and_then(|c| c.as_ref())
                    .is_some_and(|c| sqlite3_expr_compare(Some(e), Some(c), self.i_tab_cur) == 0)
        })
    }

    /// `sqlite3WalkExpr` with `whereIsCoveringIndexWalkCallback`: true to
    /// abort.
    fn walk_expr(&mut self, e: &Expr) -> bool {
        if !self.terms.is_empty() && self.term_implied_by_partial_index(e) {
            return false;
        }
        if e.op == TK_COLUMN || e.op == TK_AGG_COLUMN {
            if e.i_table == self.i_tab_cur
                && !self.idx.ai_column[..self.idx.n_column as usize].contains(&e.i_column)
            {
                self.b_unidx = true;
                return true;
            }
        } else if self.idx.b_has_expr && self.expr_is_covered_by_index(e) {
            self.b_expr = true;
            return false;
        }
        if e.y_win.is_some() {
            // Window definitions are not walked by this port: assume the
            // worst (always safe).
            self.b_unidx = true;
            return true;
        }
        if let Some(l) = &e.p_left
            && self.walk_expr(l)
        {
            return true;
        }
        if let Some(r) = &e.p_right
            && self.walk_expr(r)
        {
            return true;
        }
        if let Some(s) = &e.x_select {
            return self.walk_select(s);
        }
        if let Some(l) = &e.x_list {
            return self.walk_list(l);
        }
        false
    }

    fn walk_list(&mut self, l: &ExprList) -> bool {
        l.a.iter().any(|it| self.walk_expr(&it.p_expr))
    }

    /// `sqlite3WalkSelect` (`sqlite3SelectWalkNoop`).
    fn walk_select(&mut self, s: &Select) -> bool {
        let mut s = Some(s);
        while let Some(x) = s {
            if self.walk_list(&x.p_e_list)
                || x.p_where.as_ref().is_some_and(|e| self.walk_expr(e))
                || x.p_group_by.as_ref().is_some_and(|l| self.walk_list(l))
                || x.p_having.as_ref().is_some_and(|e| self.walk_expr(e))
                || x.p_order_by.as_ref().is_some_and(|l| self.walk_list(l))
                || x.p_limit.as_ref().is_some_and(|(l, o)| {
                    self.walk_expr(l) || o.as_ref().is_some_and(|o| self.walk_expr(o))
                })
            {
                return true;
            }
            for item in &x.p_src.a {
                if let Some(sub) = &item.p_select
                    && self.walk_select(sub)
                {
                    return true;
                }
                // sqlite3WalkSelectFrom: a table-valued function's arguments.
                if let Some(args) = &item.func_args
                    && self.walk_list(args)
                {
                    return true;
                }
            }
            s = x.p_prior.as_deref();
        }
        false
    }
}

/// The nodes of the SELECT tree that are the terms `sqlite3WhereSplit`
/// makes of `e` (after `sqlite3ExprSkipCollateAndLikely`): C compares
/// `pWC->a[i].pExpr` with tree nodes by address.
fn where_term_nodes(e: &Expr, out: &mut Vec<*const Expr>) {
    let e2 = sqlite3_expr_skip_collate_and_likely(e);
    if e2.op != TK_AND {
        out.push(e2 as *const Expr);
    } else {
        if let Some(l) = &e2.p_left {
            where_term_nodes(l, out);
        }
        if let Some(r) = &e2.p_right {
            where_term_nodes(r, out);
        }
    }
}

impl Builder<'_> {
    /// `whereUsablePartialIndex` for index `ix` of FROM term `item`.
    fn where_usable_partial_index(
        &self,
        wc: &WhereClause,
        item: &SrcItem,
        ix: &Index,
    ) -> Result<bool> {
        let Some(part) = index_exprs(self.p, ix).and_then(|x| x.p_part_idx_where.clone()) else {
            // Called for partial indexes, resolved by load_index_exprs.
            return Err(crate::vm::codegen::internal_error(
                "unresolved partial index WHERE",
            ));
        };
        Ok(where_usable_partial_index(
            item.i_cursor,
            item.jointype,
            wc,
            &part,
        ))
    }

    /// `whereIsCoveringIndex`: 0, `WHERE_IDX_ONLY` or `WHERE_EXPRIDX`.
    fn where_is_covering_index(
        &self,
        idx: &Index,
        i_tab_cur: i32,
        pwc: Option<&WhereClause>,
    ) -> u32 {
        let Some(sel) = self.p_select else {
            return 0;
        };
        if !idx.b_has_expr
            && pwc.is_none()
            && idx.ai_column[..idx.n_column as usize]
                .iter()
                .all(|&c| (c as i32) < BMS - 1)
        {
            return 0;
        }
        let mut terms = Vec::new();
        if pwc.is_some()
            && let Some(e) = &sel.p_where
        {
            where_term_nodes(e, &mut terms);
        }
        let mut ck = CoveringIndexCheck {
            idx,
            exprs: index_exprs(self.p, idx),
            i_tab_cur,
            terms,
            b_expr: false,
            b_unidx: false,
        };
        ck.walk_select(sel);
        if ck.b_unidx {
            0
        } else if ck.b_expr {
            WHERE_EXPRIDX
        } else {
            WHERE_IDX_ONLY
        }
    }
}
