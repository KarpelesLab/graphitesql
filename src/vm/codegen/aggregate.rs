//! Aggregate queries (select.c's aggregate paths, expr.c's aggregate
//! analysis): `AggInfo`, `sqlite3ExprAnalyzeAggregates`
//! (`analyzeAggregate`, `findOrCreateAggInfoColumn`), the accumulator
//! code (`resetAccumulator`, `updateAccumulator`, `finalizeAggFunctions`),
//! and the aggregate branch of `sqlite3Select` (tag-select-0800): GROUP BY
//! through the sorter or an index delivering rows in group order, HAVING
//! (with `havingToWhere`), the min/max optimization (`minMaxQuery`),
//! `count(*)` by `OP_Count` (`isSimpleCount`), DISTINCT aggregates,
//! FILTER and ORDER BY inside an aggregate.
//!
//! As in C, an analyzed `TK_AGG_COLUMN` / `TK_AGG_FUNCTION` node names its
//! `AggInfo` (`Expr::p_agg_info`, an index into [`AggParse::agg_info`]) and
//! its slot (`Expr::i_agg`); `sqlite3ExprCodeTarget` reads the accumulator
//! registers through [`expr_code_agg`].

use super::Parse;
use super::expr::*;
use super::func::{SQLITE_FUNC_COUNT, SQLITE_FUNC_NEEDCOLL, SQLITE_SUBTYPE, sqlite3_find_function};
use super::select::*;
use super::tree::*;
use crate::error::{Error, Result};
use crate::vm::opcodes::*;
use crate::vm::planner::{
    WHERE_AGG_DISTINCT, WHERE_DISTINCT_NOOP, WHERE_DISTINCTBY, WHERE_GROUPBY, WHERE_ORDERBY_MAX,
    WHERE_ORDERBY_MIN, WHERE_ORDERBY_NORMAL, WHERE_SORTBYGROUP, WHERE_WANT_DISTINCT,
    sqlite3_where_begin, sqlite3_where_end,
};
use crate::vm::schema::{
    CollSeq, FuncDef, KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, SQLITE_AFF_REAL, SQLITE_AFF_TEXT,
    SQLITE_JUMPIFNULL, Table, sqlite3_key_info_of_index,
};
use crate::vm::vdbe::P4;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// `SQLITE_MAX_COLUMN` (`db->aLimit[SQLITE_LIMIT_COLUMN]`).
const MX_TERM: usize = 2000;

/// `struct AggInfo_col`: a column used by an aggregate query.
#[derive(Debug, Clone, Default)]
pub struct AggInfoCol {
    /// `pTab`: source table.
    pub p_tab: Option<Rc<Table>>,
    /// `pCExpr`: the original expression (as analyzed).
    pub p_c_expr: Expr,
    /// `iTable`: cursor number of the source table.
    pub i_table: i32,
    /// `iColumn`: column number within the source table.
    pub i_column: i32,
    /// `iSorterColumn`: column number in the sorting index.
    pub i_sorter_column: i32,
}

/// `struct AggInfo_func`: an aggregate function of the query.
#[derive(Debug, Clone)]
pub struct AggInfoFunc {
    /// `pFExpr`: the expression encoding the function.
    pub p_f_expr: Expr,
    /// `pFunc`: the aggregate function implementation.
    pub p_func: Rc<FuncDef>,
    /// `iDistinct`: ephemeral table used to enforce DISTINCT, or -1.
    pub i_distinct: i32,
    /// `iDistAddr`: address of its `OP_OpenEphemeral`.
    pub i_dist_addr: i32,
    /// `iOBTab`: ephemeral table implementing ORDER BY, or -1.
    pub i_ob_tab: i32,
    /// `bOBPayload`: `iOBTab` has payload columns separate from the key.
    pub b_ob_payload: bool,
    /// `bOBUnique`: enforce uniqueness on `iOBTab` keys.
    pub b_ob_unique: bool,
    /// `bUseSubtype`: transfer subtype info through the sorter.
    pub b_use_subtype: bool,
}

/// `struct AggInfo`.
#[derive(Debug, Clone, Default)]
pub struct AggInfo {
    /// `directMode`: take data directly from source tables rather than
    /// from the accumulators.
    pub direct_mode: bool,
    /// `useSortingIdx`: in direct mode, reference the sorting index.
    pub use_sorting_idx: bool,
    /// `nSortingColumn`.
    pub n_sorting_column: i32,
    /// `sortingIdx`: cursor number of the sorting index.
    pub sorting_idx: i32,
    /// `sortingIdxPTab`: cursor number of the pseudo-table.
    pub sorting_idx_p_tab: i32,
    /// `iFirstReg`: first register of `aCol[]` and `aFunc[]`.
    pub i_first_reg: i32,
    /// `pGroupBy`.
    pub p_group_by: Option<ExprList>,
    /// `aCol[]`.
    pub a_col: Vec<AggInfoCol>,
    /// `nAccumulator`: columns that show through to the output.
    pub n_accumulator: i32,
    /// `aFunc[]`.
    pub a_func: Vec<AggInfoFunc>,
    /// `selId`.
    pub sel_id: u32,
}

impl AggInfo {
    /// `AggInfoColumnReg(A, I)`.
    pub fn column_reg(&self, i: usize) -> i32 {
        self.i_first_reg + i as i32
    }
    /// `AggInfoFuncReg(A, I)`.
    pub fn func_reg(&self, i: usize) -> i32 {
        self.i_first_reg + self.a_col.len() as i32 + i as i32
    }
}

/// The aggregate area's part of `Parse`.
#[derive(Debug, Default)]
pub struct AggParse {
    /// Every `AggInfo` of the statement (freed with the parse, as by
    /// `sqlite3ParserAddCleanup(agginfoFree)`).
    pub agg_info: Vec<AggInfo>,
    /// `uNC.pEList` of a name context with `NC_UEList`: the result set
    /// whose AS-names may be referenced.
    pub p_e_list: Option<ExprList>,
    /// `nSelect`: SELECT objects created so far (`selId` numbering).
    pub n_select: u32,
    /// Errors recorded (`pParse->nErr`) by the name-resolution walk in
    /// progress.
    pub n_nc_err: u32,
    /// `pNC->pWinSelect` of the query being resolved (window functions
    /// area).
    pub win_sel: Option<super::window::WinSelectCtx>,
    /// Window identities handed out so far (`Window::i_win`).
    pub n_win: u32,
}

/// The `TK_AGG_COLUMN` / `TK_AGG_FUNCTION` cases of
/// `sqlite3ExprCodeTarget`. `None` means "fall through into `TK_COLUMN`".
pub fn expr_code_agg(p: &mut Parse, x: &Expr, target: i32) -> Result<Option<i32>> {
    let ai = x.p_agg_info as usize;
    if x.op == TK_AGG_FUNCTION {
        if ai == 0 || x.i_agg < 0 || x.i_agg as usize >= p.agg.agg_info[ai - 1].a_func.len() {
            let msg = format!(
                "misuse of aggregate: {}()",
                x.u_token.as_deref().unwrap_or("")
            );
            // sqlite3ErrorMsg: coding goes on, and the last such message
            // (with the offset `%#T` records for it) is the one reported.
            super::expr::soft_error(p, msg);
            p.err_offset = super::resolve::error_offset_of_expr(x);
            return Ok(Some(target));
        }
        return Ok(Some(p.agg.agg_info[ai - 1].func_reg(x.i_agg as usize)));
    }
    if ai == 0 {
        // TK_AGG_COLUMN is only made by the aggregate analysis.
        return Err(super::internal_error("TK_AGG_COLUMN without AggInfo"));
    }
    let info = &p.agg.agg_info[ai - 1];
    let i = x.i_agg as usize;
    if !info.direct_mode {
        return Ok(Some(info.column_reg(i)));
    }
    if info.use_sorting_idx {
        let col = info.a_col[i].clone();
        let ptab = info.sorting_idx_p_tab;
        p.v.add_op3(OP_Column, ptab, col.i_sorter_column, target);
        if let Some(tab) = &col.p_tab {
            if col.i_column < 0 {
                p.v.comment(format!("{}.rowid", tab.name));
            } else {
                let c = &tab.a_col[col.i_column as usize];
                p.v.comment(format!("{}.{}", tab.name, c.name));
                if c.affinity == SQLITE_AFF_REAL {
                    p.v.add_op1(OP_RealAffinity, target);
                }
            }
        }
        return Ok(Some(target));
    }
    if x.y_tab.is_none() {
        p.v.add_op3(OP_Column, x.i_table, x.i_column as i32, target);
        return Ok(Some(target));
    }
    Ok(None)
}

// ---------------------------------------------------------------------
// sqlite3ExprAnalyzeAggregates (expr.c).
// ---------------------------------------------------------------------

/// `findOrCreateAggInfoColumn`.
fn find_or_create_agg_info_column(p: &mut Parse, ai: usize, e: &mut Expr) -> Result<()> {
    let info = &mut p.agg.agg_info[ai];
    let mut found = None;
    for (k, c) in info.a_col.iter().enumerate() {
        if c.i_table == e.i_table && c.i_column == e.i_column as i32 && e.op != TK_IF_NULL_ROW {
            found = Some(k);
            break;
        }
    }
    let (k, is_new) = match found {
        Some(k) => (k, false),
        None => {
            let k = info.a_col.len();
            if k > MX_TERM {
                let msg = format!("more than {MX_TERM} aggregate terms");
                p.error_msg(msg.clone());
                return Err(Error::Error(msg));
            }
            let mut col = AggInfoCol {
                p_tab: e.y_tab.clone(),
                p_c_expr: Expr::default(),
                i_table: e.i_table,
                i_column: e.i_column as i32,
                i_sorter_column: -1,
            };
            if let Some(gb) = &info.p_group_by
                && e.op != TK_IF_NULL_ROW
            {
                for (j, t) in gb.a.iter().enumerate() {
                    let pe = &t.p_expr;
                    if pe.op == TK_COLUMN && pe.i_table == e.i_table && pe.i_column == e.i_column {
                        col.i_sorter_column = j as i32;
                        break;
                    }
                }
            }
            if col.i_sorter_column < 0 {
                col.i_sorter_column = info.n_sorting_column;
                info.n_sorting_column += 1;
            }
            info.a_col.push(col);
            (k, true)
        }
    };
    e.p_agg_info = ai as u32 + 1;
    if e.op == TK_COLUMN {
        e.op = TK_AGG_COLUMN;
    }
    e.i_agg = k as i16;
    if is_new {
        p.agg.agg_info[ai].a_col[k].p_c_expr = e.clone();
    }
    Ok(())
}

/// The `TK_AGG_FUNCTION` case of `analyzeAggregate`: find or add the
/// `aFunc[]` entry of `e`.
fn analyze_agg_function(p: &mut Parse, ai: usize, e: &mut Expr) -> Result<()> {
    let info = &p.agg.agg_info[ai];
    let mut i = info.a_func.len();
    for (k, f) in info.a_func.iter().enumerate() {
        // Only identical aggregates with the same EP_SubtArg are reused.
        if sqlite3_expr_compare(Some(&f.p_f_expr), Some(e), -1) == 0
            && f.p_f_expr.has(super::resolve::EP_SubtArg) == e.has(super::resolve::EP_SubtArg)
        {
            i = k;
            break;
        }
    }
    let is_new = i >= info.a_func.len();
    if i > MX_TERM {
        let msg = format!("more than {MX_TERM} aggregate terms");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    if is_new {
        let n_arg = e.x_list.as_ref().map_or(0, |l| l.n_expr());
        let name = e.u_token.clone().unwrap_or_default();
        let p_func = super::func::sqlite3_find_function_db(p, &name, n_arg)
            // Name resolution found it as an aggregate.
            .ok_or_else(|| super::internal_error("aggregate function not found"))?;
        let mut f = AggInfoFunc {
            p_f_expr: Expr::default(),
            p_func: Rc::clone(&p_func),
            i_distinct: -1,
            i_dist_addr: 0,
            i_ob_tab: -1,
            b_ob_payload: false,
            b_ob_unique: false,
            b_use_subtype: false,
        };
        if let Some(ob) = e.p_left.as_ref().and_then(|l| l.x_list.as_ref())
            && p_func.func_flags & SQLITE_FUNC_NEEDCOLL == 0
        {
            // The NEEDCOLL test causes any ORDER BY on min()/max() to be
            // ignored.
            f.i_ob_tab = p.n_tab;
            p.n_tab += 1;
            let args = e.x_list.as_ref().expect("ORDER BY aggregate has arguments");
            if ob.a.len() == 1
                && n_arg == 1
                && sqlite3_expr_compare(Some(&ob.a[0].p_expr), Some(&args.a[0].p_expr), -1) == 0
            {
                f.b_ob_payload = false;
                f.b_ob_unique = e.has(EP_Distinct);
            } else {
                f.b_ob_payload = true;
            }
            f.b_use_subtype = p_func.func_flags & SQLITE_SUBTYPE != 0;
        }
        if e.has(EP_Distinct) && !f.b_ob_unique {
            f.i_distinct = p.n_tab;
            p.n_tab += 1;
        }
        p.agg.agg_info[ai].a_func.push(f);
    }
    e.i_agg = i as i16;
    e.p_agg_info = ai as u32 + 1;
    if is_new {
        p.agg.agg_info[ai].a_func[i].p_f_expr = e.clone();
    }
    Ok(())
}

/// `analyzeAggregate` below a subquery (`walkerDepth == depth > 0`,
/// subqueries area): columns of the aggregate query's FROM clause
/// (correlated references) become aggregate columns, and an aggregate of
/// this query met inside the subquery (`op2 == walkerDepth`) becomes one
/// of its `aFunc[]`.
fn analyze_subselect(
    p: &mut Parse,
    ai: usize,
    src: &SrcList,
    sel: &mut Select,
    depth: u8,
    in_agg_func: bool,
) -> Result<()> {
    let walk = |p: &mut Parse, e: &mut Expr| analyze_walk_depth(p, ai, src, in_agg_func, depth, e);
    let mut cur = Some(sel);
    while let Some(s) = cur {
        for it in &mut s.p_e_list.a {
            walk(p, &mut it.p_expr)?;
        }
        // sqlite3WalkSelectExpr order: WHERE, GROUP BY, HAVING, ORDER BY.
        if let Some(e) = s.p_where.as_mut() {
            walk(p, e)?;
        }
        if let Some(l) = s.p_group_by.as_mut() {
            for it in &mut l.a {
                walk(p, &mut it.p_expr)?;
            }
        }
        if let Some(e) = s.p_having.as_mut() {
            walk(p, e)?;
        }
        if let Some(l) = s.p_order_by.as_mut() {
            for it in &mut l.a {
                walk(p, &mut it.p_expr)?;
            }
        }
        if let Some((l, o)) = s.p_limit.as_mut() {
            walk(p, l)?;
            if let Some(o) = o {
                walk(p, o)?;
            }
        }
        for it in &mut s.p_src.a {
            if let Some(on) = it.p_on.as_mut() {
                walk(p, on)?;
            }
            if let Some(sub) = it.p_select.as_deref_mut() {
                analyze_subselect(p, ai, src, sub, depth + 1, in_agg_func)?;
            }
            // sqlite3WalkSelectFrom: the table-valued-function arguments.
            if let Some(l) = it.func_args.as_mut() {
                for a in &mut l.a {
                    walk(p, &mut a.p_expr)?;
                }
            }
        }
        cur = s.p_prior.as_deref_mut();
    }
    Ok(())
}

/// `analyzeAggregate` + the `sqlite3WalkExpr` traversal (`walkExpr`).
fn analyze_walk(
    p: &mut Parse,
    ai: usize,
    src: &SrcList,
    in_agg_func: bool,
    e: &mut Expr,
) -> Result<()> {
    analyze_walk_depth(p, ai, src, in_agg_func, 0, e)
}

/// [`analyze_walk`] at walker depth `depth` (the number of SELECTs the
/// walk has entered, `sqlite3WalkerDepthIncrease`).
fn analyze_walk_depth(
    p: &mut Parse,
    ai: usize,
    src: &SrcList,
    in_agg_func: bool,
    depth: u8,
    e: &mut Expr,
) -> Result<()> {
    let op = e.op;
    match op {
        TK_IF_NULL_ROW | TK_AGG_COLUMN | TK_COLUMN => {
            if src.a.iter().any(|it| it.i_cursor == e.i_table) {
                find_or_create_agg_info_column(p, ai, e)?;
            }
        }
        TK_AGG_FUNCTION if !in_agg_func && e.op2 == depth && e.p_agg_info == 0 => {
            return analyze_agg_function(p, ai, e);
        }
        TK_AGG_FUNCTION => {}
        _ if in_agg_func
            && depth == 0
            && !p.wh.p_idx_epr.is_empty()
            && analyze_indexed_expr(p, ai, src, e)? =>
        {
            return Ok(());
        }
        _ => {}
    }
    if e.has(EP_TokenOnly | EP_Leaf) {
        return Ok(());
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        analyze_walk_depth(p, ai, src, in_agg_func, depth, l)?;
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        return analyze_walk_depth(p, ai, src, in_agg_func, depth, r);
    }
    if let Some(sel) = e.x_select.as_deref_mut() {
        // Subqueries area: the walker descends into the subquery
        // (walkerDepth > 0).
        return analyze_subselect(p, ai, src, sel, depth + 1, in_agg_func);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            analyze_walk_depth(p, ai, src, in_agg_func, depth, &mut it.p_expr)?;
        }
    }
    if e.has(EP_WinFunc)
        && let Some(w) = e.y_win.as_deref_mut()
    {
        // walkWindowList(pWalker, pWin, 1)
        for l in [w.p_order_by.as_mut(), w.p_partition.as_mut()]
            .into_iter()
            .flatten()
        {
            for it in &mut l.a {
                analyze_walk_depth(p, ai, src, in_agg_func, depth, &mut it.p_expr)?;
            }
        }
        for x in [
            w.p_filter.as_deref_mut(),
            w.p_start.as_deref_mut(),
            w.p_end.as_deref_mut(),
        ]
        .into_iter()
        .flatten()
        {
            analyze_walk_depth(p, ai, src, in_agg_func, depth, x)?;
        }
    }
    Ok(())
}

/// The `default:` case of `analyzeAggregate`: inside the arguments of an
/// aggregate function (`NC_InAggFunc`), an expression that an index of the
/// FROM clause holds becomes a reference to that index column (an
/// `aCol[]` entry whose `pCExpr` is the expression). Returns whether the
/// walk prunes `e`.
fn analyze_indexed_expr(p: &mut Parse, ai: usize, src: &SrcList, e: &mut Expr) -> Result<bool> {
    let found = p.wh.p_idx_epr.iter().rev().find(|ie| {
        ie.i_data_cur >= 0
            && !ie.b_maybe_null_row
            && !crate::vm::planner::indexed_expr_compare(ie, e, ie.i_data_cur)
    });
    let Some(ie) = found else {
        return Ok(false);
    };
    let (i_data_cur, i_idx_cur, i_idx_col) = (ie.i_data_cur, ie.i_idx_cur, ie.i_idx_col);
    if !src.a.iter().any(|it| it.i_cursor == i_data_cur) || e.p_agg_info != 0 {
        return Ok(false);
    }
    if e.has(super::resolve::EP_SubtArg) && super::subquery::expr_can_return_subtype(e) {
        return Ok(false);
    }
    let mut tmp = Expr {
        op: TK_AGG_COLUMN,
        i_table: i_idx_cur,
        i_column: i_idx_col as i16,
        ..Expr::default()
    };
    find_or_create_agg_info_column(p, ai, &mut tmp)?;
    e.p_agg_info = ai as u32 + 1;
    e.i_agg = tmp.i_agg;
    p.agg.agg_info[ai].a_col[tmp.i_agg as usize].p_c_expr = e.clone();
    Ok(true)
}

/// `optimizeAggregateUseOfIndexedExpr`: an index on expressions drives the
/// loop of a GROUP BY aggregate; recompute the `aCol[]` entries of the
/// aggregate function arguments so that indexed expressions are read from
/// the index.
fn optimize_aggregate_use_of_indexed_expr(
    p: &mut Parse,
    ai: usize,
    n_group_by: i32,
    src: &SrcList,
) -> Result<()> {
    let info = &mut p.agg.agg_info[ai];
    info.a_col.truncate(info.n_accumulator as usize);
    if info.n_sorting_column > 0 {
        let mut mx = n_group_by - 1;
        for c in &info.a_col {
            mx = mx.max(c.i_sorter_column);
        }
        info.n_sorting_column = mx + 1;
    }
    analyze_agg_func_args(p, ai, src)
}

/// `aggregateIdxEprRefToColCallback` walk of `e` (an aggregate function).
fn agg_idx_epr_ref_to_col(p: &Parse, e: &mut Expr) {
    if e.p_agg_info != 0 && !matches!(e.op, TK_AGG_COLUMN | TK_AGG_FUNCTION | TK_IF_NULL_ROW) {
        let info = &p.agg.agg_info[e.p_agg_info as usize - 1];
        if let Some(c) = info.a_col.get(e.i_agg as usize) {
            e.op = TK_AGG_COLUMN;
            e.i_table = c.i_table;
            e.i_column = c.i_column as i16;
            e.flags &= !(EP_Skip | EP_Collate | EP_Unlikely);
            return;
        }
    }
    if e.has(EP_TokenOnly | EP_Leaf) {
        return;
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        agg_idx_epr_ref_to_col(p, l);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        agg_idx_epr_ref_to_col(p, r);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            agg_idx_epr_ref_to_col(p, &mut it.p_expr);
        }
    }
    if e.has(EP_WinFunc)
        && let Some(w) = e.y_win.as_deref_mut()
    {
        for l in [w.p_order_by.as_mut(), w.p_partition.as_mut()]
            .into_iter()
            .flatten()
        {
            for it in &mut l.a {
                agg_idx_epr_ref_to_col(p, &mut it.p_expr);
            }
        }
        for x in [
            w.p_filter.as_deref_mut(),
            w.p_start.as_deref_mut(),
            w.p_end.as_deref_mut(),
        ]
        .into_iter()
        .flatten()
        {
            agg_idx_epr_ref_to_col(p, x);
        }
    }
}

/// `aggregateConvertIndexedExprRefToColumn`: the indexed subexpressions of
/// the aggregate functions tagged by [`optimize_aggregate_use_of_indexed_expr`]
/// become `TK_AGG_COLUMN` reads of the index.
fn aggregate_convert_indexed_expr_ref_to_column(p: &mut Parse, ai: usize) {
    for i in 0..p.agg.agg_info[ai].a_func.len() {
        let mut e = core::mem::take(&mut p.agg.agg_info[ai].a_func[i].p_f_expr);
        agg_idx_epr_ref_to_col(p, &mut e);
        p.agg.agg_info[ai].a_func[i].p_f_expr = e;
    }
}

/// `sqlite3ExprAnalyzeAggregates`.
pub fn sqlite3_expr_analyze_aggregates(
    p: &mut Parse,
    ai: usize,
    src: &SrcList,
    e: &mut Expr,
) -> Result<()> {
    analyze_walk(p, ai, src, false, e)
}

/// `sqlite3ExprAnalyzeAggList`.
pub fn sqlite3_expr_analyze_agg_list(
    p: &mut Parse,
    ai: usize,
    src: &SrcList,
    list: Option<&mut ExprList>,
) -> Result<()> {
    if let Some(list) = list {
        for it in &mut list.a {
            analyze_walk(p, ai, src, false, &mut it.p_expr)?;
        }
    }
    Ok(())
}

/// `analyzeAggFuncArgs`: add `aCol[]` entries for columns used only as
/// arguments of aggregate functions (with `NC_InAggFunc`).
fn analyze_agg_func_args(p: &mut Parse, ai: usize, src: &SrcList) -> Result<()> {
    for i in 0..p.agg.agg_info[ai].a_func.len() {
        let mut e = core::mem::take(&mut p.agg.agg_info[ai].a_func[i].p_f_expr);
        let r = (|| {
            if let Some(list) = e.x_list.as_mut() {
                for it in &mut list.a {
                    analyze_walk(p, ai, src, true, &mut it.p_expr)?;
                }
            }
            if let Some(ob) = e.p_left.as_deref_mut().and_then(|l| l.x_list.as_mut()) {
                for it in &mut ob.a {
                    analyze_walk(p, ai, src, true, &mut it.p_expr)?;
                }
            }
            if e.has(EP_WinFunc)
                && let Some(f) = e
                    .y_win
                    .as_deref_mut()
                    .and_then(|w| w.p_filter.as_deref_mut())
            {
                analyze_walk(p, ai, src, false, f)?;
            }
            Ok(())
        })();
        p.agg.agg_info[ai].a_func[i].p_f_expr = e;
        r?;
    }
    Ok(())
}

/// `assignAggregateRegisters`.
fn assign_aggregate_registers(p: &mut Parse, ai: usize) {
    let n = (p.agg.agg_info[ai].a_col.len() + p.agg.agg_info[ai].a_func.len()) as i32;
    p.agg.agg_info[ai].i_first_reg = p.n_mem + 1;
    p.n_mem += n;
}

// ---------------------------------------------------------------------
// The accumulator (select.c).
// ---------------------------------------------------------------------

/// `resetAccumulator`: NULL every accumulator register and open the
/// DISTINCT / ORDER BY ephemeral tables of the aggregate functions.
fn reset_accumulator(p: &mut Parse, ai: usize) -> Result<()> {
    let info = &p.agg.agg_info[ai];
    let n_reg = (info.a_func.len() + info.a_col.len()) as i32;
    if n_reg == 0 {
        return Ok(());
    }
    if p.z_err_msg.is_some() {
        return Ok(());
    }
    let first = info.i_first_reg;
    if !info.a_func.is_empty() {
        p.may_abort();
    }
    p.v.add_op3(OP_Null, 0, first, first + n_reg - 1);
    for i in 0..p.agg.agg_info[ai].a_func.len() {
        let f = p.agg.agg_info[ai].a_func[i].clone();
        if f.i_distinct >= 0 {
            match f.p_f_expr.x_list.as_ref() {
                Some(list) if list.a.len() == 1 => {
                    let ki = sqlite3_key_info_from_expr_list(p, list, 0, 0)?;
                    let a = p.v.add_op4(
                        OP_OpenEphemeral,
                        f.i_distinct,
                        0,
                        0,
                        P4::KeyInfo(Rc::new(ki)),
                    );
                    p.agg.agg_info[ai].a_func[i].i_dist_addr = a;
                    crate::vm::planner::where_::sqlite3_vdbe_explain(
                        p,
                        0,
                        format!("USE TEMP B-TREE FOR {}(DISTINCT)", f.p_func.name),
                    );
                }
                _ => {
                    let msg = String::from("DISTINCT aggregates must have exactly one argument");
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
            }
        }
        if f.i_ob_tab >= 0 {
            let ob_list = f
                .p_f_expr
                .p_left
                .as_ref()
                .and_then(|l| l.x_list.as_ref())
                .expect("ORDER BY list");
            let n_args = f.p_f_expr.x_list.as_ref().map_or(0, |l| l.n_expr());
            let mut n_extra = 0;
            if !f.b_ob_unique {
                n_extra += 1; // the OP_Sequence column
            }
            if f.b_ob_payload {
                n_extra += n_args;
            }
            if f.b_use_subtype {
                n_extra += n_args;
            }
            let mut ki = sqlite3_key_info_from_expr_list(p, ob_list, 0, n_extra as usize)?;
            if !f.b_ob_unique {
                ki.n_key_field += 1;
            }
            p.v.add_op4(
                OP_OpenEphemeral,
                f.i_ob_tab,
                ob_list.n_expr() + n_extra,
                0,
                P4::KeyInfo(Rc::new(ki)),
            );
            crate::vm::planner::where_::sqlite3_vdbe_explain(
                p,
                0,
                format!("USE TEMP B-TREE FOR {}(ORDER BY)", f.p_func.name),
            );
        }
    }
    Ok(())
}

/// `finalizeAggFunctions`: `OP_AggFinal` for every aggregate function (after
/// replaying the deferred steps of an ORDER BY aggregate).
fn finalize_agg_functions(p: &mut Parse, ai: usize) -> Result<()> {
    for i in 0..p.agg.agg_info[ai].a_func.len() {
        if p.z_err_msg.is_some() {
            return Ok(());
        }
        let f = p.agg.agg_info[ai].a_func[i].clone();
        let n_list = f.p_f_expr.x_list.as_ref().map_or(0, |l| l.n_expr());
        let func_reg = p.agg.agg_info[ai].func_reg(i);
        if f.i_ob_tab >= 0 {
            let n_arg = n_list;
            let reg_agg = p.get_temp_range(n_arg);
            let n_key = if !f.b_ob_payload {
                0
            } else {
                let n = f
                    .p_f_expr
                    .p_left
                    .as_ref()
                    .and_then(|l| l.x_list.as_ref())
                    .map_or(0, |l| l.n_expr());
                n + i32::from(!f.b_ob_unique)
            };
            let i_top = p.v.add_op1(OP_Rewind, f.i_ob_tab);
            for j in (0..n_arg).rev() {
                p.v.add_op3(OP_Column, f.i_ob_tab, n_key + j, reg_agg + j);
            }
            if f.b_use_subtype {
                let reg_subtype = p.get_temp_reg();
                let i_base_col = n_key + n_arg + i32::from(!f.b_ob_payload && !f.b_ob_unique);
                for j in (0..n_arg).rev() {
                    p.v.add_op3(OP_Column, f.i_ob_tab, i_base_col + j, reg_subtype);
                    p.v.add_op2(OP_SetSubtype, reg_subtype, reg_agg + j);
                }
                p.release_temp_reg(reg_subtype);
            }
            p.v.add_op3(OP_AggStep, 0, reg_agg, func_reg);
            p.v.append_p4(P4::FuncDef(Rc::clone(&f.p_func)));
            p.v.change_p5(n_arg as u16);
            p.v.add_op2(OP_Next, f.i_ob_tab, i_top + 1);
            p.v.jump_here(i_top);
            p.release_temp_range(reg_agg, n_arg);
        }
        p.v.add_op2(OP_AggFinal, func_reg, n_list);
        p.v.append_p4(P4::FuncDef(Rc::clone(&f.p_func)));
    }
    Ok(())
}

/// `updateAccumulator`: step every aggregate with the current row, and
/// load the bare accumulator columns (only when `regAcc`/the min/max
/// "magnet" register allows).
fn update_accumulator(p: &mut Parse, reg_acc: i32, ai: usize, e_distinct_type: u8) -> Result<()> {
    if p.z_err_msg.is_some() {
        return Ok(());
    }
    let mut reg_hit = 0;
    let mut addr_hit_test = 0;
    let n_accumulator = p.agg.agg_info[ai].n_accumulator;
    p.agg.agg_info[ai].direct_mode = true;
    for i in 0..p.agg.agg_info[ai].a_func.len() {
        let f = p.agg.agg_info[ai].a_func[i].clone();
        let func_reg = p.agg.agg_info[ai].func_reg(i);
        let mut addr_next = 0;
        let p_list = f.p_f_expr.x_list.as_ref();
        if f.p_f_expr.has(EP_WinFunc) {
            let p_filter = f
                .p_f_expr
                .y_win
                .as_ref()
                .and_then(|w| w.p_filter.as_deref());
            if n_accumulator != 0 && f.p_func.func_flags & SQLITE_FUNC_NEEDCOLL != 0 && reg_acc != 0
            {
                if reg_hit == 0 {
                    reg_hit = p.alloc_mem();
                }
                p.v.add_op2(OP_Copy, reg_acc, reg_hit);
            }
            addr_next = p.make_label();
            if let Some(flt) = p_filter {
                sqlite3_expr_if_false(p, flt, addr_next, SQLITE_JUMPIFNULL)?;
            }
        }
        let n_arg;
        let reg_agg;
        let mut reg_agg_sz = 0;
        let reg_distinct;
        if f.i_ob_tab >= 0 {
            let list = p_list.expect("ORDER BY aggregate has arguments");
            n_arg = list.n_expr();
            let ob_list = f
                .p_f_expr
                .p_left
                .as_ref()
                .and_then(|l| l.x_list.as_ref())
                .expect("ORDER BY list");
            reg_agg_sz = ob_list.n_expr();
            if !f.b_ob_unique {
                reg_agg_sz += 1;
            }
            if f.b_ob_payload {
                reg_agg_sz += n_arg;
            }
            if f.b_use_subtype {
                reg_agg_sz += n_arg;
            }
            reg_agg_sz += 1; // the MakeRecord result
            reg_agg = p.get_temp_range(reg_agg_sz);
            let mut rd = reg_agg;
            sqlite3_expr_code_expr_list(p, ob_list, reg_agg, 0, SQLITE_ECEL_DUP)?;
            let mut jj = ob_list.n_expr();
            if !f.b_ob_unique {
                p.v.add_op2(OP_Sequence, f.i_ob_tab, reg_agg + jj);
                jj += 1;
            }
            if f.b_ob_payload {
                rd = reg_agg + jj;
                sqlite3_expr_code_expr_list(p, list, rd, 0, SQLITE_ECEL_DUP)?;
                jj += n_arg;
            }
            if f.b_use_subtype {
                let reg_base = if f.b_ob_payload { rd } else { reg_agg };
                for kk in 0..n_arg {
                    p.v.add_op2(OP_GetSubtype, reg_base + kk, reg_agg + jj);
                    jj += 1;
                }
            }
            reg_distinct = rd;
        } else if let Some(list) = p_list {
            n_arg = list.n_expr();
            reg_agg = p.get_temp_range(n_arg);
            reg_distinct = reg_agg;
            sqlite3_expr_code_expr_list(p, list, reg_agg, 0, SQLITE_ECEL_DUP)?;
        } else {
            n_arg = 0;
            reg_agg = 0;
            reg_distinct = 0;
        }
        if f.i_distinct >= 0
            && let Some(list) = p_list
        {
            if addr_next == 0 {
                addr_next = p.make_label();
            }
            let d = code_distinct(
                p,
                e_distinct_type,
                f.i_distinct,
                addr_next,
                list,
                reg_distinct,
            )?;
            p.agg.agg_info[ai].a_func[i].i_distinct = d;
        }
        if f.i_ob_tab >= 0 {
            // Insert a new record into the ORDER BY table.
            p.v.add_op3(
                OP_MakeRecord,
                reg_agg,
                reg_agg_sz - 1,
                reg_agg + reg_agg_sz - 1,
            );
            p.v.add_op4_int(
                OP_IdxInsert,
                f.i_ob_tab,
                reg_agg + reg_agg_sz - 1,
                reg_agg,
                reg_agg_sz - 1,
            );
            p.release_temp_range(reg_agg, reg_agg_sz);
        } else {
            if f.p_func.func_flags & SQLITE_FUNC_NEEDCOLL != 0 {
                let list = p_list.expect("NEEDCOLL aggregate has arguments");
                let mut p_coll = None;
                for it in &list.a {
                    p_coll = sqlite3_expr_coll_seq(p, &it.p_expr)?;
                    if p_coll.is_some() {
                        break;
                    }
                }
                let p_coll = p_coll.unwrap_or_else(CollSeq::binary);
                if reg_hit == 0 && n_accumulator != 0 {
                    reg_hit = p.alloc_mem();
                }
                p.v.add_op4(OP_CollSeq, reg_hit, 0, 0, P4::CollSeq(p_coll));
            }
            p.v.add_op3(OP_AggStep, 0, reg_agg, func_reg);
            p.v.append_p4(P4::FuncDef(Rc::clone(&f.p_func)));
            p.v.change_p5(n_arg as u16);
            p.release_temp_range(reg_agg, n_arg);
        }
        if addr_next != 0 {
            p.resolve_label(addr_next);
        }
        if p.z_err_msg.is_some() {
            return Ok(());
        }
    }
    if reg_hit == 0 && n_accumulator != 0 {
        reg_hit = reg_acc;
    }
    if reg_hit != 0 {
        addr_hit_test = p.v.add_op1(OP_If, reg_hit);
    }
    for i in 0..n_accumulator as usize {
        let c = p.agg.agg_info[ai].a_col[i].p_c_expr.clone();
        let r = p.agg.agg_info[ai].column_reg(i);
        sqlite3_expr_code(p, &c, r)?;
    }
    p.agg.agg_info[ai].direct_mode = false;
    if addr_hit_test != 0 {
        p.v.jump_here_or_pop_inst(addr_hit_test);
    }
    Ok(())
}

/// `minMaxQuery`: whether the single aggregate `pFunc` is `min(x)` or
/// `max(x)`, and the ORDER BY that lets the planner find it first.
fn min_max_query(f: &Expr) -> (u16, Option<ExprList>) {
    let Some(list) = f.x_list.as_ref() else {
        return (WHERE_ORDERBY_NORMAL, None);
    };
    if list.a.len() != 1 || f.has(EP_WinFunc) {
        return (WHERE_ORDERBY_NORMAL, None);
    }
    let z_func = f.u_token.as_deref().unwrap_or("");
    let (e_ret, sort_flags) = if z_func.eq_ignore_ascii_case("min") {
        let s = if sqlite3_expr_can_be_null(&list.a[0].p_expr) {
            KEYINFO_ORDER_BIGNULL
        } else {
            0
        };
        (WHERE_ORDERBY_MIN, s)
    } else if z_func.eq_ignore_ascii_case("max") {
        (WHERE_ORDERBY_MAX, KEYINFO_ORDER_DESC)
    } else {
        return (WHERE_ORDERBY_NORMAL, None);
    };
    let mut ob = list.clone();
    ob.a[0].sort_flags = sort_flags;
    (e_ret, Some(ob))
}

/// `isSimpleCount`: the table of `SELECT count(*) FROM <tbl>`, if that is
/// the query.
fn is_simple_count(p: &Parse, sel: &Select, ai: usize) -> Option<Rc<Table>> {
    let info = &p.agg.agg_info[ai];
    if sel.p_where.is_some()
        || sel.p_e_list.a.len() != 1
        || sel.p_src.a.len() != 1
        || info.a_func.len() != 1
        || sel.p_having.is_some()
        || sel.p_src.a[0].p_select.is_some()
    {
        // (`fg.isSubquery`: subqueries area.)
        return None;
    }
    let tab = sel.p_src.a[0].p_tab.clone()?;
    if tab.is_virtual() {
        return None;
    }
    let e = &sel.p_e_list.a[0].p_expr;
    if e.op != TK_AGG_FUNCTION || e.p_agg_info as usize != ai + 1 {
        return None;
    }
    if info.a_func[0].p_func.func_flags & SQLITE_FUNC_COUNT == 0 {
        return None;
    }
    if e.has(EP_Distinct | EP_WinFunc) {
        return None;
    }
    Some(tab)
}

// ---------------------------------------------------------------------
// havingToWhere.
// ---------------------------------------------------------------------

/// `sqlite3IsBinary`: BINARY (or RTRIM, which shares `binCollFunc`).
fn is_binary(c: &CollSeq) -> bool {
    c.name.eq_ignore_ascii_case("BINARY") || c.name.eq_ignore_ascii_case("RTRIM")
}

/// `exprIsBinaryGroupByTerm`.
fn expr_is_binary_group_by_term(p: &Parse, e: &Expr, gb: &ExprList) -> Result<bool> {
    for it in &gb.a {
        if sqlite3_expr_compare(Some(e), Some(&it.p_expr), -1) < 2 {
            let c = sqlite3_expr_coll_seq(p, &it.p_expr)?.unwrap_or_else(CollSeq::binary);
            if is_binary(&c) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `sqlite3ExprDataType`.
fn expr_data_type(mut e: Option<&Expr>) -> u8 {
    while let Some(x) = e {
        match x.op {
            TK_COLLATE | TK_IF_NULL_ROW | TK_UPLUS => e = x.p_left.as_deref(),
            TK_NULL => e = None,
            TK_STRING => return 0x02,
            TK_BLOB => return 0x04,
            TK_CONCAT => return 0x06,
            TK_VARIABLE | TK_AGG_FUNCTION | TK_FUNCTION => return 0x07,
            TK_COLUMN | TK_AGG_COLUMN | TK_SELECT | TK_CAST | TK_SELECT_COLUMN | TK_VECTOR => {
                let aff = sqlite3_expr_affinity(x);
                if aff >= crate::vm::schema::SQLITE_AFF_NUMERIC {
                    return 0x05;
                }
                if aff == SQLITE_AFF_TEXT {
                    return 0x06;
                }
                return 0x07;
            }
            TK_CASE => {
                let mut res = 0;
                let list = x.x_list.as_ref().expect("CASE list");
                let n = list.a.len();
                let mut ii = 1;
                while ii < n {
                    res |= expr_data_type(Some(&list.a[ii].p_expr));
                    ii += 2;
                }
                if n % 2 == 1 {
                    res |= expr_data_type(Some(&list.a[n - 1].p_expr));
                }
                return res;
            }
            _ => return 0x01,
        }
    }
    0
}

const GBOP_GROUPBY: u8 = 0x01;
const GBOP_INEXACT: u8 = 0x02;
const GBOP_NOAFF: u8 = 0x04;
const GBOP_TEXT: u8 = 0x08;

/// `exprScanOperand`.
fn expr_scan_operand(p: &Parse, op: Option<&Expr>, gb: &ExprList) -> Result<u8> {
    let mut m = 0;
    if let Some(op) = op {
        let aff = sqlite3_expr_affinity(op);
        if expr_is_binary_group_by_term(p, op, gb)? {
            m |= GBOP_GROUPBY;
            if aff <= crate::vm::schema::SQLITE_AFF_NONE {
                m |= GBOP_NOAFF;
            }
            if aff != SQLITE_AFF_TEXT && op.op != TK_CONCAT {
                m |= GBOP_INEXACT;
            }
            // sqlite3ExprTextMayBeNumeric (COLFLAG_NOTTEXT is only set on
            // subquery columns).
            if aff == SQLITE_AFF_TEXT && expr_data_type(Some(op)) & 0x01 != 0 {
                m |= GBOP_INEXACT | GBOP_NOAFF;
            }
        }
        if aff == SQLITE_AFF_TEXT {
            m |= GBOP_TEXT;
        }
    }
    Ok(m)
}

/// `exprGroupByOperandUnsafe`.
fn expr_group_by_operand_unsafe(p: &Parse, e: &Expr, gb: &ExprList) -> Result<bool> {
    let mut b_cmp = false;
    let mut b_other = false;
    match e.op {
        TK_EQ | TK_NE | TK_LT | TK_LE | TK_GT | TK_GE | TK_IS | TK_ISNOT | TK_IN | TK_BETWEEN => {
            b_cmp = true;
        }
        TK_ISNULL | TK_NOTNULL | TK_AND | TK_OR | TK_NOT => {}
        _ => b_other = true,
    }
    let mut m = expr_scan_operand(p, e.p_left.as_deref(), gb)?;
    m |= expr_scan_operand(p, e.p_right.as_deref(), gb)?;
    if let Some(list) = &e.x_list {
        for it in &list.a {
            let mut mx = expr_scan_operand(p, Some(&it.p_expr), gb)?;
            if e.op == TK_IN && mx & GBOP_INEXACT != 0 {
                mx |= GBOP_NOAFF;
            }
            m |= mx;
        }
    }
    if m & GBOP_GROUPBY == 0 {
        return Ok(false);
    }
    if b_other {
        return Ok(m & GBOP_INEXACT != 0);
    }
    Ok(b_cmp && m & (GBOP_NOAFF | GBOP_TEXT) == (GBOP_NOAFF | GBOP_TEXT))
}

/// `sqlite3ExprIsConstantOrGroupBy` (`exprNodeIsConstantOrGroupBy` +
/// `exprNodeIsConstant` with eCode 1).
pub(super) fn is_constant_or_group_by(p: &Parse, e: &Expr, gb: &ExprList) -> Result<bool> {
    if expr_is_binary_group_by_term(p, e, gb)? {
        return Ok(true);
    }
    if e.x_select.is_some() {
        return Ok(false);
    }
    if expr_group_by_operand_unsafe(p, e, gb)? {
        return Ok(false);
    }
    match e.op {
        TK_FUNCTION => {
            if e.has(EP_WinFunc) {
                return Ok(false);
            }
            if !e.has(EP_ConstFunc) {
                // exprNodeIsConstantFunction
                let n = match &e.x_list {
                    Some(list) if !e.has(EP_TokenOnly) => {
                        for it in &list.a {
                            if !is_constant_or_group_by(p, &it.p_expr, gb)? {
                                return Ok(false);
                            }
                        }
                        list.n_expr()
                    }
                    _ => 0,
                };
                let name = e.u_token.as_deref().unwrap_or("");
                return Ok(sqlite3_find_function(name, n).is_some_and(|d| {
                    !d.x_finalize
                        && d.func_flags
                            & (super::func::SQLITE_FUNC_CONSTANT | super::func::SQLITE_FUNC_SLOCHNG)
                            != 0
                }));
            }
        }
        TK_ID
            if e.u_token.as_deref().is_some_and(|z| {
                z.eq_ignore_ascii_case("true") || z.eq_ignore_ascii_case("false")
            }) && e.p_left.is_none() =>
        {
            return Ok(true);
        }
        TK_ID | TK_COLUMN | TK_AGG_FUNCTION | TK_AGG_COLUMN => {
            if !e.has(EP_FixedCol) {
                return Ok(false);
            }
        }
        TK_IF_NULL_ROW | TK_REGISTER | TK_RAISE => return Ok(false),
        _ => {}
    }
    if e.has(EP_TokenOnly | EP_Leaf) {
        return Ok(true);
    }
    if let Some(l) = &e.p_left
        && !is_constant_or_group_by(p, l, gb)?
    {
        return Ok(false);
    }
    if let Some(r) = &e.p_right
        && !is_constant_or_group_by(p, r, gb)?
    {
        return Ok(false);
    }
    if let Some(list) = &e.x_list {
        for it in &list.a {
            if !is_constant_or_group_by(p, &it.p_expr, gb)? {
                return Ok(false);
            }
        }
    }
    Ok(true)
}

/// `sqlite3ExprAnd`.
fn sqlite3_expr_and(l: Option<Expr>, r: Expr) -> Expr {
    match l {
        None => r,
        Some(l) => {
            let f = l.flags | r.flags;
            if f & (EP_OuterON | EP_InnerON | EP_IsFalse | EP_HasFunc) == EP_IsFalse {
                let mut e = Expr::int(0);
                e.op2 = 1;
                e
            } else {
                Expr::pexpr(TK_AND, Some(l), Some(r))
            }
        }
    }
}

/// `havingToWhereExprCb` over the HAVING tree.
fn having_to_where_walk(
    p: &Parse,
    e: &mut Expr,
    gb: &ExprList,
    w: &mut Option<Expr>,
) -> Result<()> {
    if e.op != TK_AND {
        if is_constant_or_group_by(p, e, gb)? && !expr_always_false(e) && e.p_agg_info == 0 {
            let moved = core::mem::replace(e, Expr::int(1));
            *w = Some(sqlite3_expr_and(w.take(), moved));
        }
        return Ok(());
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        having_to_where_walk(p, l, gb, w)?;
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        having_to_where_walk(p, r, gb, w)?;
    }
    Ok(())
}

/// `havingToWhere`: move HAVING terms that only involve constants and
/// BINARY GROUP BY terms into the WHERE clause.
fn having_to_where(p: &Parse, sel: &mut Select) -> Result<()> {
    let gb = sel.p_group_by.clone().unwrap_or_default();
    let mut w = sel.p_where.take();
    let r = match sel.p_having.as_mut() {
        Some(h) => having_to_where_walk(p, h, &gb, &mut w),
        None => Ok(()),
    };
    sel.p_where = w;
    r
}

// ---------------------------------------------------------------------
// sqlite3Select, aggregate branch (tag-select-0800).
// ---------------------------------------------------------------------

/// The aggregate branch of `sqlite3Select`: the query has aggregate
/// functions, a GROUP BY clause, or both.
pub(super) fn sqlite3_select_aggregate(
    p: &mut Parse,
    sel: &mut Select,
    dest: &mut SelectDest,
    s_sort: &mut SortCtx,
    s_distinct: &mut DistinctCtx,
) -> Result<()> {
    let mut order_by_grp = false;
    if let Some(gb) = sel.p_group_by.as_mut() {
        if sel.n_select_row > 66 {
            sel.n_select_row = 66;
        }
        if copy_sort_order(gb, s_sort.p_order_by.as_ref())
            && expr_list_compare(gb, s_sort.p_order_by.as_ref().expect("ORDER BY")) == 0
        {
            order_by_grp = true;
        }
    } else {
        sel.n_select_row = 0;
    }

    let addr_end = p.make_label();

    // Convert TK_COLUMN nodes into TK_AGG_COLUMN and make entries in the
    // AggInfo for all TK_AGG_FUNCTION nodes.
    let ai = p.agg.agg_info.len();
    p.agg.agg_info.push(AggInfo {
        sel_id: sel.sel_id,
        n_sorting_column: sel.p_group_by.as_ref().map_or(0, |g| g.n_expr()),
        p_group_by: sel.p_group_by.clone(),
        ..AggInfo::default()
    });
    let src = sel.p_src.clone();
    sqlite3_expr_analyze_agg_list(p, ai, &src, Some(&mut sel.p_e_list))?;
    sqlite3_expr_analyze_agg_list(p, ai, &src, s_sort.p_order_by.as_mut())?;
    if s_sort.p_order_by.is_some() {
        sel.p_order_by = s_sort.p_order_by.clone();
    }
    if sel.p_having.is_some() {
        if sel.p_group_by.is_some() {
            having_to_where(p, sel)?;
        }
        if let Some(h) = sel.p_having.as_mut() {
            sqlite3_expr_analyze_aggregates(p, ai, &src, h)?;
        }
    }
    p.agg.agg_info[ai].n_accumulator = p.agg.agg_info[ai].a_col.len() as i32;
    let (min_max_flag, p_min_max_order_by) = if sel.p_group_by.is_none()
        && sel.p_having.is_none()
        && p.agg.agg_info[ai].a_func.len() == 1
    {
        min_max_query(&p.agg.agg_info[ai].a_func[0].p_f_expr)
    } else {
        (WHERE_ORDERBY_NORMAL, None)
    };
    analyze_agg_func_args(p, ai, &src)?;
    let sel_id = sel.sel_id;

    if let Some(gb) = sel.p_group_by.clone() {
        let n_gb = gb.n_expr();
        let mut p_distinct: Option<ExprList> = None;
        let mut dist_flag: u16 = 0;
        {
            let info = &p.agg.agg_info[ai];
            if info.a_func.len() == 1
                && info.a_func[0].i_distinct >= 0
                && let Some(list) = info.a_func[0].p_f_expr.x_list.as_ref()
            {
                let mut d = gb.clone();
                d.append(list.a[0].p_expr.clone());
                p_distinct = Some(d);
                dist_flag = WHERE_WANT_DISTINCT | WHERE_AGG_DISTINCT;
            }
        }

        // The sorting index for GROUP BY (made a no-op if not needed).
        let sorting_idx = p.n_tab;
        p.n_tab += 1;
        p.agg.agg_info[ai].sorting_idx = sorting_idx;
        let n_col_all = p.agg.agg_info[ai].a_col.len();
        let key_info = Rc::new(sqlite3_key_info_from_expr_list(p, &gb, 0, n_col_all)?);
        let n_sorting_column = p.agg.agg_info[ai].n_sorting_column;
        let addr_sorting_idx = p.v.add_op4(
            OP_SorterOpen,
            sorting_idx,
            n_sorting_column,
            0,
            P4::KeyInfo(Rc::clone(&key_info)),
        );

        // Memory locations used by GROUP BY aggregate processing.
        let i_use_flag = p.alloc_mem();
        let i_abort_flag = p.alloc_mem();
        let reg_output_row = p.alloc_mem();
        let addr_output_row_label = p.make_label();
        let reg_reset = p.alloc_mem();
        let addr_reset = p.make_label();
        let i_a_mem = p.n_mem + 1;
        p.n_mem += n_gb;
        let i_b_mem = p.n_mem + 1;
        p.n_mem += n_gb;
        p.v.add_op2(OP_Integer, 0, i_abort_flag);
        p.v.comment("clear abort flag");
        p.v.add_op3(OP_Null, 0, i_a_mem, i_a_mem + n_gb - 1);
        sqlite3_expr_null_register_range(p, i_a_mem, n_gb)?;

        // Begin a loop that extracts all source rows in GROUP BY order.
        p.v.add_op2(OP_Gosub, reg_reset, addr_reset);
        let wflags = (if s_distinct.is_tnct == 2 {
            WHERE_DISTINCTBY
        } else {
            WHERE_GROUPBY
        }) | (if order_by_grp { WHERE_SORTBYGROUP } else { 0 })
            | dist_flag;
        let w = sqlite3_where_begin(
            p,
            &sel.p_src,
            sel.p_where.as_ref(),
            Some(&gb),
            p_distinct.as_ref(),
            Some(sel),
            wflags,
            0,
        )?;
        if !p.wh.p_idx_epr.is_empty() {
            optimize_aggregate_use_of_indexed_expr(p, ai, n_gb, &src)?;
        }
        assign_aggregate_registers(p, ai);
        let e_dist = w.is_distinct();
        let mut w = Some(w);
        let group_by_sort;
        let mut sort_p_tab = 0;
        let mut sort_out = 0;
        if w.as_ref().expect("where").is_ordered() == n_gb {
            // The planner delivers rows in GROUP BY order: no sorting.
            group_by_sort = false;
        } else {
            // Push each row into the sorting index, then loop over it.
            let z = if s_distinct.is_tnct != 0 && sel.sel_flags & SF_Distinct == 0 {
                "DISTINCT"
            } else {
                "GROUP BY"
            };
            use crate::vm::planner::where_::{
                sqlite3_vdbe_scan_status_counters, sqlite3_vdbe_scan_status_range,
            };
            let addr_exp = crate::vm::planner::where_::sqlite3_vdbe_explain(
                p,
                0,
                format!("USE TEMP B-TREE FOR {z}"),
            );
            group_by_sort = true;
            let mut n_col = n_gb;
            let mut j = n_gb;
            for c in &p.agg.agg_info[ai].a_col {
                if c.i_sorter_column >= j {
                    n_col += 1;
                    j += 1;
                }
            }
            let reg_base = p.get_temp_range(n_col);
            sqlite3_expr_code_expr_list(p, &gb, reg_base, 0, 0)?;
            let mut j = n_gb;
            p.agg.agg_info[ai].direct_mode = true;
            for i in 0..p.agg.agg_info[ai].a_col.len() {
                let c = p.agg.agg_info[ai].a_col[i].clone();
                if c.i_sorter_column >= j {
                    sqlite3_expr_code(p, &c.p_c_expr, j + reg_base)?;
                    j += 1;
                }
            }
            p.agg.agg_info[ai].direct_mode = false;
            let reg_record = p.get_temp_reg();
            let here = p.v.current_addr();
            sqlite3_vdbe_scan_status_counters(p, addr_exp, 0, here);
            p.v.add_op3(OP_MakeRecord, reg_base, n_col, reg_record);
            p.v.add_op2(OP_SorterInsert, sorting_idx, reg_record);
            let at = p.v.current_addr() - 2;
            sqlite3_vdbe_scan_status_range(p, addr_exp, at, -1);
            p.release_temp_reg(reg_record);
            p.release_temp_range(reg_base, n_col);
            sqlite3_where_end(p, w.take().expect("where"))?;
            sort_p_tab = p.n_tab;
            p.n_tab += 1;
            p.agg.agg_info[ai].sorting_idx_p_tab = sort_p_tab;
            sort_out = p.get_temp_reg();
            let here = p.v.current_addr();
            sqlite3_vdbe_scan_status_counters(p, addr_exp, here, 0);
            p.v.add_op3(OP_OpenPseudo, sort_p_tab, sort_out, n_col);
            p.v.add_op2(OP_SorterSort, sorting_idx, addr_end);
            p.v.comment("GROUP BY sort");
            p.agg.agg_info[ai].use_sorting_idx = true;
            sqlite3_vdbe_scan_status_range(p, addr_exp, -1, sort_p_tab);
            sqlite3_vdbe_scan_status_range(p, addr_exp, -1, sorting_idx);
        }
        if !p.wh.p_idx_epr.is_empty() {
            aggregate_convert_indexed_expr_ref_to_column(p, ai);
        }

        // The GROUP BY index or sort delivers rows in ORDER BY order: cancel
        // the ORDER BY sorter.
        if order_by_grp && (group_by_sort || w.as_ref().is_some_and(|w| w.is_sorted())) {
            s_sort.p_order_by = None;
            p.v.change_to_noop(s_sort.addr_sort_index);
        }

        // Evaluate the current GROUP BY terms into b0, b1, ... and compare
        // them with the previous row's a0, a1, ...
        let addr_top_of_loop = p.v.current_addr();
        if group_by_sort {
            p.v.add_op3(OP_SorterData, sorting_idx, sort_out, sort_p_tab);
        }
        for j in 0..n_gb {
            let i_order_by_col = gb.a[j as usize].i_order_by_col as usize;
            if group_by_sort {
                p.v.add_op3(OP_Column, sort_p_tab, j, i_b_mem + j);
            } else {
                p.agg.agg_info[ai].direct_mode = true;
                sqlite3_expr_code(p, &gb.a[j as usize].p_expr, i_b_mem + j)?;
            }
            if i_order_by_col != 0 {
                let mut px = &mut sel.p_e_list.a[i_order_by_col - 1].p_expr;
                while sqlite3_expr_skip_collate_and_likely(px).op == TK_IF_NULL_ROW {
                    px = super::window::skip_collate_and_likely_mut(px)
                        .p_left
                        .as_deref_mut()
                        .expect("TK_IF_NULL_ROW operand");
                }
                let base = sqlite3_expr_skip_collate_and_likely(px);
                if base.op != TK_AGG_COLUMN && base.op != TK_REGISTER {
                    sqlite3_expr_to_register(px, i_a_mem + j);
                }
            }
        }
        p.v.add_op4(
            OP_Compare,
            i_a_mem,
            i_b_mem,
            n_gb,
            P4::KeyInfo(Rc::clone(&key_info)),
        );
        let addr1 = p.v.current_addr();
        p.v.add_op3(OP_Jump, addr1 + 1, 0, addr1 + 1);

        // On a change of group: copy b* to a*, output the finished group and
        // reset the accumulator.
        p.v.add_op2(OP_Gosub, reg_output_row, addr_output_row_label);
        p.v.comment(format!("output one row of {sel_id}"));
        p.v.add_op3(OP_Move, i_b_mem, i_a_mem, n_gb);
        p.v.add_op2(OP_IfPos, i_abort_flag, addr_end);
        p.v.comment("check abort flag");
        p.v.add_op2(OP_Gosub, reg_reset, addr_reset);
        p.v.comment(format!("reset accumulator {sel_id}"));

        // Update the accumulators with the current row.
        p.v.jump_here(addr1);
        update_accumulator(p, i_use_flag, ai, e_dist)?;
        p.v.add_op2(OP_Integer, 1, i_use_flag);
        p.v.comment(format!("indicate data in accumulator {sel_id}"));

        // End of the loop.
        if group_by_sort {
            p.v.add_op2(OP_SorterNext, sorting_idx, addr_top_of_loop);
        } else {
            sqlite3_where_end(p, w.take().expect("where"))?;
            p.v.change_to_noop(addr_sorting_idx);
        }

        // Output the final row of result.
        p.v.add_op2(OP_Gosub, reg_output_row, addr_output_row_label);
        p.v.comment(format!("output final row of {sel_id}"));
        p.v.goto(addr_end);

        // The output subroutine.
        let addr_set_abort = p.v.current_addr();
        p.v.add_op2(OP_Integer, 1, i_abort_flag);
        p.v.comment("set abort flag");
        p.v.add_op1(OP_Return, reg_output_row);
        p.resolve_label(addr_output_row_label);
        let addr_output_row = p.v.current_addr();
        p.v.add_op2(OP_IfPos, i_use_flag, addr_output_row + 2);
        p.v.comment(format!("Groupby result generator entry point {sel_id}"));
        p.v.add_op1(OP_Return, reg_output_row);
        finalize_agg_functions(p, ai)?;
        if let Some(h) = sel.p_having.clone() {
            sqlite3_expr_if_false(p, &h, addr_output_row + 1, SQLITE_JUMPIFNULL)?;
        }
        let d = *s_distinct;
        select_inner_loop(
            p,
            sel,
            -1,
            Some(s_sort),
            Some(&d),
            dest,
            addr_output_row + 1,
            addr_set_abort,
        )?;
        p.v.add_op1(OP_Return, reg_output_row);
        p.v.comment(format!("end groupby result generator {sel_id}"));

        // The reset subroutine.
        p.resolve_label(addr_reset);
        reset_accumulator(p, ai)?;
        p.v.add_op2(OP_Integer, 0, i_use_flag);
        p.v.comment(format!("indicate accumulator {sel_id} empty"));
        p.v.add_op1(OP_Return, reg_reset);

        if dist_flag != 0 && e_dist != WHERE_DISTINCT_NOOP {
            let f = &p.agg.agg_info[ai].a_func[0];
            let (i_distinct, i_dist_addr) = (f.i_distinct, f.i_dist_addr);
            fix_distinct_open_eph(p, e_dist, i_distinct, i_dist_addr);
        }
    } else if let Some(tab) = is_simple_count(p, sel, ai) {
        // SELECT count(*) FROM <tbl>: OP_Count on the table or its
        // smallest index.
        let i_db = tab.i_db;
        let i_csr = p.n_tab;
        p.n_tab += 1;
        p.code_verify_schema(i_db);
        super::build::sqlite3_table_lock(p, i_db, tab.tnum, false, &tab.name);
        let mut p_best = if tab.has_rowid() {
            None
        } else {
            super::build::sqlite3_primary_key_index(&tab).cloned()
        };
        if !sel.p_src.a[0].not_indexed {
            for idx in &tab.p_index {
                if idx.sz_idx_row < tab.sz_tab_row
                    && idx.p_part_idx_where.is_none()
                    && p_best
                        .as_ref()
                        .is_none_or(|b| idx.sz_idx_row < b.sz_idx_row)
                {
                    p_best = Some(Rc::clone(idx));
                }
            }
        }
        let i_root = p_best.as_ref().map_or(tab.tnum, |b| b.tnum);
        p.v.add_op4_int(OP_OpenRead, i_csr, i_root as i32, i_db, 1);
        if let Some(b) = &p_best {
            let ki = sqlite3_key_info_of_index(p, b)?;
            p.v.change_p4(-1, P4::KeyInfo(Rc::new(ki)));
        }
        assign_aggregate_registers(p, ai);
        let r = p.agg.agg_info[ai].func_reg(0);
        p.v.add_op2(OP_Count, i_csr, r);
        p.v.add_op1(OP_Close, i_csr);
        // explainSimpleCount
        if p.explain == 2 {
            let cover = p_best
                .as_ref()
                .filter(|b| tab.has_rowid() || !b.is_primary_key());
            let z = match cover {
                Some(b) => format!("SCAN {} USING COVERING INDEX {}", tab.name, b.name),
                None => format!("SCAN {}", tab.name),
            };
            crate::vm::planner::where_::sqlite3_vdbe_explain(p, 0, z);
        }
    } else {
        // The general case of an aggregate query without GROUP BY.
        let mut reg_acc = 0;
        let mut p_distinct: Option<ExprList> = None;
        let mut dist_flag: u16 = 0;
        {
            let info = &p.agg.agg_info[ai];
            if info.n_accumulator != 0 {
                let mut i = 0;
                while i < info.a_func.len() {
                    let f = &info.a_func[i];
                    if !f.p_f_expr.has(EP_WinFunc)
                        && f.p_func.func_flags & SQLITE_FUNC_NEEDCOLL != 0
                    {
                        break;
                    }
                    i += 1;
                }
                if i == info.a_func.len() {
                    reg_acc = p.alloc_mem();
                    p.v.add_op2(OP_Integer, 0, reg_acc);
                }
            } else if info.a_func.len() == 1 && info.a_func[0].i_distinct >= 0 {
                p_distinct = info.a_func[0].p_f_expr.x_list.clone();
                if p_distinct.is_some() {
                    dist_flag = WHERE_WANT_DISTINCT | WHERE_AGG_DISTINCT;
                }
            }
        }
        assign_aggregate_registers(p, ai);
        reset_accumulator(p, ai)?;
        let w = sqlite3_where_begin(
            p,
            &sel.p_src,
            sel.p_where.as_ref(),
            p_min_max_order_by.as_ref(),
            p_distinct.as_ref(),
            Some(sel),
            min_max_flag | dist_flag,
            0,
        )?;
        let e_dist = w.is_distinct();
        update_accumulator(p, reg_acc, ai, e_dist)?;
        if e_dist != WHERE_DISTINCT_NOOP
            && let Some(f) = p.agg.agg_info[ai].a_func.first()
        {
            let (i_distinct, i_dist_addr) = (f.i_distinct, f.i_dist_addr);
            fix_distinct_open_eph(p, e_dist, i_distinct, i_dist_addr);
        }
        if reg_acc != 0 {
            p.v.add_op2(OP_Integer, 1, reg_acc);
        }
        if min_max_flag != 0 {
            w.min_max_opt_early_out(p);
        }
        sqlite3_where_end(p, w)?;
        finalize_agg_functions(p, ai)?;
    }
    if sel.p_group_by.is_none() {
        s_sort.p_order_by = None;
        if let Some(h) = sel.p_having.clone() {
            sqlite3_expr_if_false(p, &h, addr_end, SQLITE_JUMPIFNULL)?;
        }
        select_inner_loop(p, sel, -1, None, None, dest, addr_end, addr_end)?;
    }
    p.resolve_label(addr_end);
    Ok(())
}
