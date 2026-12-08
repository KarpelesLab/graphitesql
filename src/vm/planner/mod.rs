//! The query planner: `WhereInfo`/`WhereLoop`/`WhereTerm` (whereInt.h) and
//! where.c / wherecode.c / whereexpr.c.
//!
//! This is the single-table subset of the planner: `sqlite3WhereBegin`
//! splits the WHERE clause into terms (`sqlite3WhereSplit` +
//! `exprAnalyze`), enumerates the access paths of `whereLoopAddBtree` /
//! `whereLoopAddBtreeIndex` with SQLite's cost model (no `sqlite_stat1`),
//! keeps them with `whereLoopInsert`, picks the cheapest as
//! `wherePathSolver` does for one table, and codes the loop with
//! `sqlite3WhereCodeOneLoopStart`; `sqlite3WhereEnd` closes it and rewrites
//! table-cursor reads to the index cursor.
//!
//! Not ported yet (the statement falls back with `Unsupported`): joins,
//! OR / BETWEEN / IN / LIKE term analysis, transitive (`WO_EQUIV`)
//! constraints, ORDER BY satisfaction, skip-scan, automatic indexes, stat1.

use crate::error::{Error, Result};
use crate::vm::codegen::Parse;
use crate::vm::codegen::build::sqlite3_vdbe_set_p4_key_info;
use crate::vm::codegen::build::{add_affinity_op, sqlite3_index_affinity_str, sqlite3_open_table};
use crate::vm::codegen::expr::*;
use crate::vm::codegen::tree::*;
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::{OPFLAG_FORDELETE, OPFLAG_SEEKEQ, SQLITE_STMTSTATUS_FULLSCAN_STEP};
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

/// `WO_IN`.
pub const WO_IN: u16 = 0x0001;
/// `WO_EQ`.
pub const WO_EQ: u16 = 0x0002;
/// `WO_LT`.
pub const WO_LT: u16 = WO_EQ << (TK_LT - TK_EQ);
/// `WO_LE`.
pub const WO_LE: u16 = WO_EQ << (TK_LE - TK_EQ);
/// `WO_GT`.
pub const WO_GT: u16 = WO_EQ << (TK_GT - TK_EQ);
/// `WO_GE`.
pub const WO_GE: u16 = WO_EQ << (TK_GE - TK_EQ);
/// `WO_IS`.
pub const WO_IS: u16 = 0x0080;
/// `WO_ISNULL`.
pub const WO_ISNULL: u16 = 0x0100;
/// `WO_EQUIV`.
pub const WO_EQUIV: u16 = 0x0800;
/// `WO_ALL`.
pub const WO_ALL: u16 = 0x3fff;

/// `WHERE_COLUMN_EQ`.
pub const WHERE_COLUMN_EQ: u32 = 0x0000_0001;
/// `WHERE_COLUMN_RANGE`.
pub const WHERE_COLUMN_RANGE: u32 = 0x0000_0002;
/// `WHERE_COLUMN_IN`.
pub const WHERE_COLUMN_IN: u32 = 0x0000_0004;
/// `WHERE_COLUMN_NULL`.
pub const WHERE_COLUMN_NULL: u32 = 0x0000_0008;
/// `WHERE_CONSTRAINT`.
pub const WHERE_CONSTRAINT: u32 = 0x0000_000f;
/// `WHERE_TOP_LIMIT`.
pub const WHERE_TOP_LIMIT: u32 = 0x0000_0010;
/// `WHERE_BTM_LIMIT`.
pub const WHERE_BTM_LIMIT: u32 = 0x0000_0020;
/// `WHERE_IDX_ONLY`.
pub const WHERE_IDX_ONLY: u32 = 0x0000_0040;
/// `WHERE_IPK`.
pub const WHERE_IPK: u32 = 0x0000_0100;
/// `WHERE_INDEXED`.
pub const WHERE_INDEXED: u32 = 0x0000_0200;
/// `WHERE_ONEROW`.
pub const WHERE_ONEROW: u32 = 0x0000_1000;
/// `WHERE_UNQ_WANTED`.
pub const WHERE_UNQ_WANTED: u32 = 0x0001_0000;

/// `TERM_VIRTUAL`.
pub const TERM_VIRTUAL: u16 = 0x0002;
/// `TERM_CODED`.
pub const TERM_CODED: u16 = 0x0004;
/// `TERM_VNULL`.
pub const TERM_VNULL: u16 = 0x0080;
/// `TERM_IS`.
pub const TERM_IS: u16 = 0x0800;

/// `WHERE_ONEPASS_DESIRED`.
pub const WHERE_ONEPASS_DESIRED: u16 = 0x0004;
/// `WHERE_ONEPASS_MULTIROW`.
pub const WHERE_ONEPASS_MULTIROW: u16 = 0x0008;
/// `WHERE_DUPLICATES_OK`.
pub const WHERE_DUPLICATES_OK: u16 = 0x0010;
/// `WHERE_WANT_DISTINCT`.
pub const WHERE_WANT_DISTINCT: u16 = 0x0100;
/// `WHERE_USE_LIMIT`.
pub const WHERE_USE_LIMIT: u16 = 0x4000;

/// `ONEPASS_OFF`.
pub const ONEPASS_OFF: u8 = 0;
/// `ONEPASS_SINGLE`.
pub const ONEPASS_SINGLE: u8 = 1;
/// `ONEPASS_MULTI`.
pub const ONEPASS_MULTI: u8 = 2;

/// `XN_ROWID` as an `i32` column number.
const XN_ROWID_I: i32 = -1;

/// One term of the WHERE clause (`struct WhereTerm`).
#[derive(Debug, Clone)]
pub struct WhereTerm {
    /// `pExpr` (owned: `exprCommute` may rewrite it in place).
    pub p_expr: Expr,
    /// `truthProb`.
    pub truth_prob: LogEst,
    /// `wtFlags` (`TERM_*`).
    pub wt_flags: u16,
    /// `eOperator` (`WO_*`).
    pub e_operator: u16,
    /// `leftCursor`.
    pub left_cursor: i32,
    /// `u.x.leftColumn`.
    pub left_column: i32,
    /// `prereqRight`.
    pub prereq_right: u64,
    /// `prereqAll`.
    pub prereq_all: u64,
}

/// `struct WhereClause` (`op == TK_AND`).
#[derive(Debug, Clone, Default)]
pub struct WhereClause {
    /// `a[]` (`nTerm` is `a.len()`).
    pub a: Vec<WhereTerm>,
    /// `nBase`: terms from the original expression (not virtual).
    pub n_base: usize,
}

/// `struct WhereLoop` (btree loops only).
#[derive(Debug, Clone, Default)]
pub struct WhereLoop {
    /// `wsFlags`.
    pub ws_flags: u32,
    /// `u.btree.nEq`.
    pub n_eq: u16,
    /// `u.btree.nBtm`.
    pub n_btm: u16,
    /// `u.btree.nTop`.
    pub n_top: u16,
    /// `u.btree.pIndex`; `None` for the rowid pseudo-index (`sPk`).
    pub p_index: Option<Rc<Index>>,
    /// `aLTerm[]`: indexes into `WhereClause.a`.
    pub a_l_term: Vec<usize>,
    /// `rSetup`.
    pub r_setup: LogEst,
    /// `rRun`.
    pub r_run: LogEst,
    /// `nOut`.
    pub n_out: LogEst,
}

/// `struct WhereLevel`.
#[derive(Debug, Clone, Default)]
pub struct WhereLevel {
    /// `iTabCur`.
    pub i_tab_cur: i32,
    /// `iIdxCur`.
    pub i_idx_cur: i32,
    /// `addrBrk`.
    pub addr_brk: i32,
    /// `addrNxt`.
    pub addr_nxt: i32,
    /// `addrCont`.
    pub addr_cont: i32,
    /// `addrHalt`.
    pub addr_halt: i32,
    /// `addrBody`.
    pub addr_body: i32,
    /// `op`: the loop-closing opcode (`OP_Next`, `OP_Prev`, `OP_Noop`).
    pub op: u8,
    /// `p1`.
    pub p1: i32,
    /// `p2`.
    pub p2: i32,
    /// `p3`.
    pub p3: i32,
    /// `p5`.
    pub p5: u16,
    /// `notReady`.
    pub not_ready: u64,
    /// `pWLoop`.
    pub w_loop: WhereLoop,
}

/// `struct WhereInfo`.
#[derive(Debug, Clone, Default)]
pub struct WhereInfo {
    /// `sWC`.
    pub wc: WhereClause,
    /// `a[]`: one level per FROM term (0 or 1 here).
    pub levels: Vec<WhereLevel>,
    /// The table of the single FROM term, with its cursor.
    pub tab: Option<(Rc<Table>, i32)>,
    /// `iBreak`.
    pub i_break: i32,
    /// `iContinue`.
    pub i_continue: i32,
    /// `wctrlFlags`.
    pub wctrl_flags: u16,
    /// `eOnePass`.
    pub e_one_pass: u8,
    /// `aiCurOnePass[]`.
    pub ai_cur_one_pass: [i32; 2],
    /// `iEndWhere`.
    pub i_end_where: i32,
    /// `bDeferredSeek`.
    pub b_deferred_seek: bool,
    /// `nRowOut`.
    pub n_row_out: LogEst,
    /// `savedNQueryLoop`.
    saved_n_query_loop: i16,
}

impl WhereInfo {
    /// `sqlite3WhereContinueLabel`.
    pub fn continue_label(&self) -> i32 {
        self.i_continue
    }
    /// `sqlite3WhereBreakLabel`.
    pub fn break_label(&self) -> i32 {
        self.i_break
    }
    /// `sqlite3WhereOkOnePass`: the one-pass mode and its cursors.
    pub fn ok_one_pass(&self) -> (u8, [i32; 2]) {
        (self.e_one_pass, self.ai_cur_one_pass)
    }
    /// `sqlite3WhereUsesDeferredSeek`.
    pub fn uses_deferred_seek(&self) -> bool {
        self.b_deferred_seek
    }
}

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
fn est_log(n: LogEst) -> LogEst {
    if n <= 10 {
        0
    } else {
        sqlite3_log_est(n as u64) - 33
    }
}

/// `sqlite3WhereExprUsage` for a single-table FROM: bit 0 when `e` reads a
/// column of cursor `i_cur`.
fn expr_usage(e: Option<&Expr>, i_cur: i32) -> u64 {
    let Some(e) = e else { return 0 };
    if (e.op == TK_COLUMN || e.op == TK_AGG_COLUMN) && e.i_table == i_cur {
        return 1;
    }
    let mut m = expr_usage(e.p_left.as_deref(), i_cur) | expr_usage(e.p_right.as_deref(), i_cur);
    if let Some(list) = &e.x_list {
        for it in &list.a {
            m |= expr_usage(Some(&it.p_expr), i_cur);
        }
    }
    m
}

/// `sqlite3WhereSplit` (op = `TK_AND`).
fn where_split(out: &mut Vec<Expr>, e: &Expr) {
    let e2 = sqlite3_expr_skip_collate_and_likely(e);
    if e2.op != TK_AND {
        out.push(e.clone());
    } else {
        where_split(out, e2.left());
        where_split(out, e2.right());
    }
}

/// `allowedOp`.
fn allowed_op(op: u8) -> bool {
    if op > TK_GE {
        return false;
    }
    if op >= TK_EQ {
        return true;
    }
    op == TK_IN || op == TK_ISNULL || op == TK_IS
}

/// `operatorMask`.
fn operator_mask(op: u8) -> u16 {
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

/// `exprMightBeIndexed` (no expression indexes): the cursor/column of a
/// plain column reference.
fn expr_might_be_indexed(e: &Expr) -> Option<(i32, i32)> {
    if e.op == TK_COLUMN {
        Some((e.i_table, e.i_column as i32))
    } else {
        None
    }
}

/// `exprCommute`.
fn expr_commute(p: &Parse, e: &mut Expr) -> Result<()> {
    let a = sqlite3_binary_compare_coll_seq(p, e.left(), e.p_right.as_deref())?;
    let b = sqlite3_binary_compare_coll_seq(p, e.right(), e.p_left.as_deref())?;
    if a.as_ref().map(|c| &c.name) != b.as_ref().map(|c| &c.name) {
        e.flags ^= EP_Commuted;
    }
    core::mem::swap(&mut e.p_left, &mut e.p_right);
    if e.op >= TK_GT {
        e.op = ((e.op - TK_GT) ^ 2) + TK_GT;
    }
    Ok(())
}

/// `exprAnalyze` for one term (comparison operators only).
fn expr_analyze(p: &Parse, wc: &mut WhereClause, idx: usize, i_cur: i32) -> Result<()> {
    let op = wc.a[idx].p_expr.op;
    match op {
        TK_OR | TK_BETWEEN | TK_IN => return Err(Error::Unsupported("vm: OR/BETWEEN/IN terms")),
        _ => {}
    }
    let (prereq_left, prereq_right, prereq_all) = {
        let e = &wc.a[idx].p_expr;
        let l = expr_usage(e.p_left.as_deref(), i_cur);
        let r = expr_usage(e.p_right.as_deref(), i_cur);
        let all = if e.p_left.is_none() || e.x_list.is_some() {
            expr_usage(Some(e), i_cur)
        } else {
            l | r
        };
        (l, r, all)
    };
    let t = &mut wc.a[idx];
    t.prereq_right = prereq_right;
    t.prereq_all = prereq_all;
    t.left_cursor = -1;
    t.e_operator = 0;
    if !allowed_op(op) {
        return Ok(());
    }
    let left = sqlite3_expr_skip_collate(t.p_expr.left());
    let right = t.p_expr.p_right.as_deref().map(sqlite3_expr_skip_collate);
    let op_mask = if prereq_right & prereq_left == 0 {
        WO_ALL
    } else {
        WO_EQUIV
    };
    if let Some((c, col)) = expr_might_be_indexed(left) {
        t.left_cursor = c;
        t.left_column = col;
        t.e_operator = operator_mask(op) & op_mask;
    }
    if op == TK_IS {
        t.wt_flags |= TERM_IS;
    }
    if let Some((c, col)) = right.and_then(|r| {
        if r.has(EP_FixedCol) {
            None
        } else {
            expr_might_be_indexed(r)
        }
    }) {
        if t.left_cursor >= 0 {
            // Both sides are columns: SQLite adds a commuted virtual copy.
            // For a single table that copy can never drive a loop (its
            // prerequisite is the table itself) unless it is a transitive
            // equivalence, which is not ported.
            if op == TK_EQ || op == TK_IS {
                return Err(Error::Unsupported("vm: column equivalence terms"));
            }
            let mut dup = t.p_expr.clone();
            expr_commute(p, &mut dup)?;
            let e_op = operator_mask(dup.op) & op_mask;
            wc.a.push(WhereTerm {
                p_expr: dup,
                truth_prob: 1,
                wt_flags: TERM_VIRTUAL,
                e_operator: e_op,
                left_cursor: c,
                left_column: col,
                prereq_right: prereq_left,
                prereq_all,
            });
        } else {
            expr_commute(p, &mut t.p_expr)?;
            t.left_cursor = c;
            t.left_column = col;
            t.prereq_right = prereq_left;
            t.e_operator = operator_mask(t.p_expr.op) & op_mask;
        }
    } else if op == TK_ISNULL
        && !t.p_expr.has(EP_OuterON)
        && !sqlite3_expr_can_be_null(t.p_expr.left())
    {
        let e = &mut t.p_expr;
        e.op = TK_TRUEFALSE;
        e.u_token = Some("false".into());
        e.flags |= EP_IsFalse;
        e.p_left = None;
        t.prereq_all = 0;
        t.e_operator = 0;
    }
    Ok(())
}

/// The pseudo-index `sPk` of `whereLoopAddBtree` for a rowid table.
fn ipk_index(tab: &Table) -> Index {
    Index {
        name: alloc::string::String::new(),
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
    }
}

/// `whereScanInit` + `whereScanNext` (no equivalence classes): every term on
/// column `j` of `probe` matching `op_mask`, in term order.
fn where_scan(
    p: &Parse,
    wc: &WhereClause,
    i_cur: i32,
    j: usize,
    op_mask: u16,
    tab: &Table,
    probe: &Index,
) -> Result<Vec<usize>> {
    let mut i_column = probe.ai_column[j] as i32;
    let mut idxaff = 0u8;
    let mut z_coll: Option<&str> = None;
    if i_column == tab.i_pkey as i32 {
        i_column = XN_ROWID_I;
    } else if i_column >= 0 {
        idxaff = tab.a_col[i_column as usize].affinity;
        z_coll = Some(probe.coll_name(j));
    } else if i_column != XN_ROWID_I {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for (k, t) in wc.a.iter().enumerate() {
        if t.left_cursor != i_cur || t.left_column != i_column {
            continue;
        }
        if t.e_operator & op_mask == 0 {
            continue;
        }
        if let Some(zc) = z_coll
            && t.e_operator & WO_ISNULL == 0
        {
            let x = &t.p_expr;
            if !sqlite3_index_affinity_ok(x, idxaff) {
                continue;
            }
            let coll = sqlite3_expr_compare_coll_seq(p, x)?;
            let name = coll.as_ref().map_or("BINARY", |c| c.name.as_str());
            if !name.eq_ignore_ascii_case(zc) {
                continue;
            }
        }
        if t.e_operator & (WO_EQ | WO_IS) != 0
            && let Some(r) = &t.p_expr.p_right
            && r.op == TK_COLUMN
            && r.i_table == i_cur
            && r.i_column as i32 == i_column
        {
            continue;
        }
        out.push(k);
    }
    Ok(out)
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

/// The loop builder (`WhereLoopBuilder` + the `pLoops` list).
struct Builder<'a> {
    p: &'a Parse,
    wc: &'a WhereClause,
    tab: &'a Table,
    i_cur: i32,
    col_used: u64,
    wctrl_flags: u16,
    loops: Vec<WhereLoop>,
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
    if x.n_eq < y.n_eq && same_idx {
        return true;
    }
    if x.a_l_term.len() >= y.a_l_term.len() {
        return false;
    }
    for t in &x.a_l_term {
        if !y.a_l_term.contains(t) {
            return false;
        }
    }
    !(x.ws_flags & WHERE_IDX_ONLY != 0 && y.ws_flags & WHERE_IDX_ONLY == 0)
}

impl Builder<'_> {
    /// `whereLoopInsert` (with `whereLoopAdjustCost` and
    /// `whereLoopFindLesser`); single table, no ORDER BY (`iSortIdx == 0`).
    fn insert(&mut self, mut t: WhereLoop) {
        // whereLoopAdjustCost
        if t.ws_flags & WHERE_INDEXED != 0 {
            for pl in &self.loops {
                if pl.ws_flags & WHERE_INDEXED == 0 {
                    continue;
                }
                if where_loop_cheaper_proper_subset(pl, &t) {
                    t.r_run = t.r_run.min(pl.r_run);
                    t.n_out = t.n_out.min(pl.n_out) - 1;
                } else if where_loop_cheaper_proper_subset(&t, pl) {
                    t.r_run = t.r_run.max(pl.r_run);
                    t.n_out = t.n_out.max(pl.n_out) + 1;
                }
            }
        }
        // whereLoopFindLesser
        for i in 0..self.loops.len() {
            let pl = &self.loops[i];
            if pl.r_setup <= t.r_setup && pl.r_run <= t.r_run && pl.n_out <= t.n_out {
                return;
            }
            if pl.r_run >= t.r_run && pl.n_out >= t.n_out {
                // Overwrite p (and drop later loops that t also beats).
                self.loops[i] = t;
                let mut j = i + 1;
                while j < self.loops.len() {
                    let q = &self.loops[j];
                    let t = &self.loops[i];
                    if q.r_run >= t.r_run && q.n_out >= t.n_out {
                        self.loops.remove(j);
                    } else {
                        j += 1;
                    }
                }
                return;
            }
        }
        self.loops.push(t);
    }

    /// `whereRangeScanEst` (no STAT4).
    fn range_scan_est(&self, btm: Option<usize>, top: Option<usize>, n_new: &mut WhereLoop) {
        let mut n_out = n_new.n_out as i32;
        let adjust = |t: Option<usize>, n: i32| -> i32 {
            match t {
                Some(k) => {
                    let term = &self.wc.a[k];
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
        let mut n_new_est = adjust(btm, n_out);
        n_new_est = adjust(top, n_new_est);
        if let (Some(l), Some(u)) = (btm, top)
            && self.wc.a[l].truth_prob > 0
            && self.wc.a[u].truth_prob > 0
        {
            n_new_est -= 20;
        }
        n_out -= i32::from(btm.is_some()) + i32::from(top.is_some());
        if n_new_est < 10 {
            n_new_est = 10;
        }
        if n_new_est < n_out {
            n_out = n_new_est;
        }
        n_new.n_out = n_out as LogEst;
    }

    /// `whereLoopAddBtreeIndex`.
    fn add_btree_index(
        &mut self,
        probe: &Rc<Index>,
        is_ipk: bool,
        n_new: &mut WhereLoop,
    ) -> Result<()> {
        let saved = n_new.clone();
        let op_mask = if n_new.ws_flags & WHERE_BTM_LIMIT != 0 {
            WO_LT | WO_LE
        } else {
            WO_EQ | WO_IN | WO_GT | WO_GE | WO_LT | WO_LE | WO_ISNULL | WO_IS
        };
        let terms = where_scan(
            self.p,
            self.wc,
            self.i_cur,
            saved.n_eq as usize,
            op_mask,
            self.tab,
            probe,
        )?;
        n_new.r_setup = 0;
        let r_size = probe.ai_row_log_est[0];
        let r_log_size = est_log(r_size);
        for k in terms {
            let term = &self.wc.a[k];
            let e_op = term.e_operator;
            if (e_op == WO_ISNULL || term.wt_flags & TERM_VNULL != 0)
                && index_column_not_null(self.tab, probe, saved.n_eq as usize)
            {
                continue;
            }
            if e_op & WO_IN != 0 {
                return Err(Error::Unsupported("vm: IN constraints"));
            }
            n_new.ws_flags = saved.ws_flags;
            n_new.n_eq = saved.n_eq;
            n_new.n_btm = saved.n_btm;
            n_new.n_top = saved.n_top;
            n_new.a_l_term.truncate(saved.a_l_term.len());
            n_new.a_l_term.push(k);
            let mut btm: Option<usize> = None;
            let mut top: Option<usize> = None;
            if e_op & (WO_EQ | WO_IS) != 0 {
                let i_col = probe.ai_column[saved.n_eq as usize];
                n_new.ws_flags |= WHERE_COLUMN_EQ;
                if i_col == -1 || (i_col >= 0 && saved.n_eq == probe.n_key_col - 1) {
                    if i_col == -1
                        || probe.uniq_not_null
                        || (probe.n_key_col == 1 && probe.on_error != 0 && e_op & WO_EQ != 0)
                    {
                        n_new.ws_flags |= WHERE_ONEROW;
                    } else {
                        n_new.ws_flags |= WHERE_UNQ_WANTED;
                    }
                }
            } else if e_op & WO_ISNULL != 0 {
                n_new.ws_flags |= WHERE_COLUMN_NULL;
            } else if e_op & (WO_GT | WO_GE) != 0 {
                n_new.ws_flags |= WHERE_COLUMN_RANGE | WHERE_BTM_LIMIT;
                n_new.n_btm = 1;
                btm = Some(k);
            } else {
                n_new.ws_flags |= WHERE_COLUMN_RANGE | WHERE_TOP_LIMIT;
                n_new.n_top = 1;
                top = Some(k);
                if n_new.ws_flags & WHERE_BTM_LIMIT != 0 {
                    btm = Some(n_new.a_l_term[n_new.a_l_term.len() - 2]);
                }
            }
            if n_new.ws_flags & WHERE_COLUMN_RANGE != 0 {
                self.range_scan_est(btm, top, n_new);
            } else {
                n_new.n_eq += 1;
                let n_eq = n_new.n_eq as usize;
                if term.truth_prob <= 0 && probe.ai_column[saved.n_eq as usize] >= 0 {
                    n_new.n_out += term.truth_prob;
                } else {
                    n_new.n_out += probe.ai_row_log_est[n_eq] - probe.ai_row_log_est[n_eq - 1];
                    if e_op & WO_ISNULL != 0 {
                        n_new.n_out += 10;
                    }
                }
            }
            let mut r_cost_idx: LogEst = if is_ipk {
                n_new.n_out + 16
            } else {
                n_new.n_out + 1 + (15 * probe.sz_idx_row) / self.tab.sz_tab_row
            };
            r_cost_idx = sqlite3_log_est_add(r_log_size, r_cost_idx);
            n_new.r_run = r_cost_idx;
            if n_new.ws_flags & (WHERE_IDX_ONLY | WHERE_IPK) == 0 {
                n_new.r_run = sqlite3_log_est_add(n_new.r_run, n_new.n_out + 16);
            }
            let n_out_unadjusted = n_new.n_out;
            // whereLoopOutputAdjust returns early: one table, no ORDER BY.
            self.insert(n_new.clone());
            if n_new.ws_flags & WHERE_COLUMN_RANGE != 0 {
                n_new.n_out = saved.n_out;
            } else {
                n_new.n_out = n_out_unadjusted;
            }
            if n_new.ws_flags & WHERE_TOP_LIMIT == 0
                && n_new.n_eq < probe.n_column
                && (n_new.n_eq < probe.n_key_col || probe.idx_type != SQLITE_IDXTYPE_PRIMARYKEY)
            {
                self.add_btree_index(probe, is_ipk, n_new)?;
            }
            n_new.n_out = saved.n_out;
        }
        *n_new = saved;
        Ok(())
    }

    /// `whereLoopAddBtree`.
    fn add_btree(&mut self) -> Result<()> {
        let tab = self.tab;
        let mut probes: Vec<(Rc<Index>, bool)> = Vec::new();
        probes.push((Rc::new(ipk_index(tab)), true));
        for ix in &tab.p_index {
            probes.push((ix.clone(), false));
        }
        for (probe, is_ipk) in probes {
            if probe.p_part_idx_where.is_some() || probe.b_has_expr {
                // Partial / expression indexes are excluded from the VM
                // schema; be defensive.
                continue;
            }
            let r_size = probe.ai_row_log_est[0];
            let mut n_new = WhereLoop {
                n_out: r_size,
                p_index: if is_ipk { None } else { Some(probe.clone()) },
                ..WhereLoop::default()
            };
            if is_ipk {
                n_new.ws_flags = WHERE_IPK;
                n_new.r_run = r_size + 16;
                self.insert(n_new.clone());
                n_new.n_out = r_size;
            } else {
                let m = if probe.is_covering {
                    n_new.ws_flags = WHERE_IDX_ONLY | WHERE_INDEXED;
                    0
                } else {
                    let m = self.col_used & probe.col_not_idxed;
                    n_new.ws_flags = WHERE_INDEXED;
                    if m == 0 {
                        n_new.ws_flags = WHERE_IDX_ONLY | WHERE_INDEXED;
                    }
                    m
                };
                if m == 0
                    && probe.sz_idx_row < tab.sz_tab_row
                    && self.wctrl_flags & WHERE_ONEPASS_DESIRED == 0
                {
                    n_new.r_run = r_size + 1 + (15 * probe.sz_idx_row) / tab.sz_tab_row;
                    self.insert(n_new.clone());
                    n_new.n_out = r_size;
                }
            }
            n_new.p_index = Some(probe.clone());
            self.add_btree_index(&probe, is_ipk, &mut n_new)?;
        }
        // Record the IPK pseudo-index as `None`.
        for l in &mut self.loops {
            if l.ws_flags & WHERE_INDEXED == 0 {
                l.p_index = None;
            }
        }
        Ok(())
    }

    /// `whereShortCut`.
    fn short_cut(&mut self, src: &SrcItem) -> Result<Option<WhereLoop>> {
        if src.not_indexed || src.z_indexed_by.is_some() {
            return Ok(None);
        }
        let pk = ipk_index(self.tab);
        if let Some(&k) = where_scan(self.p, self.wc, self.i_cur, 0, WO_EQ | WO_IS, self.tab, &pk)?
            .iter()
            .find(|&&k| self.wc.a[k].prereq_right == 0)
        {
            return Ok(Some(WhereLoop {
                ws_flags: WHERE_COLUMN_EQ | WHERE_IPK | WHERE_ONEROW,
                a_l_term: vec![k],
                n_eq: 1,
                r_run: 33,
                n_out: 1,
                ..WhereLoop::default()
            }));
        }
        for ix in &self.tab.p_index {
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
                match where_scan(self.p, self.wc, self.i_cur, j, op_mask, self.tab, ix)?
                    .into_iter()
                    .find(|&k| self.wc.a[k].prereq_right == 0)
                {
                    Some(k) => terms.push(k),
                    None => break,
                }
            }
            if terms.len() != ix.n_key_col as usize {
                continue;
            }
            let mut ws = WHERE_COLUMN_EQ | WHERE_ONEROW | WHERE_INDEXED;
            if ix.is_covering || src.col_used & ix.col_not_idxed == 0 {
                ws |= WHERE_IDX_ONLY;
            }
            return Ok(Some(WhereLoop {
                ws_flags: ws,
                n_eq: terms.len() as u16,
                a_l_term: terms,
                p_index: Some(ix.clone()),
                r_run: 39,
                n_out: 1,
                ..WhereLoop::default()
            }));
        }
        Ok(None)
    }
}

/// `wherePathSolver` for one table without ORDER BY: the cheapest loop
/// (ties keep the earlier loop, as `whereLoopIsNoBetter` does unless the
/// later one uses a narrower index).
fn where_path_solver(loops: &[WhereLoop]) -> Option<WhereLoop> {
    let mut best: Option<(&WhereLoop, LogEst)> = None;
    for l in loops {
        let mut r_unsort = l.r_run;
        if l.r_setup != 0 {
            r_unsort = sqlite3_log_est_add(l.r_setup, r_unsort);
        }
        r_unsort = sqlite3_log_est_add(r_unsort, 0);
        let r_cost = r_unsort;
        match best {
            None => best = Some((l, r_cost)),
            Some((b, bc)) => {
                let no_better = if bc < r_cost || (bc == r_cost && b.n_out < l.n_out) {
                    true
                } else if bc == r_cost && b.n_out == l.n_out {
                    match (&l.p_index, &b.p_index) {
                        (Some(ci), Some(bi))
                            if l.ws_flags & WHERE_INDEXED != 0
                                && b.ws_flags & WHERE_INDEXED != 0 =>
                        {
                            ci.sz_idx_row >= bi.sz_idx_row
                        }
                        _ => true,
                    }
                } else {
                    false
                };
                if !no_better {
                    best = Some((l, r_cost));
                }
            }
        }
    }
    best.map(|(l, _)| l.clone())
}

/// `sqlite3WhereBegin` for zero or one FROM terms.
///
/// `i_aux_arg` is the first index cursor for one-pass DML.
pub fn sqlite3_where_begin(
    p: &mut Parse,
    src: &SrcList,
    p_where: Option<&Expr>,
    wctrl_flags: u16,
    i_aux_arg: i32,
) -> Result<WhereInfo> {
    if src.a.len() > 1 {
        return Err(Error::Unsupported("vm: joins"));
    }
    if p.schema.has_stat {
        return Err(Error::Unsupported("vm: sqlite_stat1 planning"));
    }
    let mut w = WhereInfo {
        wctrl_flags,
        ai_cur_one_pass: [-1, -1],
        saved_n_query_loop: p.n_query_loop,
        ..WhereInfo::default()
    };
    w.i_break = p.make_label();
    w.i_continue = w.i_break;
    let i_cur = src.a.first().map_or(-1, |s| s.i_cursor);
    // sqlite3WhereSplit + sqlite3WhereExprAnalyze
    let mut exprs = Vec::new();
    if let Some(e) = p_where {
        where_split(&mut exprs, e);
    }
    for e in exprs {
        let truth_prob = if e.has(EP_Unlikely) {
            return Err(Error::Unsupported("vm: likelihood()"));
        } else {
            1
        };
        w.wc.a.push(WhereTerm {
            p_expr: e,
            truth_prob,
            wt_flags: 0,
            e_operator: 0,
            left_cursor: -1,
            left_column: 0,
            prereq_right: 0,
            prereq_all: 0,
        });
    }
    w.wc.n_base = w.wc.a.len();
    for i in 0..w.wc.n_base {
        expr_analyze(p, &mut w.wc, i, i_cur)?;
    }
    // Code constant terms (prereqAll == 0) once, up front.
    for i in 0..w.wc.n_base {
        let t = &w.wc.a[i];
        if t.wt_flags & TERM_VIRTUAL != 0 {
            continue;
        }
        if t.prereq_all == 0 {
            let e = t.p_expr.clone();
            sqlite3_expr_if_false(p, &e, w.i_break, SQLITE_JUMPIFNULL)?;
            w.wc.a[i].wt_flags |= TERM_CODED;
        }
    }
    if wctrl_flags & WHERE_WANT_DISTINCT != 0 {
        return Err(Error::Unsupported("vm: DISTINCT"));
    }
    let Some(item) = src.a.first() else {
        // nTabList == 0: "SCAN CONSTANT ROW".
        w.i_end_where = p.v.current_addr();
        return Ok(w);
    };
    let tab = item.p_tab.clone().expect("resolved FROM term");
    w.tab = Some((tab.clone(), i_cur));

    // Choose the loop.
    let chosen = {
        let mut b = Builder {
            p,
            wc: &w.wc,
            tab: &tab,
            i_cur,
            col_used: item.col_used,
            wctrl_flags,
            loops: Vec::new(),
        };
        match b.short_cut(item)? {
            Some(l) => l,
            None => {
                if item.z_indexed_by.is_some() {
                    return Err(Error::Unsupported("vm: INDEXED BY"));
                }
                if item.not_indexed {
                    return Err(Error::Unsupported("vm: NOT INDEXED"));
                }
                b.add_btree()?;
                where_path_solver(&b.loops).ok_or(Error::Unsupported("vm: no plan"))?
            }
        }
    };
    w.n_row_out = chosen.n_out;
    p.n_query_loop += chosen.n_out;

    let mut b_fordelete = 0u16;
    let mut lp = chosen;
    if wctrl_flags & WHERE_ONEPASS_DESIRED != 0 {
        let ws = lp.ws_flags;
        let b_onerow = ws & WHERE_ONEROW != 0;
        if b_onerow || wctrl_flags & WHERE_ONEPASS_MULTIROW != 0 {
            w.e_one_pass = if b_onerow {
                ONEPASS_SINGLE
            } else {
                ONEPASS_MULTI
            };
            if ws & WHERE_IDX_ONLY != 0 {
                if wctrl_flags & WHERE_ONEPASS_MULTIROW != 0 {
                    b_fordelete = OPFLAG_FORDELETE;
                }
                lp.ws_flags = ws & !WHERE_IDX_ONLY;
            }
        }
    }

    // Open the table and index cursors.
    let mut level = WhereLevel {
        i_tab_cur: i_cur,
        ..WhereLevel::default()
    };
    level.addr_brk = p.make_label();
    level.addr_halt = level.addr_brk;
    if lp.ws_flags & WHERE_IDX_ONLY == 0 {
        let op = if w.e_one_pass != ONEPASS_OFF {
            w.ai_cur_one_pass[0] = i_cur;
            OP_OpenWrite
        } else {
            OP_OpenRead
        };
        sqlite3_open_table(p, i_cur, 0, &tab, op);
        if w.e_one_pass == ONEPASS_OFF && tab.n_col() < 64 {
            let mut b = item.col_used;
            let mut n = 0;
            while b != 0 {
                b >>= 1;
                n += 1;
            }
            let addr = p.v.current_addr() - 1;
            p.v.change_p4(addr, crate::vm::vdbe::P4::Int32(n));
        }
        p.v.change_p5(b_fordelete);
    }
    if lp.ws_flags & WHERE_INDEXED != 0 {
        let ix = lp.p_index.clone().expect("indexed loop");
        let (i_index_cur, op) = if w.e_one_pass != ONEPASS_OFF {
            let pos = tab
                .p_index
                .iter()
                .position(|j| Rc::ptr_eq(j, &ix))
                .expect("index of table") as i32;
            w.ai_cur_one_pass[1] = i_aux_arg + pos;
            (i_aux_arg + pos, OP_OpenWrite)
        } else {
            let c = p.n_tab;
            p.n_tab += 1;
            (c, OP_OpenRead)
        };
        level.i_idx_cur = i_index_cur;
        p.v.add_op3(op, i_index_cur, ix.tnum as i32, 0);
        sqlite3_vdbe_set_p4_key_info(p, &ix)?;
        if lp.ws_flags & WHERE_CONSTRAINT != 0 && lp.ws_flags & WHERE_COLUMN_RANGE == 0 {
            p.v.change_p5(OPFLAG_SEEKEQ);
        }
        p.v.comment(ix.name.clone());
    }
    p.code_verify_schema(0);
    level.w_loop = lp;
    w.levels.push(level);

    // Code the loop.
    let mut level = w.levels.pop().expect("one level");
    level.addr_body = p.v.current_addr();
    where_code_one_loop_start(p, &mut w, &mut level, &tab, item)?;
    w.i_continue = level.addr_cont;
    w.levels.push(level);
    w.i_end_where = p.v.current_addr();
    Ok(w)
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

/// `disableTerm` (no LEFT JOIN, no parent terms).
fn disable_term(w: &mut WhereInfo, level: &WhereLevel, k: usize) {
    let t = &mut w.wc.a[k];
    if t.wt_flags & TERM_CODED == 0 && level.not_ready & t.prereq_all == 0 {
        t.wt_flags |= TERM_CODED;
    }
}

/// `codeEqualityTerm` (`==`, `IS`, `IS NULL`).
fn code_equality_term(
    p: &mut Parse,
    w: &mut WhereInfo,
    level: &WhereLevel,
    k: usize,
    i_target: i32,
) -> Result<i32> {
    let x = w.wc.a[k].p_expr.clone();
    let i_reg = if x.op == TK_EQ || x.op == TK_IS {
        sqlite3_expr_code_target(p, x.p_right.as_deref(), i_target)?
    } else if x.op == TK_ISNULL {
        p.v.add_op2(OP_Null, 0, i_target);
        i_target
    } else {
        return Err(Error::Unsupported("vm: IN terms"));
    };
    disable_term(w, level, k);
    Ok(i_reg)
}

/// `sqlite3ExprCoveredByIndex`.
fn expr_covered_by_index(e: &Expr, i_cur: i32, idx: &Index) -> bool {
    if e.op == TK_COLUMN && e.i_table == i_cur && idx.table_column_to_index(e.i_column) < 0 {
        return false;
    }
    if let Some(l) = &e.p_left
        && !expr_covered_by_index(l, i_cur, idx)
    {
        return false;
    }
    if let Some(r) = &e.p_right
        && !expr_covered_by_index(r, i_cur, idx)
    {
        return false;
    }
    if let Some(list) = &e.x_list {
        for it in &list.a {
            if !expr_covered_by_index(&it.p_expr, i_cur, idx) {
                return false;
            }
        }
    }
    true
}

/// `sqlite3WhereCodeOneLoopStart` (btree loops of a single table).
fn where_code_one_loop_start(
    p: &mut Parse,
    w: &mut WhereInfo,
    level: &mut WhereLevel,
    tab: &Rc<Table>,
    item: &SrcItem,
) -> Result<()> {
    let lp = level.w_loop.clone();
    let i_cur = item.i_cursor;
    level.not_ready = 0;
    let b_rev = false;
    level.addr_nxt = level.addr_brk;
    let addr_brk = level.addr_brk;
    level.addr_cont = p.make_label();
    let addr_cont = level.addr_cont;
    let mut p_idx: Option<Rc<Index>> = None;

    if lp.ws_flags & WHERE_IPK != 0 && lp.ws_flags & (WHERE_COLUMN_IN | WHERE_COLUMN_EQ) != 0 {
        // Case 1: rowid == EXPR.
        let k = lp.a_l_term[0];
        p.n_mem += 1;
        let i_release_reg = p.n_mem;
        let i_rowid_reg = code_equality_term(p, w, level, k, i_release_reg)?;
        if i_rowid_reg != i_release_reg {
            p.release_temp_reg(i_release_reg);
        }
        let addr_nxt = level.addr_nxt;
        p.v.add_op3(OP_SeekRowid, i_cur, addr_nxt, i_rowid_reg);
        level.op = OP_Noop;
    } else if lp.ws_flags & WHERE_IPK != 0 && lp.ws_flags & WHERE_COLUMN_RANGE != 0 {
        // Case 2: rowid range.
        let mut j = 0;
        let mut p_start = None;
        let mut p_end = None;
        if lp.ws_flags & WHERE_BTM_LIMIT != 0 {
            p_start = Some(lp.a_l_term[j]);
            j += 1;
        }
        if lp.ws_flags & WHERE_TOP_LIMIT != 0 {
            p_end = Some(lp.a_l_term[j]);
        }
        let mut test_op = OP_Noop;
        let mut mem_end_value = 0;
        if let Some(ks) = p_start {
            const A_MOVE_OP: [u8; 4] = [OP_SeekGT, OP_SeekLE, OP_SeekLT, OP_SeekGE];
            let x = w.wc.a[ks].p_expr.clone();
            let mut r_temp = 0;
            let r1 = sqlite3_expr_code_temp(p, x.right(), &mut r_temp)?;
            disable_term(w, level, ks);
            let op = A_MOVE_OP[(x.op - TK_GT) as usize];
            p.v.add_op3(op, i_cur, addr_brk, r1);
            p.v.comment("pk");
            p.release_temp_reg(r_temp);
        } else {
            p.v.add_op2(OP_Rewind, i_cur, level.addr_halt);
        }
        if let Some(ke) = p_end {
            let x = w.wc.a[ke].p_expr.clone();
            p.n_mem += 1;
            mem_end_value = p.n_mem;
            sqlite3_expr_code(p, x.right(), mem_end_value)?;
            test_op = if x.op == TK_LT || x.op == TK_GT {
                OP_Ge
            } else {
                OP_Gt
            };
            disable_term(w, level, ke);
        }
        let start = p.v.current_addr();
        level.op = OP_Next;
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
        let n_btm = lp.n_btm as i32;
        let n_top = lp.n_top as i32;
        let idx = lp.p_index.clone().expect("indexed loop");
        let i_idx_cur = level.i_idx_cur;
        let mut j = n_eq as usize;
        let mut p_range_start = None;
        let mut p_range_end = None;
        let mut n_extra_reg = 0;
        let mut b_seek_past_null = false;
        if lp.ws_flags & WHERE_BTM_LIMIT != 0 {
            p_range_start = Some(lp.a_l_term[j]);
            j += 1;
            n_extra_reg = n_extra_reg.max(n_btm);
        }
        if lp.ws_flags & WHERE_TOP_LIMIT != 0 {
            p_range_end = Some(lp.a_l_term[j]);
            n_extra_reg = n_extra_reg.max(n_top);
            if p_range_start.is_none() {
                let jc = idx.ai_column[n_eq as usize];
                if jc >= 0 && tab.a_col[jc as usize].not_null == 0 {
                    b_seek_past_null = true;
                }
            }
        }
        let mut b_stop_at_null = false;
        let (mut n_btm, mut n_top) = (n_btm, n_top);
        if (n_eq as u16) < idx.n_column && b_rev == (idx.a_sort_order[n_eq as usize] == 0) {
            core::mem::swap(&mut p_range_end, &mut p_range_start);
            core::mem::swap(&mut b_seek_past_null, &mut b_stop_at_null);
            core::mem::swap(&mut n_btm, &mut n_top);
        }
        // codeAllEqualityTerms
        let reg_base = p.n_mem + 1;
        p.n_mem += n_eq + n_extra_reg;
        let mut z_aff = sqlite3_index_affinity_str(tab, &idx);
        for jj in 0..n_eq as usize {
            let k = lp.a_l_term[jj];
            let r1 = code_equality_term(p, w, level, k, reg_base + jj as i32)?;
            if r1 != reg_base + jj as i32 {
                p.v.add_op2(OP_Copy, r1, reg_base + jj as i32);
            }
            let t = &w.wc.a[k];
            if t.e_operator & WO_ISNULL == 0 {
                let right = t.p_expr.right().clone();
                if t.wt_flags & TERM_IS == 0 && sqlite3_expr_can_be_null(&right) {
                    p.v.add_op2(OP_IsNull, reg_base + jj as i32, level.addr_brk);
                }
                if sqlite3_compare_affinity(&right, z_aff[jj]) == SQLITE_AFF_BLOB {
                    z_aff[jj] = SQLITE_AFF_BLOB;
                }
                if sqlite3_expr_needs_no_affinity_change(&right, z_aff[jj]) {
                    z_aff[jj] = SQLITE_AFF_BLOB;
                }
            }
        }
        let mut z_end_aff: Option<Vec<u8>> = None;
        if n_top != 0 {
            z_end_aff = Some(z_aff[n_eq as usize..].to_vec());
        }
        let addr_nxt = level.addr_nxt;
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
            sqlite3_expr_code(p, &right, reg_base + n_eq)?;
            if w.wc.a[k].wt_flags & TERM_VNULL == 0 && sqlite3_expr_can_be_null(&right) {
                p.v.add_op2(OP_IsNull, reg_base + n_eq, addr_nxt);
            }
            // updateRangeAffinityStr
            let a = &mut z_aff[n_eq as usize];
            if sqlite3_compare_affinity(&right, *a) == SQLITE_AFF_BLOB
                || sqlite3_expr_needs_no_affinity_change(&right, *a)
            {
                *a = SQLITE_AFF_BLOB;
            }
            n_constraint += n_btm;
            disable_term(w, level, k);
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
            &z_aff,
        );
        let op = A_START_OP
            [((start_constraints as usize) << 2) + ((start_eq as usize) << 1) + b_rev as usize];
        p.v.add_op4_int(op, i_idx_cur, addr_nxt, reg_base, n_constraint);

        n_constraint = n_eq;
        if let Some(k) = p_range_end {
            let right = w.wc.a[k].p_expr.right().clone();
            sqlite3_expr_code(p, &right, reg_base + n_eq)?;
            if w.wc.a[k].wt_flags & TERM_VNULL == 0 && sqlite3_expr_can_be_null(&right) {
                p.v.add_op2(OP_IsNull, reg_base + n_eq, addr_nxt);
            }
            if let Some(za) = &mut z_end_aff {
                let a = &mut za[0];
                if sqlite3_compare_affinity(&right, *a) == SQLITE_AFF_BLOB
                    || sqlite3_expr_needs_no_affinity_change(&right, *a)
                {
                    *a = SQLITE_AFF_BLOB;
                }
                let za = za.clone();
                code_apply_affinity(p, reg_base + n_eq, n_top, &za);
            }
            n_constraint += n_top;
            disable_term(w, level, k);
        } else if b_stop_at_null {
            p.v.add_op2(OP_Null, 0, reg_base + n_eq);
            end_eq = false;
            n_constraint += 1;
        }
        level.p2 = p.v.current_addr();
        if n_constraint != 0 {
            let op = A_END_OP[(b_rev as usize) * 2 + end_eq as usize];
            p.v.add_op4_int(op, i_idx_cur, addr_nxt, reg_base, n_constraint);
        }
        let omit_table = lp.ws_flags & WHERE_IDX_ONLY != 0;
        if !omit_table {
            // codeDeferredSeek
            w.b_deferred_seek = true;
            p.v.add_op3(OP_DeferredSeek, i_idx_cur, 0, i_cur);
        }
        level.op = if lp.ws_flags & WHERE_ONEROW != 0 {
            OP_Noop
        } else {
            OP_Next
        };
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
        level.op = OP_Next;
        level.p1 = i_cur;
        level.p2 = 1 + p.v.add_op2(OP_Rewind, i_cur, level.addr_halt);
        level.p5 = SQLITE_STMTSTATUS_FULLSCAN_STEP;
    }

    // Test every remaining term that can be evaluated now; with a deferred
    // seek, terms covered by the index first.
    let mut i_loop = if p_idx.is_some() { 1 } else { 2 };
    loop {
        let mut i_next = 0;
        for k in 0..w.wc.a.len() {
            let t = &w.wc.a[k];
            if t.wt_flags & (TERM_VIRTUAL | TERM_CODED) != 0 {
                continue;
            }
            if t.prereq_all & level.not_ready != 0 {
                continue;
            }
            if i_loop == 1
                && !expr_covered_by_index(&t.p_expr, level.i_tab_cur, p_idx.as_ref().unwrap())
            {
                i_next = 2;
                continue;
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
    Ok(())
}

/// `sqlite3WhereEnd`.
pub fn sqlite3_where_end(p: &mut Parse, w: WhereInfo) -> Result<()> {
    let i_end = p.v.current_addr();
    for level in w.levels.iter().rev() {
        p.resolve_label(level.addr_cont);
        if level.op != OP_Noop {
            p.v.add_op3(level.op, level.p1, level.p2, level.p3);
            p.v.change_p5(level.p5);
        }
        if level.addr_nxt != level.addr_brk {
            p.resolve_label(level.addr_nxt);
        }
        p.resolve_label(level.addr_brk);
    }
    for level in &w.levels {
        let lp = &level.w_loop;
        if lp.ws_flags & (WHERE_INDEXED | WHERE_IDX_ONLY) == 0 {
            continue;
        }
        let Some(idx) = lp.p_index.clone() else {
            continue;
        };
        let (tab, _) = w.tab.clone().expect("table of level");
        let last = if w.e_one_pass == ONEPASS_OFF {
            i_end
        } else {
            w.i_end_where
        };
        let mut k = level.addr_body + 1;
        while k < last {
            let op = p.v.get_op(k);
            if op.p1 == level.i_tab_cur {
                if op.opcode == OP_Column {
                    let x = idx.table_column_to_index(op.p2 as i16);
                    if x >= 0 {
                        op.p2 = x;
                        op.p1 = level.i_idx_cur;
                    } else if lp.ws_flags & WHERE_IDX_ONLY != 0 {
                        return Err(Error::Error("internal query planner error".into()));
                    }
                } else if op.opcode == OP_Rowid {
                    op.p1 = level.i_idx_cur;
                    op.opcode = OP_IdxRowid;
                } else if op.opcode == OP_IfNullRow {
                    op.p1 = level.i_idx_cur;
                }
            }
            k += 1;
        }
        let _ = tab;
    }
    p.resolve_label(w.i_break);
    p.n_query_loop = w.saved_n_query_loop;
    Ok(())
}
