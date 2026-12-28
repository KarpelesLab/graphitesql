//! SELECT code generation (select.c): `sqlite3Select` for non-aggregate
//! queries — the inner loop and every result destination
//! (`selectInnerLoop`), ORDER BY through the sorter or a top-N ephemeral
//! index (`pushOntoSorter`, `generateSortTail`), LIMIT/OFFSET
//! (`computeLimitRegisters`), DISTINCT (`codeDistinct`), and compound
//! SELECTs (`multiSelect`, `multiSelectByMerge`) — plus the ORDER BY name
//! resolution of resolve.c that they depend on (`resolveOrderGroupBy`,
//! `resolveCompoundOrderBy`).

use super::Parse;
use super::expr::*;
use super::from;
use super::resolve::{NC_AllowAgg, NC_UEList, NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::{WHERE_WANT_DISTINCT, WhereInfo, sqlite3_where_begin, sqlite3_where_end};
use crate::vm::schema::{
    CollSeq, KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, KeyInfo, SQLITE_NULLEQ, sqlite3_log_est,
};
use crate::vm::vdbe::{BTREE_UNORDERED, OPFLAG_APPEND, OPFLAG_PERMUTE, OPFLAG_USESEEKRESULT, P4};
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

// Result destinations (`SRT_*`, sqliteInt.h). The values matter: the
// `IgnorableDistinct`/`IgnorableOrderby` tests compare them.
/// `SRT_Exists`: store 1 if the result is not empty.
pub const SRT_Exists: u8 = 1;
/// `SRT_Discard`: do not save the results anywhere.
pub const SRT_Discard: u8 = 2;
/// `SRT_DistFifo`: like `SRT_Fifo`, but unique results only.
pub const SRT_DistFifo: u8 = 3;
/// `SRT_DistQueue`: like `SRT_Queue`, but unique results only.
pub const SRT_DistQueue: u8 = 4;
/// `SRT_Queue`: store result in a queue.
pub const SRT_Queue: u8 = 5;
/// `SRT_Fifo`: store result as data with an automatic rowid.
pub const SRT_Fifo: u8 = 6;
/// `SRT_Output`: return rows to the caller.
pub const SRT_Output: u8 = 7;
/// `SRT_Mem`: store result in a memory cell.
pub const SRT_Mem: u8 = 8;
/// `SRT_Set`: store results as keys in an index.
pub const SRT_Set: u8 = 9;
/// `SRT_EphemTab`: create a transient table and store like `SRT_Table`.
pub const SRT_EphemTab: u8 = 10;
/// `SRT_Coroutine`: generate a single row of result per `OP_Yield`.
pub const SRT_Coroutine: u8 = 11;
/// `SRT_Table`: store result as data with an automatic rowid.
pub const SRT_Table: u8 = 12;
/// `SRT_Upfrom`: store result as data with rowid (UPDATE ... FROM).
pub const SRT_Upfrom: u8 = 13;

/// `WHERE_DISTINCT_NOOP`: DISTINCT keyword not used.
pub const WHERE_DISTINCT_NOOP: u8 = 0;
/// `WHERE_DISTINCT_UNIQUE`: no duplicates.
pub const WHERE_DISTINCT_UNIQUE: u8 = 1;
/// `WHERE_DISTINCT_ORDERED`: all duplicates are adjacent.
pub const WHERE_DISTINCT_ORDERED: u8 = 2;
/// `WHERE_DISTINCT_UNORDERED`: duplicates are scattered.
pub const WHERE_DISTINCT_UNORDERED: u8 = 3;

/// `SORTFLAG_UseSorter`: use the sorter (`OP_SorterOpen`), not an index.
const SORTFLAG_UseSorter: u8 = 0x01;

// Compound operators and `TK_LIMIT` (parse.h).
/// `TK_UNION`.
pub const TK_UNION: u8 = 135;
/// `TK_ALL` (`UNION ALL`).
pub const TK_ALL: u8 = 136;
/// `TK_EXCEPT`.
pub const TK_EXCEPT: u8 = 137;
/// `TK_INTERSECT`.
pub const TK_INTERSECT: u8 = 138;

/// `SF_Compound`: part of a compound query.
pub const SF_Compound: u32 = 0x0000100;
/// `SF_FixedLimit`: `nSelectRow` set by a constant LIMIT.
pub const SF_FixedLimit: u32 = 0x0004000;

/// `struct SelectDest`: how to dispose of the result of a SELECT.
#[derive(Debug, Clone, Default)]
pub struct SelectDest {
    /// `eDest` (`SRT_*`).
    pub e_dest: u8,
    /// `iSDParm`: a cursor, register or other parameter of the destination.
    pub i_sd_parm: i32,
    /// `iSDParm2`: a second parameter (`SRT_Set` Bloom filter, ...).
    pub i_sd_parm2: i32,
    /// `iSdst`: first register of the result.
    pub i_sdst: i32,
    /// `nSdst`: number of result registers.
    pub n_sdst: i32,
    /// `zAffSdst`: affinity string for `SRT_Set`.
    pub z_aff_sdst: Option<Vec<u8>>,
    /// `pOrderBy`: key columns for `SRT_Queue` and `SRT_DistQueue`.
    pub p_order_by: Option<ExprList>,
}

/// `sqlite3SelectDestInit`.
pub fn sqlite3_select_dest_init(e_dest: u8, i_parm: i32) -> SelectDest {
    SelectDest {
        e_dest,
        i_sd_parm: i_parm,
        ..SelectDest::default()
    }
}

/// `struct RowLoadInfo`: what `innerLoopLoadRow` needs to load a row.
#[derive(Debug, Clone, Copy)]
struct RowLoadInfo {
    /// `regResult`.
    reg_result: i32,
    /// `ecelFlags`.
    ecel_flags: u8,
}

/// `struct SortCtx`: information about the ORDER BY clause.
#[derive(Debug, Default)]
pub(super) struct SortCtx {
    /// `pOrderBy`: the ORDER BY (or GROUP BY) clause.
    pub(super) p_order_by: Option<ExprList>,
    /// `nOBSat`: number of ORDER BY terms satisfied by indices.
    n_ob_sat: i32,
    /// `iECursor`: cursor number for the sorter.
    i_e_cursor: i32,
    /// `regReturn`: register holding block-output return address.
    reg_return: i32,
    /// `labelBkOut`: start label for the block-output subroutine.
    label_bk_out: i32,
    /// `addrSortIndex`: address of the `OP_SorterOpen` or `OP_OpenEphemeral`.
    pub(super) addr_sort_index: i32,
    /// `labelDone`: jump here when done, ex: LIMIT reached.
    label_done: i32,
    /// `labelOBLopt`: jump here when the sorter is full.
    label_ob_lopt: i32,
    /// `sortFlags`: zero or more `SORTFLAG_*` bits.
    sort_flags: u8,
    /// `pDeferredRowLoad`: deferred row loading info, or `None`.
    p_deferred_row_load: Option<RowLoadInfo>,
    /// `addrPush`: first instruction that pushes data into the sorter.
    addr_push: i32,
    /// `addrPushEnd`: last instruction that pushes data into the sorter.
    addr_push_end: i32,
}

impl SortCtx {
    fn order_by(&self) -> &ExprList {
        self.p_order_by.as_ref().expect("sorter has an ORDER BY")
    }
}

/// `struct DistinctCtx`: information on how to process the DISTINCT keyword.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct DistinctCtx {
    /// `isTnct`: 0 (not DISTINCT), 1 (DISTINCT), 2 (DISTINCT and ORDER BY).
    pub(super) is_tnct: u8,
    /// `eTnctType`: one of the `WHERE_DISTINCT_*` operators.
    e_tnct_type: u8,
    /// `tabTnct`: ephemeral table used for DISTINCT processing.
    tab_tnct: i32,
    /// `addrTnct`: address of the `OP_OpenEphemeral` opcode for `tabTnct`.
    addr_tnct: i32,
}

// ---------------------------------------------------------------------
// Preparation: parse actions, `selectExpander`, name resolution.
// ---------------------------------------------------------------------

/// Reject the parts of a SELECT this port does not handle yet.
fn check_supported(_s: &ast::Select) -> Result<()> {
    // Table-valued functions are resolved by from_term (virtual-table area).
    Ok(())
}

/// The parse actions for one query core (`sqlite3SelectNew`): the result
/// list (with `*` kept as `TK_ASTERISK` until `selectExpander`), the FROM
/// clause (subqueries in it parsed into `Select` trees), and WHERE.
/// Expressions are built in source order so parameters and subquery
/// `selId`s number as in SQLite. The caller assigns `sel_id` (after the
/// ORDER BY / LIMIT of the last arm of a compound).
pub(crate) fn select_new(p: &mut Parse, s: &ast::Select, is_values: bool) -> Result<Select> {
    Ok(*select_new_boxed(p, s, is_values)?)
}

/// [`select_new`], on the heap: on the recursion path of nested subqueries
/// (through a result column), so the clauses are converted by helpers.
#[inline(never)]
pub(crate) fn select_new_boxed(
    p: &mut Parse,
    s: &ast::Select,
    is_values: bool,
) -> Result<Box<Select>> {
    check_supported(s)?;
    let mut sel = Box::new(Select {
        op: TK_SELECT,
        ..Select::default()
    });
    if s.distinct {
        sel.sel_flags |= SF_Distinct;
    }
    if is_values {
        sel.sel_flags |= SF_Values;
    }
    select_new_columns(p, s, is_values, &mut sel)?;
    select_new_clauses(p, s, &mut sel)?;
    Ok(sel)
}

/// The result list of [`select_new_boxed`].
#[inline(never)]
fn select_new_columns(
    p: &mut Parse,
    s: &ast::Select,
    is_values: bool,
    sel: &mut Select,
) -> Result<()> {
    let mut n_star = 0;
    for rc in &s.columns {
        match rc {
            ast::ResultColumn::Wildcard | ast::ResultColumn::TableWildcard(_) => {
                let mut e = Expr::leaf(TK_ASTERISK);
                if let ast::ResultColumn::TableWildcard(q) = rc {
                    e.u_token = Some(q.clone());
                }
                // The offset of the `*` (iErrOfst of selectExpander).
                e.w_i_ofst = match s.wildcard_spans.get(n_star).and_then(|sp| sp.0) {
                    Some((start, _)) => i32::try_from(start).unwrap_or(-1),
                    None => -1,
                };
                n_star += 1;
                sel.p_e_list.append(e);
            }
            ast::ResultColumn::Expr {
                expr,
                alias,
                source,
            } => {
                let e = expr_from_ast(expr, &mut p.vars)?;
                // A VALUES row has no column names (the parser of graphite
                // names them `columnN`, which SQLite derives later).
                let (z, kind) = match alias {
                    Some(_) if is_values => (None, ENAME_NAME),
                    Some(a) => (Some(a.clone()), ENAME_NAME),
                    None => (source.clone(), ENAME_SPAN),
                };
                sel.p_e_list.a.push(ExprListItem {
                    p_expr: e,
                    z_e_name: z,
                    e_e_name: kind,
                    ..ExprListItem::default()
                });
            }
        }
    }
    Ok(())
}

/// The FROM, WHERE, GROUP BY, HAVING and WINDOW clauses of
/// [`select_new_boxed`].
#[inline(never)]
fn select_new_clauses(p: &mut Parse, s: &ast::Select, sel: &mut Select) -> Result<()> {
    if let Some(f) = &s.from {
        // sqlite3SrcListAppendFromTerm: the FROM clause and its joins
        // (planner/joins area: from.rs). Cursors are assigned later, by
        // selectExpander (sqlite3SrcListAssignCursors).
        let n_tab = p.n_tab;
        sel.p_src = from::sqlite3_src_list_from_ast(p, f)?;
        p.n_tab = n_tab;
        from::sqlite3_from_on_clauses(p, f, &mut sel.p_src)?;
    }
    if let Some(w) = &s.where_clause {
        sel.p_where = Some(expr_from_ast(w, &mut p.vars)?);
    }
    // groupby_opt / having_opt (aggregates area).
    if !s.group_by.is_empty() {
        let mut gb = ExprList::default();
        for (i, e) in s.group_by.iter().enumerate() {
            let mut x = expr_from_ast(e, &mut p.vars)?;
            term_offset(&mut x, s.group_by_spans.get(i), &p.vars);
            gb.append(x);
        }
        sel.p_group_by = Some(gb);
    }
    if let Some(h) = &s.having {
        sel.p_having = Some(expr_from_ast(h, &mut p.vars)?);
    }
    // window_clause (window functions area).
    if !s.window_defs.is_empty() {
        sel.p_win_defn = super::window::window_defn_from_ast(&s.window_defs, &mut p.vars)?;
    }
    Ok(())
}

/// `selectExpander` for one query core: open the FROM clause (assigning
/// cursors, expanding subqueries, views and CTEs) and expand `*` /
/// `table.*`.
pub(crate) fn select_expander(p: &mut Parse, sel: &mut Select) -> Result<()> {
    match select_expander_soft(p, sel)? {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// [`select_expander`]; the error of a `*` / `t.*` with nothing to expand
/// (`sqlite3ErrorMsg` with the walk going on) is returned as `Ok(Some)`:
/// a later error of the walk replaces it. When an error is pending already
/// (`pParse->nErr`), the expansion stops (fails with it) once the FROM
/// terms are looked up.
fn select_expander_soft(p: &mut Parse, sel: &mut Select) -> Result<Option<Error>> {
    if sel.sel_flags & SF_Expanded != 0 {
        return Ok(None);
    }
    sel.sel_flags |= SF_Expanded;
    // Subqueries area: selId renumbering of view copies, the WITH stack,
    // sqlite3SrcListAssignCursors and the FROM-term lookups.
    super::subquery::select_expander_from(p, sel)?;
    // `if( pParse->nErr || sqlite3ProcessJoin(pParse, p) ) return WRC_Abort;`
    if let Some(e) = p.sq.expand_err.take() {
        return Err(e);
    }
    from::sqlite3_natural_using(p, &mut sel.p_src)?;
    from::sqlite3_process_join(p, sel)?;
    if !sel.p_e_list.a.iter().any(|it| it.p_expr.op == TK_ASTERISK) {
        super::subquery::select_set_complex_result(sel);
        return Ok(None);
    }
    let old = core::mem::take(&mut sel.p_e_list);
    // A `*` with nothing to expand is an error, but the loop goes on (the
    // other terms are kept): the caller may report a later error instead.
    let mut star_err = None;
    for item in old.a {
        if item.p_expr.op != TK_ASTERISK {
            sel.p_e_list.a.push(item);
            continue;
        }
        // sqlite3ExprSetErrorOffset(pRight, iErrOfst): an expanded column
        // reports its errors (ambiguity) at the `*`.
        let i_err_ofst = item.p_expr.w_i_ofst;
        let n_before = sel.p_e_list.a.len();
        let set_ofst = |l: &mut ExprList| {
            for it in &mut l.a[n_before..] {
                it.p_expr.w_i_ofst = i_err_ofst;
            }
        };
        let q = item.p_expr.u_token.as_deref();
        let r = from::select_expand_star(
            p,
            sel.sel_flags,
            &sel.p_src,
            q,
            i_err_ofst,
            &mut sel.p_e_list,
        );
        if let Err(e) = r {
            star_err = Some(no_such_table_is_final(e));
            continue;
        }
        set_ofst(&mut sel.p_e_list);
    }
    if let Some(e) = star_err {
        return Ok(Some(e));
    }
    super::subquery::select_set_complex_result(sel);
    Ok(None)
}

/// `selectExpander`'s `longNames`: an expanded `*` names its columns
/// `TABLE.COLUMN` (`PRAGMA full_column_names=ON`, `short_column_names=OFF`).
pub(super) fn long_names(p: &Parse) -> bool {
    p.trig.db_flags & (SQLITE_FullColNames | SQLITE_ShortColNames) == SQLITE_FullColNames
}

/// The "no such table: X" of a `X.*` whose qualifier names no FROM term:
/// the FROM clause is resolved already, so the error is the statement's
/// (reported with no position), not a gap of the VM's catalogue.
fn no_such_table_is_final(e: Error) -> Error {
    match e {
        Error::Error(m) if m.starts_with("no such table: ") => Error::ErrorAt(m, usize::MAX),
        e => e,
    }
}

/// Resolve the names of one query core (`resolveSelectStep`, the
/// per-term part): the result list, HAVING, WHERE, the ORDER BY of a
/// singleton SELECT (`order_by`) and GROUP BY, setting `SF_Aggregate`.
fn resolve_select_core(
    p: &mut Parse,
    sel: &mut Select,
    order_by: Option<&mut ExprList>,
) -> Result<()> {
    // `sNC.pWinSelect = p`: the windows of this query link to it.
    let ctx = super::window::WinSelectCtx {
        defn: sel.p_win_defn.clone(),
        ..Default::default()
    };
    let saved = p.agg.win_sel.replace(ctx);
    let r = resolve_select_core_body(p, sel, order_by);
    let ctx = core::mem::replace(&mut p.agg.win_sel, saved).expect("window context");
    sel.p_win = ctx.linked.iter().map(|(id, _)| *id).collect();
    if ctx.multi_part {
        sel.sel_flags |= SF_MultiPart;
    }
    r
}

/// The body of [`resolve_select_core`].
fn resolve_select_core_body(
    p: &mut Parse,
    sel: &mut Select,
    order_by: Option<&mut ExprList>,
) -> Result<()> {
    use super::resolve::{
        NC_AllowAgg, NC_AllowWin, NC_HasAgg, NC_MinMaxAgg, NC_OrderAgg, NC_UEList, NC_Where,
    };
    let mut order_by = order_by;
    // A converted compound (SF_Converted): its ORDER BY is resolved as part
    // of the compound sub-query, then moved back.
    let converted = sel.sel_flags & SF_Converted != 0
        && order_by.is_some()
        && sel.p_src.a.len() == 1
        && sel.p_src.a[0].p_select.is_some();
    if converted && let Some(ob) = order_by.as_deref_mut() {
        let sub = sel.p_src.a[0].p_select.as_deref_mut().expect("subquery");
        sub.p_order_by = Some(core::mem::take(ob));
    }
    // Recursively resolve names in all subqueries in the FROM clause.
    let r = super::subquery::resolve_from_subqueries(p, sel);
    if converted && let Some(ob) = order_by.as_deref_mut() {
        let sub = sel.p_src.a[0].p_select.as_deref_mut().expect("subquery");
        *ob = sub.p_order_by.take().unwrap_or_default();
        if r.is_ok() {
            sqlite3_converted_order_by_coll(p, sub, ob)?;
        }
    }
    r?;
    let mut src = core::mem::take(&mut sel.p_src);
    let saved_e_list = p.agg.p_e_list.take();
    // Virtual-table area: the table-valued-function arguments, resolved
    // after WHERE (taken out while the name context borrows the FROM list).
    let mut func_args: Vec<Option<ExprList>> =
        src.a.iter_mut().map(|it| it.func_args.take()).collect();
    let r = (|| -> Result<u32> {
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: NC_AllowAgg | NC_AllowWin,
        };
        for it in &mut sel.p_e_list.a {
            sqlite3_resolve_expr_names(p, &mut nc, &mut it.p_expr)?;
        }
        nc.nc_flags &= !NC_AllowWin;
        // No aggregate in the result set and no GROUP BY: no aggregates
        // anywhere else either.
        if sel.p_group_by.is_some() || nc.nc_flags & NC_HasAgg != 0 {
            sel.sel_flags |= SF_Aggregate | (nc.nc_flags & (NC_MinMaxAgg | NC_OrderAgg));
        } else {
            nc.nc_flags &= !NC_AllowAgg;
        }
        // The result set is visible to the other clauses by AS-name.
        p.agg.p_e_list = Some(sel.p_e_list.clone());
        nc.nc_flags |= NC_UEList;
        if let Some(h) = &mut sel.p_having {
            if sel.sel_flags & SF_Aggregate == 0 {
                let msg = String::from("HAVING clause on a non-aggregate query");
                p.error_msg(msg.clone());
                return Err(Error::Error(msg));
            }
            sqlite3_resolve_expr_names(p, &mut nc, h)?;
        }
        if let Some(w) = &mut sel.p_where {
            nc.nc_flags |= NC_Where;
            sqlite3_resolve_expr_names(p, &mut nc, w)?;
            nc.nc_flags &= !NC_Where;
        }
        // Resolve names in table-valued-function arguments.
        for l in func_args.iter_mut().flatten() {
            for it in &mut l.a {
                sqlite3_resolve_expr_names(p, &mut nc, &mut it.p_expr)?;
            }
        }
        Ok(nc.nc_flags | NC_AllowAgg | NC_AllowWin)
    })();
    for (it, l) in src.a.iter_mut().zip(func_args) {
        it.func_args = l;
    }
    sel.p_src = src;
    let nc_flags = match r {
        Ok(f) => f,
        Err(e) => {
            p.agg.p_e_list = saved_e_list;
            return Err(e);
        }
    };
    let r = (|| -> Result<()> {
        if let Some(ob) = order_by {
            resolve_order_group_by(p, sel, ob, "ORDER", nc_flags)?;
        }
        if let Some(mut gb) = sel.p_group_by.take() {
            let r = resolve_order_group_by(
                p,
                sel,
                &mut gb,
                "GROUP",
                nc_flags & !super::resolve::NC_AllowWin,
            );
            sel.p_group_by = Some(gb);
            r?;
            if sel
                .p_group_by
                .as_ref()
                .is_some_and(|gb| gb.a.iter().any(|it| it.p_expr.has(EP_Agg)))
            {
                let msg =
                    String::from("aggregate functions are not allowed in the GROUP BY clause");
                p.error_msg(msg.clone());
                return Err(Error::Error(msg));
            }
        }
        Ok(())
    })();
    p.agg.p_e_list = saved_e_list;
    r?;
    from::sqlite3_select_check_on_clauses(p, sel)?;
    // OUTER JOIN strength reduction and constant propagation run in
    // sqlite3_select, after query flattening (subqueries area).
    Ok(())
}

/// `sqlite3ConvertedOrderByColl`: give every ORDER BY term of a converted
/// compound (resolved against the compound `sub`) the collation of its
/// column, unless it has an explicit COLLATE.
fn sqlite3_converted_order_by_coll(p: &Parse, sub: &Select, ob: &mut ExprList) -> Result<()> {
    for it in &mut ob.a {
        if it.p_expr.has(EP_Collate) || it.i_order_by_col == 0 {
            continue;
        }
        let i_col = it.i_order_by_col as usize - 1;
        if let Some(c) = multi_select_coll_seq(p, sub, i_col)? {
            let t = core::mem::take(&mut it.p_expr);
            it.p_expr = expr_add_collate_string(t, &c.name);
        }
    }
    Ok(())
}

/// `sqlite3ExprIsInteger(p, &v, 0, bRSI)`. graphite's parser folds a
/// negative integer literal into one `TK_INTEGER`; it is the
/// `TK_UMINUS`-over-`EP_IntValue` form of SQLite when it fits in an `int`.
pub(super) fn expr_is_integer(mut e: &Expr, b_rsi: bool) -> Option<i32> {
    let mut sign = 1i64;
    loop {
        if e.op == TK_INTEGER && e.has(EP_IntValue) {
            if b_rsi && e.op2 != 0 {
                return None;
            }
            return Some((e.i_value * sign) as i32);
        }
        if e.op == TK_INTEGER && e.i_value < 0 && e.i_value >= -(i32::MAX as i64) {
            return Some((e.i_value * sign) as i32);
        }
        match e.op {
            TK_UPLUS => e = e.left(),
            TK_UMINUS => {
                sign = -sign;
                e = e.left();
            }
            _ => return None,
        }
    }
}

/// `%r`: an ordinal number (1st, 2nd, 3rd, 4th, ..., 11th, 12th, 13th).
fn ordinal(n: i32) -> String {
    let suffix = match (n % 100, n % 10) {
        (11..=13, _) => "th",
        (_, 1) => "st",
        (_, 2) => "nd",
        (_, 3) => "rd",
        _ => "th",
    };
    format!("{n}{suffix}")
}

/// Record and return a name-resolution error.
///
/// `sqlite3ErrorMsg` with no `%T` argument: the error has no source
/// position (`errByteOffset` -1).
fn resolve_error(p: &mut Parse, msg: String) -> Error {
    p.error_msg(msg.clone());
    p.err_offset = super::resolve::ErrOffset::None;
    Error::Error(msg)
}

/// The offset of an ORDER BY / GROUP BY term that is an integer (`5`,
/// `-1`, under COLLATE): where an out-of-range error on it is reported.
/// (The AST keeps no span for a literal.)
fn term_offset(e: &mut Expr, span: Option<&ast::Span>, vars: &VarList) {
    let Some((start, _)) = span.and_then(|s| s.0) else {
        return;
    };
    if vars.from_ddl {
        return;
    }
    let mut x = e;
    // The parser recorded the literal's own offset, past any sign (a
    // sign has no offset: the literal after it does).
    let ofst = start;
    while matches!(x.op, TK_COLLATE | TK_UMINUS | TK_UPLUS) && x.p_left.is_some() {
        x = x.p_left.as_deref_mut().expect("operand");
    }
    if x.op == TK_INTEGER && x.w_i_ofst <= 0 {
        x.w_i_ofst = i32::try_from(ofst).unwrap_or(-1);
        // A token with its offset (sqlite3ExprAlloc: EP_Leaf).
        x.flags = (x.flags & !EP_TokenOnly) | EP_Leaf;
    }
}

/// `resolveOutOfRangeError`: located at the term `at`
/// (`sqlite3RecordErrorOffsetOfExpr`), if one is given.
fn resolve_out_of_range_error(
    p: &mut Parse,
    z_type: &str,
    i: i32,
    mx: i32,
    at: Option<&Expr>,
) -> Error {
    let e = resolve_error(
        p,
        format!(
            "{} {z_type} BY term out of range - should be between 1 and {mx}",
            ordinal(i)
        ),
    );
    if let Some(at) = at {
        // sqlite3RecordErrorOffsetOfExpr(pError): the term (see term_offset).
        p.err_offset = super::resolve::error_offset_of_expr(at);
    }
    e
}

/// `resolveAsName`: the 1-based result column whose AS-name is the
/// identifier `e`, or 0.
fn resolve_as_name(e_list: &ExprList, e: &Expr) -> u16 {
    if e.op == TK_ID && e.p_left.is_none() {
        let z_col = e.u_token.as_deref().unwrap_or("");
        for (i, it) in e_list.a.iter().enumerate() {
            if it.e_e_name == ENAME_NAME
                && it
                    .z_e_name
                    .as_deref()
                    .is_some_and(|z| z.eq_ignore_ascii_case(z_col))
            {
                return i as u16 + 1;
            }
        }
    }
    0
}

/// `sqlite3ExprAddCollateString`.
fn expr_add_collate_string(e: Expr, z: &str) -> Expr {
    Expr::add_collate(e, z)
}

/// `resolveAlias`: turn `e` into a copy of result column `i_col`, keeping a
/// COLLATE on `e`.
fn resolve_alias(e_list: &ExprList, i_col: usize, e: &mut Expr) {
    let mut dup = e_list.a[i_col].p_expr.clone();
    // sqlite3ExprDup: the windows of the copy are new, unlinked objects.
    super::window::window_clear_ids(&mut dup);
    let b_subt_arg = e.has(super::resolve::EP_SubtArg);
    *e = if e.op == TK_COLLATE {
        let z = e.u_token.clone().unwrap_or_default();
        expr_add_collate_string(dup, &z)
    } else {
        dup
    };
    if b_subt_arg {
        super::resolve::resolve_set_one_expr_subtype_arg(e, true);
    }
}

/// `sqlite3ResolveOrderGroupBy`: convert every term that refers to a result
/// column into a copy of that column.
fn sqlite3_resolve_order_group_by(
    p: &mut Parse,
    e_list: &ExprList,
    order_by: &mut ExprList,
    z_type: &str,
) -> Result<()> {
    if order_by.a.len() > 2000 {
        return Err(resolve_error(
            p,
            format!("too many terms in {z_type} BY clause"),
        ));
    }
    let n = e_list.n_expr();
    for i in 0..order_by.a.len() {
        let c = order_by.a[i].i_order_by_col as i32;
        if c != 0 {
            if c > n {
                return Err(resolve_out_of_range_error(p, z_type, i as i32 + 1, n, None));
            }
            resolve_alias(e_list, c as usize - 1, &mut order_by.a[i].p_expr);
        }
    }
    Ok(())
}

/// `resolveOrderGroupBy`: resolve the ORDER BY (or GROUP BY) terms of a
/// singleton SELECT. Names that this port's resolver cannot bind (result
/// aliases used inside an expression) make the statement `Unsupported`.
fn resolve_order_group_by(
    p: &mut Parse,
    sel: &mut Select,
    order_by: &mut ExprList,
    z_type: &str,
    nc_flags: u32,
) -> Result<()> {
    let n_result = sel.p_e_list.n_expr();
    for i in 0..order_by.a.len() {
        let e2 = sqlite3_expr_skip_collate_and_likely(&order_by.a[i].p_expr);
        if !z_type.starts_with('G') {
            let i_col = resolve_as_name(&sel.p_e_list, e2);
            if i_col > 0 {
                order_by.a[i].i_order_by_col = i_col;
                continue;
            }
        }
        // An integer beyond 32 bits is not a column number
        // (sqlite3ExprIsInteger fails): an ordinary constant expression.
        if let Some(i_col) = expr_is_integer(e2, true) {
            if !(1..=0xffff).contains(&i_col) {
                return Err(resolve_out_of_range_error(
                    p,
                    z_type,
                    i as i32 + 1,
                    n_result,
                    Some(e2),
                ));
            }
            order_by.a[i].i_order_by_col = i_col as u16;
            continue;
        }
        order_by.a[i].i_order_by_col = 0;
        let mut src = core::mem::take(&mut sel.p_src);
        let rc = {
            let mut nc = NameContext {
                p_src_list: Some(&mut src),
                nc_flags,
            };
            sqlite3_resolve_expr_names(p, &mut nc, &mut order_by.a[i].p_expr)
        };
        sel.p_src = src;
        rc?;
        for (j, it) in sel.p_e_list.a.iter().enumerate() {
            if sqlite3_expr_compare(Some(&order_by.a[i].p_expr), Some(&it.p_expr), -1) == 0 {
                order_by.a[i].i_order_by_col = j as u16 + 1;
            }
        }
    }
    sqlite3_resolve_order_group_by(p, &sel.p_e_list, order_by, z_type)
}

/// `resolveOrderByTermToExprList`: match the (unresolved) ORDER BY term `e`
/// of a compound against the result set of `sel`; 1-based column or 0.
fn resolve_order_by_term_to_expr_list(p: &mut Parse, sel: &mut Select, e: &Expr) -> u16 {
    let mut dup = e.clone();
    let mut src = core::mem::take(&mut sel.p_src);
    // NC_AllowAgg|NC_UEList: an aggregate term may match an aggregate
    // result column, and the result set's AS-names are visible.
    let saved_e_list = p.agg.p_e_list.replace(sel.p_e_list.clone());
    let rc = {
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: NC_AllowAgg | NC_UEList,
        };
        sqlite3_resolve_expr_names(p, &mut nc, &mut dup)
    };
    p.agg.p_e_list = saved_e_list;
    sel.p_src = src;
    // db->suppressErr: a failed resolution is just "no match".
    p.z_err_msg = None;
    if rc.is_err() {
        return 0;
    }
    for (i, it) in sel.p_e_list.a.iter().enumerate() {
        if sqlite3_expr_compare(Some(&it.p_expr), Some(&dup), -1) < 2 {
            return i as u16 + 1;
        }
    }
    0
}

/// `resolveCompoundOrderBy`: turn every ORDER BY term of a compound into the
/// integer number of a result column, matching the arms left to right.
/// `arms` is leftmost first.
fn resolve_compound_order_by(
    p: &mut Parse,
    arms: &mut [Select],
    order_by: &mut ExprList,
) -> Result<()> {
    if order_by.a.len() > 2000 {
        return Err(resolve_error(
            p,
            "too many terms in ORDER BY clause".to_string(),
        ));
    }
    for it in &mut order_by.a {
        it.done = false;
    }
    let mut more_to_do = true;
    let mut k = 0;
    while k < arms.len() && more_to_do {
        more_to_do = false;
        let n_expr = arms[k].p_e_list.n_expr();
        for i in 0..order_by.a.len() {
            if order_by.a[i].done {
                continue;
            }
            let e = sqlite3_expr_skip_collate_and_likely(&order_by.a[i].p_expr).clone();
            let i_col = if let Some(c) = expr_is_integer(&e, true) {
                if c <= 0 || c > n_expr {
                    return Err(resolve_out_of_range_error(
                        p,
                        "ORDER",
                        i as i32 + 1,
                        n_expr,
                        Some(&e),
                    ));
                }
                c as u16
            } else {
                let c = resolve_as_name(&arms[k].p_e_list, &e);
                if c > 0 {
                    c
                } else {
                    resolve_order_by_term_to_expr_list(p, &mut arms[k], &e)
                }
            };
            if i_col > 0 {
                // Convert the term into the integer iCol, keeping COLLATE.
                let new = Expr::int(i_col as i32);
                let item = &mut order_by.a[i];
                if item.p_expr.op == TK_COLLATE && item.p_expr.has(EP_Skip) {
                    let mut parent = &mut item.p_expr;
                    while parent.left().op == TK_COLLATE && parent.left().has(EP_Skip) {
                        parent = parent.p_left.as_deref_mut().expect("collate operand");
                    }
                    parent.p_left = Some(Box::new(new));
                } else {
                    item.p_expr = new;
                }
                item.i_order_by_col = i_col;
                item.done = true;
            } else {
                more_to_do = true;
            }
        }
        k += 1;
    }
    for (i, it) in order_by.a.iter().enumerate() {
        if !it.done {
            return Err(resolve_error(
                p,
                format!(
                    "{} ORDER BY term does not match any column in the result set",
                    ordinal(i as i32 + 1)
                ),
            ));
        }
    }
    Ok(())
}

/// `sqlite3SelectOpName`.
pub fn sqlite3_select_op_name(id: u8) -> &'static str {
    match id {
        TK_ALL => "UNION ALL",
        TK_INTERSECT => "INTERSECT",
        TK_EXCEPT => "EXCEPT",
        _ => "UNION",
    }
}

/// `sqlite3SelectWrongNumTermsError`.
fn select_wrong_num_terms_error(p: &mut Parse, sel_flags: u32, op: u8) -> Error {
    let msg = if sel_flags & SF_Values != 0 {
        "all VALUES must have the same number of terms".to_string()
    } else {
        format!(
            "SELECTs to the left and right of {} do not have the same number of result columns",
            sqlite3_select_op_name(op)
        )
    };
    resolve_error(p, msg)
}

/// Build an `ExprList` ORDER BY item (`sqlite3ExprListSetSortOrder`).
fn order_term_from_ast(p: &mut Parse, t: &ast::OrderTerm) -> Result<ExprListItem> {
    let e = expr_from_ast(&t.expr, &mut p.vars)?;
    let i_sort_order: u8 = u8::from(t.descending);
    let mut sort_flags = i_sort_order;
    let mut b_nulls = false;
    if let Some(first) = t.nulls_first {
        b_nulls = true;
        let e_nulls: u8 = if first { 0 } else { 1 };
        if i_sort_order != e_nulls {
            sort_flags |= KEYINFO_ORDER_BIGNULL;
        }
    }
    Ok(ExprListItem {
        p_expr: e,
        sort_flags,
        b_nulls,
        ..ExprListItem::default()
    })
}

/// Split a compound chain into its arms, leftmost first (the `pPrior`
/// links are cleared).
pub(crate) fn select_unlink(sel: Select) -> Vec<Select> {
    let mut arms = Vec::new();
    let mut cur = Some(Box::new(sel));
    while let Some(mut s) = cur {
        cur = s.p_prior.take();
        arms.push(*s);
    }
    arms.reverse();
    arms
}

/// Re-link arms (leftmost first) into a compound chain; returns the
/// rightmost `Select`.
pub(crate) fn select_relink(arms: Vec<Select>) -> Select {
    let mut it = arms.into_iter();
    let mut cur = it.next().expect("at least one arm");
    for mut next in it {
        next.p_prior = Some(Box::new(cur));
        cur = next;
    }
    cur
}

/// `VarList::mv_mode`: `sqlite3MultiValues` may not code a co-routine here
/// (an expression subquery, parsed apart from the statement's program, or
/// a statement whose parse-time code would land elsewhere than in SQLite):
/// a VALUES clause that SQLite codes as one takes the UNION ALL form.
pub const MV_NO_COROUTINE: u8 = 0;
/// `VarList::mv_mode`: the co-routine method is available (the program is
/// being parsed, as in `sqlite3RunParser`).
pub const MV_COROUTINE: u8 = 1;
/// `VarList::mv_mode`: always the `UNION ALL` method (`db->init.busy`: the
/// schema's views and triggers).
pub const MV_UNION_ALL: u8 = 2;

/// The program-building state of a [`Parse`]: what the parse-time code of
/// VALUES co-routines (`sqlite3MultiValues`) writes to.
#[derive(Debug, Clone, Default)]
pub struct ParseCode {
    v: crate::vm::vdbe::Vdbe,
    labels: crate::vm::vdbe::vdbeaux::Labels,
    n_mem: i32,
    a_temp_reg: Vec<i32>,
    n_range_reg: i32,
    i_range_reg: i32,
    ok_const_factor: bool,
    p_const_expr: Option<ExprList>,
}

/// Exchange the program-building state of `p` with `c`.
fn parse_code_swap(p: &mut Parse, c: &mut ParseCode) {
    core::mem::swap(&mut p.v, &mut c.v);
    core::mem::swap(&mut p.labels, &mut c.labels);
    core::mem::swap(&mut p.n_mem, &mut c.n_mem);
    core::mem::swap(&mut p.a_temp_reg, &mut c.a_temp_reg);
    core::mem::swap(&mut p.n_range_reg, &mut c.n_range_reg);
    core::mem::swap(&mut p.i_range_reg, &mut c.i_range_reg);
    core::mem::swap(&mut p.ok_const_factor, &mut c.ok_const_factor);
    core::mem::swap(&mut p.p_const_expr, &mut c.p_const_expr);
}

/// Run the parse actions `f` of a statement: VALUES co-routines are coded
/// into the statement's program as the parser meets them (also from the
/// scratch parses of expression subqueries).
pub(crate) fn sqlite3_run_parser<T>(
    p: &mut Parse,
    f: impl FnOnce(&mut Parse) -> Result<T>,
) -> Result<T> {
    let mut c = ParseCode::default();
    parse_code_swap(p, &mut c);
    p.vars.main_code = Some(Box::new(c));
    let mode = core::mem::replace(&mut p.vars.mv_mode, MV_COROUTINE);
    let r = f(p);
    p.vars.mv_mode = mode;
    let mut c = p.vars.main_code.take().expect("statement program");
    parse_code_swap(p, &mut c);
    r
}

/// Run `f` on the statement's program (see [`sqlite3_run_parser`]).
fn with_main_code<T>(p: &mut Parse, f: impl FnOnce(&mut Parse) -> Result<T>) -> Result<T> {
    // MV_COROUTINE is only set by sqlite3_run_parser, with the program.
    let Some(mut c) = p.vars.main_code.take() else {
        return Err(super::internal_error(
            "VALUES co-routine outside the statement's parse",
        ));
    };
    parse_code_swap(p, &mut c);
    let r = f(p);
    parse_code_swap(p, &mut c);
    p.vars.main_code = Some(c);
    r
}

/// `exprNodeIsConstant` with `eCode == 6` (`sqlite3ExprListIsConstant`)
/// on a not-yet-resolved expression; `TK_ID` `true` / `false` become
/// `TK_TRUEFALSE` (`sqlite3ExprIdToTrueFalse`).
fn expr_is_const6(e: &mut Expr, like: Option<bool>) -> bool {
    match e.op {
        TK_FUNCTION => {
            if e.has(EP_WinFunc) {
                return false;
            }
            if e.has(EP_ConstFunc) {
                return expr_children_const6(e, like);
            }
            // exprNodeIsConstantFunction
            let n = e.x_list.as_ref().map_or(0, |l| l.n_expr());
            if let Some(l) = e.x_list.as_mut()
                && !l
                    .a
                    .iter_mut()
                    .all(|it| expr_is_const6(&mut it.p_expr, like))
            {
                return false;
            }
            let name = e.u_token.clone().unwrap_or_default();
            // sqlite3FindFunction(db, …): the connection's `like` first.
            let def = like
                .and_then(|cs| super::func::like_conn_def(cs, &name, n))
                .or_else(|| super::func::sqlite3_find_function(&name, n));
            return def.is_some_and(|d| {
                !d.x_finalize
                    && d.func_flags
                        & (super::func::SQLITE_FUNC_CONSTANT | super::func::SQLITE_FUNC_SLOCHNG)
                        != 0
            });
        }
        TK_ID => {
            let z = e.u_token.clone().unwrap_or_default();
            if e.p_left.is_none()
                && !e.has(EP_DblQuoted)
                && (z.eq_ignore_ascii_case("true") || z.eq_ignore_ascii_case("false"))
            {
                e.op = TK_TRUEFALSE;
                e.flags |= if z.eq_ignore_ascii_case("true") {
                    EP_IsTrue
                } else {
                    EP_IsFalse
                };
                return true;
            }
            return false;
        }
        TK_COLUMN | TK_AGG_FUNCTION | TK_AGG_COLUMN | TK_IF_NULL_ROW | TK_REGISTER | TK_RAISE
        | TK_IS | TK_ISNOT => return false,
        _ => {}
    }
    // sqlite3SelectWalkFail: a subquery is never constant.
    if e.x_select.is_some() {
        return false;
    }
    expr_children_const6(e, like)
}

/// The children of [`expr_is_const6`].
fn expr_children_const6(e: &mut Expr, like: Option<bool>) -> bool {
    if e.has(EP_TokenOnly | EP_Leaf) {
        return true;
    }
    if let Some(l) = e.p_left.as_deref_mut()
        && !expr_is_const6(l, like)
    {
        return false;
    }
    if let Some(r) = e.p_right.as_deref_mut()
        && !expr_is_const6(r, like)
    {
        return false;
    }
    if let Some(l) = e.x_list.as_mut() {
        return l
            .a
            .iter_mut()
            .all(|it| expr_is_const6(&mut it.p_expr, like));
    }
    true
}

/// `sqlite3ExprListIsConstant`.
fn expr_list_is_constant_unresolved(list: &mut ExprList, like: Option<bool>) -> bool {
    list.a
        .iter_mut()
        .all(|it| expr_is_const6(&mut it.p_expr, like))
}

/// `exprListIsNoAffinity`.
fn expr_list_is_no_affinity(list: &mut ExprList, like: Option<bool>) -> bool {
    expr_list_is_constant_unresolved(list, like)
        && list
            .a
            .iter()
            .all(|it| sqlite3_expr_affinity(&it.p_expr) == 0)
}

/// `exprListHasCollate`.
fn expr_list_has_collate(list: &ExprList) -> bool {
    list.a.iter().any(|it| it.p_expr.has(EP_Collate))
}

/// `sqlite3MultiValuesEnd`: finish the co-routine of a VALUES clause coded
/// by [`sqlite3_multi_values`], if any.
fn sqlite3_multi_values_end(p: &mut Parse, val: &Select) -> Result<()> {
    if let Some(item) = val.p_src.a.first()
        && item.p_select.is_some()
    {
        let (reg, addr) = (item.subq_reg_return, item.subq_addr_fill_sub);
        with_main_code(p, |p| {
            p.end_coroutine(reg);
            p.v.jump_here(addr - 1);
            Ok(())
        })?;
    }
    Ok(())
}

/// `sqlite3Select(pParse, pLeft, &dest)` of `sqlite3MultiValues` for the
/// first row of a VALUES co-routine (`SRT_Coroutine`, `iSdst` preset). The
/// row is constant (condition (d)), so the select has no FROM clause and
/// codes to its result expressions and an `OP_Yield`.
fn code_values_first_row(
    p: &mut Parse,
    left: &mut Select,
    i_sdst: i32,
    reg_return: i32,
) -> Result<()> {
    // (sqlite3Select of the first row.)
    if !super::auth::auth_select(p)? {
        return Ok(());
    }
    // sqlite3SelectPrep: no FROM clause, no outer name context.
    left.sel_flags |= SF_Expanded | SF_Resolved;
    for it in &mut left.p_e_list.a {
        let mut nc = NameContext {
            p_src_list: None,
            nc_flags: 0,
        };
        let ncs = core::mem::take(&mut p.sq.nc_stack);
        let r = sqlite3_resolve_expr_names(p, &mut nc, &mut it.p_expr);
        p.sq.nc_stack = ncs;
        r?;
    }
    // selectInnerLoop, SRT_Coroutine.
    let n_result_col = left.p_e_list.n_expr();
    if i_sdst + n_result_col > p.n_mem {
        p.n_mem += n_result_col;
    }
    sqlite3_expr_code_expr_list(p, &left.p_e_list, i_sdst, 0, SQLITE_ECEL_DUP)?;
    p.v.add_op1(OP_Yield, reg_return);
    Ok(())
}

/// `sqlite3MultiValues`: add the row `row` to the VALUES clause `left`
/// (its rows so far), either as one more `UNION ALL` arm or by coding it
/// into the clause's co-routine (started here at the second row).
fn sqlite3_multi_values(p: &mut Parse, mut left: Select, mut row: ExprList) -> Result<Select> {
    // Outside a parse action of the statement (MV_NO_COROUTINE: every
    // statement compiler runs its parse actions through
    // `sqlite3_run_parser`, so none is known to reach here) the UNION ALL
    // form is used: the same rows, only the program differs.
    let union_all = p.vars.b_has_with
        || p.vars.mv_mode != MV_COROUTINE
        || !expr_list_is_constant_unresolved(&mut row, p.vars.like_case)
        || (left.p_src.a.is_empty()
            && !expr_list_is_no_affinity(&mut left.p_e_list, p.vars.like_case))
        || expr_list_has_collate(&row)
        || (left.p_src.a.is_empty() && expr_list_has_collate(&left.p_e_list));
    if union_all {
        // The co-routine method cannot be used: UNION ALL.
        let mut f = SF_Values | SF_MultiValue;
        if !left.p_src.a.is_empty() {
            sqlite3_multi_values_end(p, &left)?;
            f = SF_Values;
        } else if left.p_prior.is_some() {
            f &= left.sel_flags;
        }
        let mut sel = Select {
            op: TK_ALL,
            sel_flags: f,
            p_e_list: row,
            ..Select::default()
        };
        sel.sel_id = super::subquery::next_sel_id(p);
        left.sel_flags &= !SF_MultiValue;
        sel.p_prior = Some(Box::new(left));
        return Ok(sel);
    }
    with_main_code(p, |p| multi_values_coroutine(p, left, row))
}

/// The co-routine method of [`sqlite3_multi_values`].
fn multi_values_coroutine(p: &mut Parse, mut left: Select, row: ExprList) -> Result<Select> {
    if left.p_src.a.is_empty() {
        // Start the co-routine and create the Select that reads it.
        let mut ret = Select {
            op: left.op,
            sel_flags: SF_Values,
            ..Select::default()
        };
        ret.sel_id = super::subquery::next_sel_id(p);
        ret.p_e_list.append(Expr::leaf(TK_ASTERISK));
        ret.p_prior = left.p_prior.take();
        left.op = TK_SELECT;
        let addr_fill_sub = p.v.current_addr() + 1;
        let reg_return = p.alloc_mem();
        p.v.add_op3(OP_InitCoroutine, reg_return, 0, addr_fill_sub);
        // Two unused registers before the co-routine's output (for
        // sqlite3Insert).
        let i_sdst = p.n_mem + 3;
        p.n_mem += 2 + left.p_e_list.n_expr();
        left.sel_flags |= SF_MultiValue;
        code_values_first_row(p, &mut left, i_sdst, reg_return)?;
        ret.p_src.a.push(SrcItem {
            via_coroutine: true,
            i_cursor: -1,
            values_n_row: 2,
            p_select: Some(Box::new(left)),
            subq_addr_fill_sub: addr_fill_sub,
            subq_reg_return: reg_return,
            subq_reg_result: i_sdst,
            ..SrcItem::default()
        });
        left = ret;
    } else {
        left.p_src.a[0].values_n_row += 1;
    }
    let item = &left.p_src.a[0];
    let sub = item.p_select.as_deref().expect("co-routine select");
    if sub.p_e_list.n_expr() != row.n_expr() {
        return Err(select_wrong_num_terms_error(p, sub.sel_flags, sub.op));
    }
    let (reg_result, reg_return) = (item.subq_reg_result, item.subq_reg_return);
    sqlite3_expr_code_expr_list(p, &row, reg_result, 0, 0)?;
    p.v.add_op1(OP_Yield, reg_return);
    Ok(left)
}

/// The rows of the VALUES clause `s` (`values_rows > 1`): `s` itself and
/// its first `values_rows - 1` compound arms.
fn values_rows_of(s: &ast::Select) -> Vec<&ast::Select> {
    let mut rows = Vec::with_capacity(s.values_rows);
    rows.push(s);
    rows.extend(s.compound.iter().take(s.values_rows - 1).map(|(_, r)| r));
    rows
}

/// The parse actions of a multi-row VALUES clause: `values ::= VALUES LP
/// nexprlist RP`, `mvalues ::= values COMMA LP nexprlist RP` (and
/// `mvalues COMMA …`), `oneselect ::= mvalues`.
fn values_parse(p: &mut Parse, rows: &[&ast::Select]) -> Result<Select> {
    values_parse_with(p, rows.len(), |p, i| {
        Ok(select_new(p, rows[i], true)?.p_e_list)
    })
}

/// [`values_parse`] over `n` rows, `row(p, i)` running the parse actions
/// of row `i` (`nexprlist`).
fn values_parse_with(
    p: &mut Parse,
    n: usize,
    mut row: impl FnMut(&mut Parse, usize) -> Result<ExprList>,
) -> Result<Select> {
    let mut left = Select {
        op: TK_SELECT,
        sel_flags: SF_Values,
        p_e_list: row(p, 0)?,
        ..Select::default()
    };
    left.sel_id = super::subquery::next_sel_id(p);
    for i in 1..n {
        let r = row(p, i)?;
        left = sqlite3_multi_values(p, left, r)?;
    }
    sqlite3_multi_values_end(p, &left)?;
    Ok(left)
}

/// The `select` of `INSERT … VALUES (…), (…), …` (`rows.len() > 1`): the
/// VALUES co-routine (a `SELECT * FROM` it, see `sqlite3MultiValues`) or a
/// `UNION ALL` compound. A trigger's steps were parsed with the schema
/// (`db->init.busy`): always `UNION ALL` there.
pub(crate) fn sqlite3_insert_values_parse(
    p: &mut Parse,
    rows: &[Vec<ast::Expr>],
) -> Result<Select> {
    let row = |p: &mut Parse, i: usize| -> Result<ExprList> {
        let mut list = ExprList::default();
        for e in &rows[i] {
            let x = expr_from_ast(e, &mut p.vars)?;
            list.a.push(ExprListItem {
                p_expr: x,
                e_e_name: ENAME_NAME,
                ..ExprListItem::default()
            });
        }
        Ok(list)
    };
    if p.trig.p_trigger_tab.is_some() {
        let mode = core::mem::replace(&mut p.vars.mv_mode, MV_UNION_ALL);
        let r = values_parse_with(p, rows.len(), row);
        p.vars.mv_mode = mode;
        r
    } else {
        sqlite3_run_parser(p, |p| values_parse_with(p, rows.len(), row))
    }
}

/// The parse action of the `select` of `INSERT … SELECT` (see
/// [`sqlite3_insert_values_parse`] for the VALUES co-routines in it).
pub(crate) fn sqlite3_insert_select_parse(p: &mut Parse, s: &ast::Select) -> Result<Select> {
    if p.trig.p_trigger_tab.is_some() {
        let mode = core::mem::replace(&mut p.vars.mv_mode, MV_UNION_ALL);
        let r = sqlite3_select_parse(p, s);
        p.vars.mv_mode = mode;
        r
    } else {
        sqlite3_run_parser(p, |p| sqlite3_select_parse(p, s))
    }
}

/// `parserDoubleLinkSelect`: flag every arm of a compound `SF_Compound`.
fn parser_double_link_select(sel: &mut Select) {
    if sel.p_prior.is_some() {
        let mut cur = Some(sel);
        while let Some(s) = cur {
            s.sel_flags |= SF_Compound;
            cur = s.p_prior.as_deref_mut();
        }
    }
}

/// The parse actions of a (possibly compound) SELECT (`select ::= WITH
/// wqlist selectnowith`, `oneselect`, `multiselect_op`): the `Select` tree,
/// rightmost arm on top holding ORDER BY, LIMIT and the WITH clause.
/// `selId`s are assigned in the order the grammar reduces each select.
pub fn sqlite3_select_parse(p: &mut Parse, s: &ast::Select) -> Result<Select> {
    Ok(*sqlite3_select_parse_boxed(p, s)?)
}

/// [`sqlite3_select_parse`], on the heap: it sits on the recursion path of
/// nested subqueries, so its frame (and those of the parse actions it
/// runs) is kept small.
#[inline(never)]
pub fn sqlite3_select_parse_boxed(p: &mut Parse, s: &ast::Select) -> Result<Box<Select>> {
    // WITH: the CTE bodies are parsed first (subqueries area).
    let with = super::cte::with_from_ast(p, &s.ctes)?;
    let r = select_parse_body(p, s);
    super::cte::with_parse_end(p, with.as_ref());
    let mut sel = r?;
    sel.p_with = with;
    Ok(sel)
}

/// One `oneselect` of a compound, as the parser met it.
enum OneSelect<'a> {
    /// `SELECT …` or a single-row `VALUES`.
    Core(&'a ast::Select),
    /// A multi-row `VALUES` clause (its rows).
    Values(Vec<&'a ast::Select>),
}

/// `selectnowith` + ORDER BY / LIMIT of [`sqlite3_select_parse`].
#[inline(never)]
fn select_parse_body(p: &mut Parse, s: &ast::Select) -> Result<Box<Select>> {
    // The arms, leftmost first, with their operators.
    let arms_ast = select_arms_of(s)?;
    let n = arms_ast.len();
    // Parse actions, left to right. `cur` is the compound so far.
    let mut cur: Option<Box<Select>> = None;
    for (i, (a, op)) in arms_ast.iter().enumerate() {
        let mut rhs = select_parse_arm(p, a, i, n)?;
        cur = Some(match cur.take() {
            None => rhs,
            Some(mut lhs) => {
                rhs.op = *op;
                lhs.sel_flags &= !SF_MultiValue;
                rhs.sel_flags &= !SF_MultiValue;
                rhs.p_prior = Some(lhs);
                rhs
            }
        });
    }
    let mut cur = cur.expect("at least one arm");
    let last_is_core = matches!(&arms_ast[n - 1], (OneSelect::Core(_), _));
    select_parse_tail(p, s, &mut cur, last_is_core)?;
    Ok(cur)
}

/// The arms of the (possibly compound) `s`, leftmost first, with their
/// operators.
#[inline(never)]
fn select_arms_of(s: &ast::Select) -> Result<Vec<(OneSelect<'_>, u8)>> {
    let mut arms_ast: Vec<(OneSelect, u8)> = Vec::with_capacity(1 + s.compound.len());
    let mut rest = &s.compound[..];
    if s.values_rows > 1 {
        arms_ast.push((OneSelect::Values(values_rows_of(s)), TK_SELECT));
        rest = &s.compound[(s.values_rows - 1).min(s.compound.len())..];
    } else {
        arms_ast.push((OneSelect::Core(s), TK_SELECT));
    }
    for (op, r) in rest {
        let one = if r.values_rows > 1 && r.compound.len() == r.values_rows - 1 {
            OneSelect::Values(values_rows_of(r))
        } else if !r.compound.is_empty()
            || r.values_rows > 1
            || !r.order_by.is_empty()
            || !r.ctes.is_empty()
        {
            // The parser flattens compounds: an arm has no compound, ORDER
            // BY or WITH of its own (those are syntax errors).
            return Err(super::internal_error("nested compound arm"));
        } else {
            OneSelect::Core(r)
        };
        let tk = match op {
            ast::CompoundOp::Union => TK_UNION,
            ast::CompoundOp::UnionAll => TK_ALL,
            ast::CompoundOp::Intersect => TK_INTERSECT,
            ast::CompoundOp::Except => TK_EXCEPT,
        };
        arms_ast.push((one, tk));
    }
    Ok(arms_ast)
}

/// The parse action of arm `i` (of `n`) of [`select_parse_body`].
#[inline(never)]
fn select_parse_arm(p: &mut Parse, a: &OneSelect<'_>, i: usize, n: usize) -> Result<Box<Select>> {
    match a {
        OneSelect::Core(a) => {
            let mut sel = select_new_boxed(p, a, a.values_rows > 0)?;
            if i + 1 < n {
                sel.sel_id = super::subquery::next_sel_id(p);
            }
            Ok(sel)
        }
        OneSelect::Values(rows) => select_parse_values_arm(p, rows, i).map(Box::new),
    }
}

/// A multi-row `VALUES` arm of [`select_parse_body`].
#[inline(never)]
fn select_parse_values_arm(p: &mut Parse, rows: &[&ast::Select], i: usize) -> Result<Select> {
    let mut v = values_parse(p, rows)?;
    if i > 0 && v.p_prior.is_some() {
        // A compound right-hand side becomes a FROM-clause
        // subquery: `SELECT * FROM (rhs)`.
        parser_double_link_select(&mut v);
        let mut w = Select {
            op: TK_SELECT,
            ..Select::default()
        };
        w.p_e_list.append(Expr::leaf(TK_ASTERISK));
        w.p_src.a.push(SrcItem {
            p_select: Some(Box::new(v)),
            i_cursor: -1,
            ..SrcItem::default()
        });
        w.sel_id = super::subquery::next_sel_id(p);
        v = w;
    }
    Ok(v)
}

/// The ORDER BY and LIMIT of [`select_parse_body`] (`last_is_core`: the
/// last arm is a `oneselect`, reduced after them).
#[inline(never)]
fn select_parse_tail(
    p: &mut Parse,
    s: &ast::Select,
    cur: &mut Select,
    last_is_core: bool,
) -> Result<()> {
    let mut order_by: Option<ExprList> = None;
    if !s.order_by.is_empty() {
        let mut list = ExprList::default();
        for (i, t) in s.order_by.iter().enumerate() {
            let mut it = order_term_from_ast(p, t)?;
            term_offset(&mut it.p_expr, s.order_by_spans.get(i), &p.vars);
            list.a.push(it);
        }
        order_by = Some(list);
    }
    // The LIMIT and OFFSET convert in source order, so a named parameter
    // takes its number where the parser met it: `LIMIT x OFFSET y`, but
    // `LIMIT y, x` (the comma form, OFFSET first).
    let p_limit = match &s.limit {
        Some(l) => {
            let (left, right) = match &s.offset {
                Some(o) if s.limit_comma => {
                    let right = expr_from_ast(o, &mut p.vars)?;
                    (expr_from_ast(l, &mut p.vars)?, Some(right))
                }
                Some(o) => {
                    let left = expr_from_ast(l, &mut p.vars)?;
                    (left, Some(expr_from_ast(o, &mut p.vars)?))
                }
                None => (expr_from_ast(l, &mut p.vars)?, None),
            };
            Some((left, right))
        }
        None => None,
    };
    // The last oneselect is reduced after its ORDER BY and LIMIT.
    if last_is_core {
        cur.sel_id = super::subquery::next_sel_id(p);
    }
    parser_double_link_select(cur);
    cur.p_order_by = order_by;
    cur.p_limit = p_limit;
    Ok(())
}

/// Whether `convertCompoundSelectToSubquery` rewrites `p`: a compound
/// that is not all UNION ALL, whose ORDER BY has a COLLATE term.
pub(crate) fn needs_convert_compound_select_to_subquery(p: &Select) -> bool {
    let Some(ob) = &p.p_order_by else {
        return false;
    };
    if p.p_prior.is_none() || p.sel_flags & SF_Recursive != 0 {
        return false;
    }
    let mut x = Some(p);
    while let Some(s) = x {
        if s.op != TK_ALL && s.op != TK_SELECT {
            break;
        }
        x = s.p_prior.as_deref();
    }
    if x.is_none() || ob.a.first().is_some_and(|it| it.i_order_by_col != 0) {
        return false;
    }
    ob.a.iter().any(|it| it.p_expr.has(EP_Collate))
}

/// `SF_Converted`: made by `convertCompoundSelectToSubquery`.
pub const SF_Converted: u32 = 0x0010000;

/// `convertCompoundSelectToSubquery`: rewrite the compound `p` (whose
/// ORDER BY has a COLLATE term) as `SELECT * FROM (compound) ORDER BY …`,
/// the outer query keeping the ORDER BY and LIMIT.
pub(crate) fn convert_compound_select_to_subquery(p: &mut Select) {
    let mut new = core::mem::take(p);
    p.p_order_by = new.p_order_by.take();
    p.p_limit = new.p_limit.take();
    p.sel_id = new.sel_id;
    p.op = TK_SELECT;
    p.sel_flags = (new.sel_flags & !SF_Distinct) | SF_Converted;
    p.i_limit = new.i_limit;
    p.i_offset = new.i_offset;
    p.n_select_row = new.n_select_row;
    p.p_e_list.append(Expr::leaf(TK_ASTERISK));
    p.p_src.a.push(SrcItem {
        p_select: Some(Box::new(new)),
        i_cursor: -1,
        ..SrcItem::default()
    });
}

/// `sqlite3SelectExpand`: walk the `Select` tree (rightmost arm first, as
/// `sqlite3WalkSelect` does), running `selectExpander` on every arm, then
/// expanding the subqueries of its expressions (the walker's expression
/// pass), and popping the WITH clause after the leftmost arm.
pub fn sqlite3_select_expand(p: &mut Parse, sel: &mut Select) -> Result<()> {
    crate::util::stack::check()?;
    if needs_convert_compound_select_to_subquery(sel) {
        convert_compound_select_to_subquery(sel);
    }
    let with_depth = p.sq.with_stack.len();
    let mut arms = select_unlink(core::mem::take(sel));
    let mut r = Ok(());
    // A `*` with nothing to expand leaves an error and the walk goes on
    // (into the expression subqueries and the arms to the left): a later
    // error replaces it.
    p.sq.expand_depth += 1;
    for i in (0..arms.len()).rev() {
        r = select_expander_soft(p, &mut arms[i]).and_then(|e| {
            if e.is_some() {
                // The walk goes on (into the expression subqueries and the
                // arms to the left) with the error left.
                p.sq.expand_err = e;
            }
            super::subquery::expand_expr_subqueries(p, &mut arms[i])
        });
        if r.is_err() {
            break;
        }
    }
    p.sq.expand_depth -= 1;
    // A later error replaced the one left; the outermost walk fails with
    // the one still left.
    if r.is_err() || p.sq.expand_depth == 0 {
        let left = p.sq.expand_err.take();
        if let (Ok(()), Some(e)) = (&r, left) {
            r = Err(e);
        }
    }
    // sqlite3SelectPopWith
    p.sq.with_stack.truncate(with_depth);
    *sel = select_relink(arms);
    r
}

/// `sqlite3ResolveSelectNames` (`resolveSelectStep`): resolve every arm,
/// rightmost first, then a compound's ORDER BY.
pub fn sqlite3_resolve_select_names(p: &mut Parse, sel: &mut Select) -> Result<()> {
    if sel.sel_flags & SF_Resolved != 0 {
        return Ok(());
    }
    let mut order_by = sel.p_order_by.take();
    let mut p_limit = sel.p_limit.take();
    let mut arms = select_unlink(core::mem::take(sel));
    let r = resolve_arms(p, &mut arms, &mut order_by, &mut p_limit);
    *sel = select_relink(arms);
    sel.p_order_by = order_by;
    sel.p_limit = p_limit;
    r
}

/// The body of [`sqlite3_resolve_select_names`] over the arms (leftmost
/// first); ORDER BY and LIMIT belong to the rightmost arm.
fn resolve_arms(
    p: &mut Parse,
    arms: &mut [Select],
    order_by: &mut Option<ExprList>,
    p_limit: &mut Option<(Expr, Option<Expr>)>,
) -> Result<()> {
    let n = arms.len();
    let is_compound = n > 1;
    // The LIMIT / OFFSET may not refer to any names: an empty context.
    if let Some((l, o)) = p_limit {
        let mut nc = NameContext {
            p_src_list: None,
            nc_flags: 0,
        };
        // No outer contexts either (`sNC.pNext == 0`).
        let outer = core::mem::take(&mut p.sq.nc_stack);
        let r = super::resolve::sqlite3_resolve_limit(p, &mut nc, l, o.as_mut());
        p.sq.nc_stack = outer;
        r?;
    }
    for i in (0..n).rev() {
        arms[i].sel_flags |= SF_Resolved;
        if !is_compound && let Some(mut ob) = order_by.take() {
            let r = resolve_select_core(p, &mut arms[i], Some(&mut ob));
            *order_by = Some(ob);
            r?;
        } else {
            resolve_select_core(p, &mut arms[i], None)?;
        }
        if i + 1 < n && arms[i].p_e_list.n_expr() != arms[i + 1].p_e_list.n_expr() {
            let (f, op) = (arms[i + 1].sel_flags, arms[i + 1].op);
            return Err(select_wrong_num_terms_error(p, f, op));
        }
    }
    if is_compound && let Some(mut ob) = order_by.take() {
        let r = resolve_compound_order_by(p, arms, &mut ob);
        *order_by = Some(ob);
        r?;
    }
    Ok(())
}

/// `sqlite3SelectPrep` for a (possibly compound) SELECT statement: build the
/// `Select` objects (parse actions), expand them (`sqlite3SelectExpand`),
/// resolve names (`sqlite3ResolveSelectNames`) and give FROM-clause
/// subqueries their column types (`sqlite3SelectAddTypeInfo`). Returns the
/// rightmost `Select`, its `p_prior` chain holding the arms to its left.
pub fn sqlite3_select_prep(p: &mut Parse, s: &ast::Select) -> Result<Select> {
    let mut sel = sqlite3_select_parse(p, s)?;
    sqlite3_select_prep_tree(p, &mut sel)?;
    Ok(sel)
}

/// The expand / resolve / type-info half of `sqlite3SelectPrep`, for an
/// already parsed `Select` tree.
pub fn sqlite3_select_prep_tree(p: &mut Parse, sel: &mut Select) -> Result<()> {
    sqlite3_select_expand(p, sel)?;
    sqlite3_resolve_select_names(p, sel)?;
    super::subquery::sqlite3_select_add_type_info(p, sel)
}

/// `SQLITE_FullColNames` (`db->flags`, `PRAGMA full_column_names`).
pub const SQLITE_FullColNames: u32 = 0x0000_0004;
/// `SQLITE_ShortColNames` (`db->flags`, `PRAGMA short_column_names`, on by
/// default).
pub const SQLITE_ShortColNames: u32 = 0x0000_0040;

/// `sqlite3GenerateColumnNames`: names come from the leftmost arm of a
/// compound; `PRAGMA full_column_names` / `short_column_names` pick how a
/// bare column is named.
#[inline(never)]
fn generate_column_names(p: &mut Parse, sel: &Select) {
    if !p.v.a_col_name.is_empty() {
        // pParse->colNamesSet
        return;
    }
    let full_name = p.trig.db_flags & SQLITE_FullColNames != 0;
    let src_name = p.trig.db_flags & SQLITE_ShortColNames != 0 || full_name;
    let mut sel = sel;
    while let Some(prior) = &sel.p_prior {
        sel = prior;
    }
    let mut names = Vec::with_capacity(sel.p_e_list.a.len());
    for (i, it) in sel.p_e_list.a.iter().enumerate() {
        let e = &it.p_expr;
        let name: String = if it.z_e_name.is_some() && it.e_e_name == ENAME_NAME {
            it.z_e_name.clone().unwrap_or_default()
        } else if src_name && e.op == TK_COLUMN {
            let tab = e.y_tab.as_ref().expect("column table");
            let mut i_col = e.i_column as i32;
            if i_col < 0 {
                i_col = tab.i_pkey as i32;
            }
            let z_col = if i_col < 0 {
                "rowid".to_string()
            } else {
                tab.a_col[i_col as usize].name.clone()
            };
            if full_name {
                format!("{}.{z_col}", tab.name)
            } else {
                z_col
            }
        } else {
            match &it.z_e_name {
                Some(z) => z.clone(),
                None => format!("column{}", i + 1),
            }
        };
        names.push(name);
    }
    p.v.a_col_name = names;
    // generateColumnTypes
    let mut scopes = alloc::vec![&sel.p_src];
    p.v.a_col_decltype = sel
        .p_e_list
        .a
        .iter()
        .map(|it| column_decltype(&mut scopes, &it.p_expr))
        .collect();
}

/// `columnType`: the declared type of result expression `e` when it is a
/// table column, followed through FROM-clause subqueries, views and CTEs
/// (or a scalar subquery returning one); `None` for anything else.
/// `scopes` are the FROM clauses `e` can see, innermost last (the
/// `NameContext.pNext` chain).
pub(super) fn column_decltype<'a>(scopes: &mut Vec<&'a SrcList>, e: &'a Expr) -> Option<String> {
    match e.op {
        TK_COLUMN => {
            let item = scopes
                .iter()
                .rev()
                .find_map(|src| src.a.iter().find(|it| it.i_cursor == e.i_table))?;
            if let Some(sub) = &item.p_select {
                // A subquery: the type of its result column.
                let col = usize::try_from(e.i_column).ok()?;
                let inner = &sub.p_e_list.a.get(col)?.p_expr;
                scopes.push(&sub.p_src);
                let t = column_decltype(scopes, inner);
                scopes.pop();
                return t;
            }
            let tab = item.p_tab.as_ref()?;
            let mut i_col = i32::from(e.i_column);
            if i_col < 0 {
                i_col = i32::from(tab.i_pkey);
            }
            if i_col < 0 {
                return Some(String::from("INTEGER"));
            }
            tab.a_col.get(i_col as usize)?.z_type.clone()
        }
        TK_SELECT => {
            let sub = e.x_select.as_deref()?;
            let first = &sub.p_e_list.a.first()?.p_expr;
            scopes.push(&sub.p_src);
            let t = column_decltype(scopes, first);
            scopes.pop();
            t
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------
// Code generation helpers.
// ---------------------------------------------------------------------

/// `sqlite3KeyInfoFromExprList`.
pub(super) fn sqlite3_key_info_from_expr_list(
    p: &mut Parse,
    list: &ExprList,
    i_start: usize,
    n_extra: usize,
) -> Result<KeyInfo> {
    let n_expr = list.a.len();
    let mut ki = KeyInfo::alloc(n_expr - i_start, n_extra + 1);
    for i in i_start..n_expr {
        let it = &list.a[i];
        let c = super::expr::record_coll_error(p, sqlite3_expr_coll_seq(p, &it.p_expr))?;
        ki.a_coll[i - i_start] = Some(c.unwrap_or_else(CollSeq::binary));
        ki.a_sort_flags[i - i_start] = it.sort_flags;
    }
    Ok(ki)
}

/// `sqlite3ExprCodeMove`.
fn sqlite3_expr_code_move(p: &mut Parse, i_from: i32, i_to: i32, n_reg: i32) {
    p.v.add_op3(OP_Move, i_from, i_to, n_reg);
}

/// `computeLimitRegisters`.
fn compute_limit_registers(p: &mut Parse, sel: &mut Select, i_break: i32) -> Result<()> {
    if sel.i_limit != 0 {
        return Ok(());
    }
    let Some((limit, offset)) = sel.p_limit.clone() else {
        return Ok(());
    };
    let i_limit = p.alloc_mem();
    sel.i_limit = i_limit;
    if let Some(n) = expr_is_integer(&limit, false) {
        p.v.add_op2(OP_Integer, n, i_limit);
        p.v.comment("LIMIT counter");
        if n == 0 {
            p.v.goto(i_break);
        } else if n >= 0 && sel.n_select_row > sqlite3_log_est(n as u64) {
            sel.n_select_row = sqlite3_log_est(n as u64);
            sel.sel_flags |= SF_FixedLimit;
        }
    } else {
        sqlite3_expr_code(p, &limit, i_limit)?;
        p.v.add_op1(OP_MustBeInt, i_limit);
        p.v.comment("LIMIT counter");
        p.may_abort();
        p.v.add_op2(OP_IfNot, i_limit, i_break);
    }
    if let Some(off) = offset {
        let i_offset = p.alloc_mem();
        sel.i_offset = i_offset;
        p.n_mem += 1; // the extra register for limit+offset
        sqlite3_expr_code(p, &off, i_offset)?;
        p.v.add_op1(OP_MustBeInt, i_offset);
        p.may_abort();
        p.v.comment("OFFSET counter");
        p.v.add_op3(OP_OffsetLimit, i_limit, i_offset + 1, i_offset);
        p.v.comment("LIMIT+OFFSET");
    }
    Ok(())
}

/// `codeOffset`.
fn code_offset(p: &mut Parse, i_offset: i32, i_continue: i32) {
    if i_offset > 0 {
        p.v.add_op3(OP_IfPos, i_offset, i_continue, 1);
        p.v.comment("OFFSET");
    }
}

/// `codeDistinct`.
pub(super) fn code_distinct(
    p: &mut Parse,
    e_tnct_type: u8,
    i_tab: i32,
    addr_repeat: i32,
    e_list: &ExprList,
    reg_elem: i32,
) -> Result<i32> {
    let n_result_col = e_list.n_expr();
    let mut i_ret = 0;
    match e_tnct_type {
        WHERE_DISTINCT_ORDERED => {
            let reg_prev = p.n_mem + 1;
            i_ret = reg_prev;
            p.n_mem += n_result_col;
            let i_jump = p.v.current_addr() + n_result_col;
            for i in 0..n_result_col {
                let coll = sqlite3_expr_coll_seq(p, &e_list.a[i as usize].p_expr)?;
                if i < n_result_col - 1 {
                    p.v.add_op3(OP_Ne, reg_elem + i, i_jump, reg_prev + i);
                } else {
                    p.v.add_op3(OP_Eq, reg_elem + i, addr_repeat, reg_prev + i);
                }
                p.v.change_p4(-1, coll.map_or(P4::NotUsed, P4::CollSeq));
                p.v.change_p5(SQLITE_NULLEQ as u16);
            }
            p.v.add_op3(OP_Copy, reg_elem, reg_prev, n_result_col - 1);
        }
        WHERE_DISTINCT_UNIQUE => {}
        _ => {
            let r1 = p.get_temp_reg();
            p.v.add_op4_int(OP_Found, i_tab, addr_repeat, reg_elem, n_result_col);
            p.v.add_op3(OP_MakeRecord, reg_elem, n_result_col, r1);
            p.v.add_op4_int(OP_IdxInsert, i_tab, r1, reg_elem, n_result_col);
            p.v.change_p5(OPFLAG_USESEEKRESULT);
            p.release_temp_reg(r1);
            i_ret = i_tab;
        }
    }
    Ok(i_ret)
}

/// `fixDistinctOpenEph`.
pub(super) fn fix_distinct_open_eph(
    p: &mut Parse,
    e_tnct_type: u8,
    i_val: i32,
    i_open_eph_addr: i32,
) {
    if p.z_err_msg.is_none()
        && (e_tnct_type == WHERE_DISTINCT_UNIQUE || e_tnct_type == WHERE_DISTINCT_ORDERED)
    {
        p.v.change_to_noop(i_open_eph_addr);
        if i_open_eph_addr + 1 < p.v.current_addr()
            && p.v.get_op(i_open_eph_addr + 1).opcode == OP_Explain
        {
            p.v.change_to_noop(i_open_eph_addr + 1);
        }
        if e_tnct_type == WHERE_DISTINCT_ORDERED {
            let op = p.v.get_op(i_open_eph_addr);
            op.opcode = OP_Null;
            op.p1 = 1;
            op.p2 = i_val;
        }
    }
}

/// `innerLoopLoadRow`.
fn inner_loop_load_row(p: &mut Parse, sel: &Select, info: RowLoadInfo) -> Result<()> {
    sqlite3_expr_code_expr_list(p, &sel.p_e_list, info.reg_result, 0, info.ecel_flags)?;
    Ok(())
}

/// `makeSorterRecord`.
fn make_sorter_record(
    p: &mut Parse,
    sort: &mut SortCtx,
    sel: &Select,
    reg_base: i32,
    n_base: i32,
) -> Result<i32> {
    let n_ob_sat = sort.n_ob_sat;
    let reg_out = p.alloc_mem();
    if let Some(info) = sort.p_deferred_row_load {
        inner_loop_load_row(p, sel, info)?;
    }
    p.v.add_op3(
        OP_MakeRecord,
        reg_base + n_ob_sat,
        n_base - n_ob_sat,
        reg_out,
    );
    Ok(reg_out)
}

/// `pushOntoSorter`.
#[allow(clippy::too_many_arguments)]
fn push_onto_sorter(
    p: &mut Parse,
    sort: &mut SortCtx,
    sel: &Select,
    reg_data: i32,
    reg_orig_data: i32,
    n_data: i32,
    n_prefix_reg: i32,
) -> Result<()> {
    sort.addr_push = p.v.current_addr();
    let b_seq = i32::from(sort.sort_flags & SORTFLAG_UseSorter == 0);
    let n_expr = sort.order_by().n_expr();
    let n_base = n_expr + b_seq + n_data;
    let n_ob_sat = sort.n_ob_sat;
    let mut reg_record = 0;
    let mut i_skip = 0;
    let reg_base = if n_prefix_reg != 0 {
        reg_data - n_prefix_reg
    } else {
        let r = p.n_mem + 1;
        p.n_mem += n_base;
        r
    };
    let i_limit = if sel.i_offset != 0 {
        sel.i_offset + 1
    } else {
        sel.i_limit
    };
    sort.label_done = p.make_label();
    let ob = sort.order_by().clone();
    let flags = SQLITE_ECEL_DUP
        | if reg_orig_data != 0 {
            SQLITE_ECEL_REF
        } else {
            0
        };
    sqlite3_expr_code_expr_list(p, &ob, reg_base, reg_orig_data, flags)?;
    if b_seq != 0 {
        p.v.add_op2(OP_Sequence, sort.i_e_cursor, reg_base + n_expr);
    }
    if n_prefix_reg == 0 && n_data > 0 {
        sqlite3_expr_code_move(p, reg_data, reg_base + n_expr + b_seq, n_data);
    }
    if n_ob_sat > 0 {
        reg_record = make_sorter_record(p, sort, sel, reg_base, n_base)?;
        let reg_prev_key = p.n_mem + 1;
        p.n_mem += n_ob_sat;
        let n_key = n_expr - n_ob_sat + b_seq;
        let addr_first = if b_seq != 0 {
            p.v.add_op1(OP_IfNot, reg_base + n_expr)
        } else {
            p.v.add_op1(OP_SequenceTest, sort.i_e_cursor)
        };
        p.v.add_op3(OP_Compare, reg_prev_key, reg_base, n_ob_sat);
        let addr_sort_index = sort.addr_sort_index;
        let old_ki = match &p.v.get_op(addr_sort_index).p4 {
            P4::KeyInfo(k) => (**k).clone(),
            // The sorter's OP_SorterOpen always carries its KeyInfo.
            _ => return Err(super::internal_error("sorter without KeyInfo")),
        };
        p.v.get_op(addr_sort_index).p2 = n_key + n_data;
        let mut pki = old_ki.clone();
        for f in pki.a_sort_flags.iter_mut().take(pki.n_key_field as usize) {
            *f = 0;
        }
        p.v.change_p4(-1, P4::KeyInfo(Rc::new(pki)));
        let new_ki = sqlite3_key_info_from_expr_list(
            p,
            &ob,
            n_ob_sat as usize,
            (old_ki.n_all_field - old_ki.n_key_field - 1) as usize,
        )?;
        p.v.get_op(addr_sort_index).p4 = P4::KeyInfo(Rc::new(new_ki));
        let addr_jmp = p.v.current_addr();
        p.v.add_op3(OP_Jump, addr_jmp + 1, 0, addr_jmp + 1);
        sort.label_bk_out = p.make_label();
        sort.reg_return = p.alloc_mem();
        p.v.add_op2(OP_Gosub, sort.reg_return, sort.label_bk_out);
        p.v.add_op1(OP_ResetSorter, sort.i_e_cursor);
        if i_limit != 0 {
            p.v.add_op2(OP_IfNot, i_limit, sort.label_done);
        }
        p.v.jump_here(addr_first);
        sqlite3_expr_code_move(p, reg_base, reg_prev_key, n_ob_sat);
        p.v.jump_here(addr_jmp);
    }
    if i_limit != 0 {
        let i_csr = sort.i_e_cursor;
        let a = p.v.current_addr() + 4;
        p.v.add_op2(OP_IfNotZero, i_limit, a);
        p.v.add_op2(OP_Last, i_csr, 0);
        i_skip =
            p.v.add_op4_int(OP_IdxLE, i_csr, 0, reg_base + n_ob_sat, n_expr - n_ob_sat);
        p.v.add_op1(OP_Delete, i_csr);
    }
    if reg_record == 0 {
        reg_record = make_sorter_record(p, sort, sel, reg_base, n_base)?;
    }
    let op = if sort.sort_flags & SORTFLAG_UseSorter != 0 {
        OP_SorterInsert
    } else {
        OP_IdxInsert
    };
    p.v.add_op4_int(
        op,
        sort.i_e_cursor,
        reg_record,
        reg_base + n_ob_sat,
        n_base - n_ob_sat,
    );
    if i_skip != 0 {
        let to = if sort.label_ob_lopt != 0 {
            sort.label_ob_lopt
        } else {
            p.v.current_addr()
        };
        p.v.change_p2(i_skip, to);
    }
    sort.addr_push_end = p.v.current_addr() - 1;
    Ok(())
}

/// `selectInnerLoop`: code the inside of the inner loop of a SELECT.
///
/// `src_tab >= 0` pulls the row from that cursor instead of evaluating the
/// result expressions.
#[allow(clippy::too_many_arguments)]
pub(super) fn select_inner_loop(
    p: &mut Parse,
    sel: &mut Select,
    src_tab: i32,
    mut sort: Option<&mut SortCtx>,
    distinct: Option<&DistinctCtx>,
    dest: &mut SelectDest,
    i_continue: i32,
    i_break: i32,
) -> Result<()> {
    let e_dest = dest.e_dest;
    let i_parm = dest.i_sd_parm;
    let mut n_prefix_reg = 0;
    let has_distinct = distinct.map_or(WHERE_DISTINCT_NOOP, |d| d.e_tnct_type);
    if sort.as_ref().is_some_and(|s| s.p_order_by.is_none()) {
        sort = None;
    }
    if sort.is_none() && has_distinct == 0 {
        code_offset(p, sel.i_offset, i_continue);
    }
    let mut n_result_col = sel.p_e_list.n_expr();
    if dest.i_sdst == 0 {
        if let Some(s) = sort.as_deref() {
            n_prefix_reg = s.order_by().n_expr();
            if s.sort_flags & SORTFLAG_UseSorter == 0 {
                n_prefix_reg += 1;
            }
            p.n_mem += n_prefix_reg;
        }
        dest.i_sdst = p.n_mem + 1;
        p.n_mem += n_result_col;
    } else if dest.i_sdst + n_result_col > p.n_mem {
        p.n_mem += n_result_col;
    }
    dest.n_sdst = n_result_col;
    let reg_result = dest.i_sdst;
    let mut reg_orig = reg_result;
    if src_tab >= 0 {
        for i in 0..n_result_col {
            p.v.add_op3(OP_Column, src_tab, i, reg_result + i);
            let z = sel.p_e_list.a[i as usize]
                .z_e_name
                .clone()
                .unwrap_or_default();
            p.v.comment(z);
        }
    } else if e_dest != SRT_Exists || has_distinct != 0 {
        let mut ecel_flags = if e_dest == SRT_Mem || e_dest == SRT_Output || e_dest == SRT_Coroutine
        {
            SQLITE_ECEL_DUP
        } else {
            0
        };
        if let Some(s) = sort.as_deref()
            && has_distinct == 0
            && e_dest != SRT_EphemTab
            && e_dest != SRT_Table
        {
            ecel_flags |= SQLITE_ECEL_OMITREF | SQLITE_ECEL_REF;
            let ob = s.order_by();
            for i in s.n_ob_sat..ob.n_expr() {
                let j = ob.a[i as usize].i_order_by_col as i32;
                if j > 0 {
                    sel.p_e_list.a[j as usize - 1].i_order_by_col = (i + 1 - s.n_ob_sat) as u16;
                }
            }
            for it in &sel.p_e_list.a {
                if it.i_order_by_col > 0 {
                    n_result_col -= 1;
                    reg_orig = 0;
                }
            }
        }
        let info = RowLoadInfo {
            reg_result,
            ecel_flags,
        };
        if sel.i_limit != 0 && ecel_flags & SQLITE_ECEL_OMITREF != 0 && n_prefix_reg > 0 {
            let s = sort.as_deref_mut().expect("sorter");
            s.p_deferred_row_load = Some(info);
            reg_orig = 0;
        } else {
            inner_loop_load_row(p, sel, info)?;
        }
    }

    // DISTINCT: skip rows seen before.
    if has_distinct != 0 {
        let d = distinct.expect("distinct context");
        let i_tab = code_distinct(
            p,
            d.e_tnct_type,
            d.tab_tnct,
            i_continue,
            &sel.p_e_list,
            reg_result,
        )?;
        fix_distinct_open_eph(p, d.e_tnct_type, i_tab, d.addr_tnct);
        if sort.is_none() {
            code_offset(p, sel.i_offset, i_continue);
        }
    }

    match e_dest {
        SRT_Fifo | SRT_DistFifo | SRT_Table | SRT_EphemTab => {
            let r1 = p.get_temp_range(n_prefix_reg + 1);
            p.v.add_op3(OP_MakeRecord, reg_result, n_result_col, r1 + n_prefix_reg);
            if e_dest == SRT_DistFifo {
                let addr = p.v.current_addr() + 4;
                p.v.add_op4_int(OP_Found, i_parm + 1, addr, r1, 0);
                p.v.add_op4_int(OP_IdxInsert, i_parm + 1, r1, reg_result, n_result_col);
            }
            if let Some(s) = sort.as_deref_mut() {
                push_onto_sorter(p, s, sel, r1 + n_prefix_reg, reg_orig, 1, n_prefix_reg)?;
            } else {
                let r2 = p.get_temp_reg();
                p.v.add_op2(OP_NewRowid, i_parm, r2);
                p.v.add_op3(OP_Insert, i_parm, r1, r2);
                p.v.change_p5(OPFLAG_APPEND);
                p.release_temp_reg(r2);
            }
            p.release_temp_range(r1, n_prefix_reg + 1);
        }
        SRT_Upfrom => {
            if let Some(s) = sort.as_deref_mut() {
                push_onto_sorter(p, s, sel, reg_result, reg_orig, n_result_col, n_prefix_reg)?;
            } else {
                let i2 = dest.i_sd_parm2;
                let r1 = p.get_temp_reg();
                p.v.add_op2(OP_IsNull, reg_result, i_break);
                p.v.add_op3(
                    OP_MakeRecord,
                    reg_result + i32::from(i2 < 0),
                    n_result_col - i32::from(i2 < 0),
                    r1,
                );
                if i2 < 0 {
                    p.v.add_op3(OP_Insert, i_parm, r1, reg_result);
                } else {
                    p.v.add_op4_int(OP_IdxInsert, i_parm, r1, reg_result, i2);
                }
            }
        }
        SRT_Set => {
            if let Some(s) = sort.as_deref_mut() {
                push_onto_sorter(p, s, sel, reg_result, reg_orig, n_result_col, n_prefix_reg)?;
                dest.i_sd_parm2 = 0;
            } else {
                let r1 = p.get_temp_reg();
                let aff = dest.z_aff_sdst.clone().unwrap_or_default();
                p.v.add_op4(
                    OP_MakeRecord,
                    reg_result,
                    n_result_col,
                    r1,
                    P4::Dynamic(aff),
                );
                p.v.add_op4_int(OP_IdxInsert, i_parm, r1, reg_result, n_result_col);
                if dest.i_sd_parm2 != 0 {
                    p.v.add_op4_int(OP_FilterAdd, dest.i_sd_parm2, 0, reg_result, n_result_col);
                    crate::vm::planner::where_::sqlite3_vdbe_explain(
                        p,
                        0,
                        String::from("CREATE BLOOM FILTER"),
                    );
                }
                p.release_temp_reg(r1);
            }
        }
        SRT_Exists => {
            p.v.add_op2(OP_Integer, 1, i_parm);
        }
        SRT_Mem => {
            if let Some(s) = sort.as_deref_mut() {
                push_onto_sorter(p, s, sel, reg_result, reg_orig, n_result_col, n_prefix_reg)?;
                dest.i_sd_parm = reg_result;
            } else if reg_result != i_parm {
                p.v.add_op3(OP_Copy, reg_result, i_parm, n_result_col - 1);
            }
        }
        SRT_Coroutine | SRT_Output => {
            if let Some(s) = sort.as_deref_mut() {
                push_onto_sorter(p, s, sel, reg_result, reg_orig, n_result_col, n_prefix_reg)?;
            } else if e_dest == SRT_Coroutine {
                p.v.add_op1(OP_Yield, dest.i_sd_parm);
            } else {
                p.v.add_op2(OP_ResultRow, reg_result, n_result_col);
            }
        }
        SRT_DistQueue | SRT_Queue => {
            let so = dest
                .p_order_by
                .clone()
                .ok_or_else(|| super::internal_error("queue without ORDER BY"))?;
            let n_key = so.n_expr();
            let r1 = p.get_temp_reg();
            let r2 = p.get_temp_range(n_key + 2);
            let r3 = r2 + n_key + 1;
            let mut addr_test = 0;
            if e_dest == SRT_DistQueue {
                addr_test =
                    p.v.add_op4_int(OP_Found, i_parm + 1, 0, reg_result, n_result_col);
            }
            p.v.add_op3(OP_MakeRecord, reg_result, n_result_col, r3);
            if e_dest == SRT_DistQueue {
                p.v.add_op2(OP_IdxInsert, i_parm + 1, r3);
                p.v.change_p5(OPFLAG_USESEEKRESULT);
            }
            for i in 0..n_key {
                let c = so.a[i as usize].i_order_by_col as i32;
                p.v.add_op2(OP_SCopy, reg_result + c - 1, r2 + i);
            }
            p.v.add_op2(OP_Sequence, i_parm, r2 + n_key);
            p.v.add_op3(OP_MakeRecord, r2, n_key + 2, r1);
            p.v.add_op4_int(OP_IdxInsert, i_parm, r1, r2, n_key + 2);
            if addr_test != 0 {
                p.v.jump_here(addr_test);
            }
            p.release_temp_reg(r1);
            p.release_temp_range(r2, n_key + 2);
        }
        _ => {
            // SRT_Discard
        }
    }

    // Jump to the end of the loop if the LIMIT is reached (a sorter limits
    // its own output).
    if sort.is_none() && sel.i_limit != 0 {
        p.v.add_op2(OP_DecrJumpZero, sel.i_limit, i_break);
    }
    Ok(())
}

/// `generateSortTail`: after the loop, run the sorter and output its rows.
fn generate_sort_tail(
    p: &mut Parse,
    sel: &Select,
    sort: &SortCtx,
    mut n_column: i32,
    dest: &mut SelectDest,
) -> Result<()> {
    let addr_break = sort.label_done;
    let addr_continue = p.make_label();
    let ob = sort.order_by();
    let e_dest = dest.e_dest;
    let i_parm = dest.i_sd_parm;
    let a_out_ex = &sel.p_e_list.a;
    let n_key = ob.n_expr() - sort.n_ob_sat;
    let z = if sort.n_ob_sat == 0 || n_key == 1 {
        format!(
            "USE TEMP B-TREE FOR {}ORDER BY",
            if sort.n_ob_sat != 0 {
                "LAST TERM OF "
            } else {
                ""
            }
        )
    } else {
        format!("USE TEMP B-TREE FOR LAST {n_key} TERMS OF ORDER BY")
    };
    let addr_explain = crate::vm::planner::where_::sqlite3_vdbe_explain(p, 0, z);
    {
        use crate::vm::planner::where_::{
            sqlite3_vdbe_scan_status_counters, sqlite3_vdbe_scan_status_range,
        };
        sqlite3_vdbe_scan_status_range(p, addr_explain, sort.addr_push, sort.addr_push_end);
        sqlite3_vdbe_scan_status_counters(p, addr_explain, addr_explain, sort.addr_push);
    }
    if sort.label_bk_out != 0 {
        p.v.add_op2(OP_Gosub, sort.reg_return, sort.label_bk_out);
        p.v.goto(addr_break);
        p.resolve_label(sort.label_bk_out);
    }
    let i_tab = sort.i_e_cursor;
    let (reg_row, reg_rowid);
    if e_dest == SRT_Output || e_dest == SRT_Coroutine || e_dest == SRT_Mem {
        if e_dest == SRT_Mem && sel.i_offset != 0 {
            p.v.add_op2(OP_Null, 0, dest.i_sdst);
        }
        reg_rowid = 0;
        reg_row = dest.i_sdst;
    } else {
        reg_rowid = p.get_temp_reg();
        if e_dest == SRT_EphemTab || e_dest == SRT_Table {
            reg_row = p.get_temp_reg();
            n_column = 0;
        } else {
            reg_row = p.get_temp_range(n_column);
        }
    }
    let addr;
    let i_sort_tab;
    let b_seq;
    if sort.sort_flags & SORTFLAG_UseSorter != 0 {
        let reg_sort_out = p.alloc_mem();
        i_sort_tab = p.n_tab;
        p.n_tab += 1;
        let mut addr_once = 0;
        if sort.label_bk_out != 0 {
            addr_once = p.v.add_op0(OP_Once);
        }
        p.v.add_op3(
            OP_OpenPseudo,
            i_sort_tab,
            reg_sort_out,
            n_key + 1 + n_column,
        );
        if addr_once != 0 {
            p.v.jump_here(addr_once);
        }
        addr = 1 + p.v.add_op2(OP_SorterSort, i_tab, addr_break);
        p.v.add_op3(OP_SorterData, i_tab, reg_sort_out, i_sort_tab);
        b_seq = 0;
    } else {
        addr = 1 + p.v.add_op2(OP_Sort, i_tab, addr_break);
        code_offset(p, sel.i_offset, addr_continue);
        i_sort_tab = i_tab;
        b_seq = 1;
        if sel.i_offset > 0 {
            p.v.add_op2(OP_AddImm, sel.i_limit, -1);
        }
    }
    let mut i_col = n_key + b_seq - 1;
    for it in a_out_ex.iter().take(n_column as usize) {
        if it.i_order_by_col == 0 {
            i_col += 1;
        }
    }
    for i in (0..n_column).rev() {
        let it = &a_out_ex[i as usize];
        let i_read = if it.i_order_by_col != 0 {
            it.i_order_by_col as i32 - 1
        } else {
            let r = i_col;
            i_col -= 1;
            r
        };
        p.v.add_op3(OP_Column, i_sort_tab, i_read, reg_row + i);
        let z = it.z_e_name.clone().unwrap_or_default();
        p.v.comment(z);
    }
    crate::vm::planner::where_::sqlite3_vdbe_scan_status_range(p, addr_explain, addr_explain, -1);
    match e_dest {
        SRT_Table | SRT_EphemTab => {
            p.v.add_op3(OP_Column, i_sort_tab, n_key + b_seq, reg_row);
            p.v.add_op2(OP_NewRowid, i_parm, reg_rowid);
            p.v.add_op3(OP_Insert, i_parm, reg_row, reg_rowid);
            p.v.change_p5(OPFLAG_APPEND);
        }
        SRT_Set => {
            let aff = dest.z_aff_sdst.clone().unwrap_or_default();
            p.v.add_op4(
                OP_MakeRecord,
                reg_row,
                n_column,
                reg_rowid,
                P4::Dynamic(aff),
            );
            p.v.add_op4_int(OP_IdxInsert, i_parm, reg_rowid, reg_row, n_column);
        }
        SRT_Mem => {}
        SRT_Upfrom => {
            let i2 = dest.i_sd_parm2;
            let r1 = p.get_temp_reg();
            p.v.add_op3(
                OP_MakeRecord,
                reg_row + i32::from(i2 < 0),
                n_column - i32::from(i2 < 0),
                r1,
            );
            if i2 < 0 {
                p.v.add_op3(OP_Insert, i_parm, r1, reg_row);
            } else {
                p.v.add_op4_int(OP_IdxInsert, i_parm, r1, reg_row, i2);
            }
        }
        _ => {
            if e_dest == SRT_Output {
                p.v.add_op2(OP_ResultRow, dest.i_sdst, n_column);
            } else {
                p.v.add_op1(OP_Yield, dest.i_sd_parm);
            }
        }
    }
    if reg_rowid != 0 {
        if e_dest == SRT_Set {
            p.release_temp_range(reg_row, n_column);
        } else {
            p.release_temp_reg(reg_row);
        }
        p.release_temp_reg(reg_rowid);
    }
    p.resolve_label(addr_continue);
    if sort.sort_flags & SORTFLAG_UseSorter != 0 {
        p.v.add_op2(OP_SorterNext, i_tab, addr);
    } else {
        p.v.add_op2(OP_Next, i_tab, addr);
    }
    let last = p.v.current_addr() - 1;
    crate::vm::planner::where_::sqlite3_vdbe_scan_status_range(p, addr_explain, last, -1);
    if sort.reg_return != 0 {
        p.v.add_op1(OP_Return, sort.reg_return);
    }
    p.resolve_label(addr_break);
    Ok(())
}

// ---------------------------------------------------------------------
// The planner interface.
// ---------------------------------------------------------------------

/// What `sqlite3WhereBegin` reports back to `sqlite3Select`.
struct WhereResult {
    w: WhereInfo,
    /// `sqlite3WhereIsOrdered`.
    n_ob_sat: i32,
    /// `sqlite3WhereIsDistinct`.
    e_distinct: u8,
}

/// `sqlite3WhereBegin(pParse, pTabList, pWhere, pOrderBy, pResultSet, p,
/// wctrlFlags, p->nSelectRow)` for a SELECT.
fn select_where_begin(
    p: &mut Parse,
    sel: &Select,
    order_by: Option<&ExprList>,
    want_distinct: bool,
    wctrl_flags: u16,
) -> Result<WhereResult> {
    let flags = wctrl_flags
        | if want_distinct {
            WHERE_WANT_DISTINCT
        } else {
            0
        };
    let w = sqlite3_where_begin(
        p,
        &sel.p_src,
        sel.p_where.as_ref(),
        order_by,
        Some(&sel.p_e_list),
        Some(sel),
        flags,
        i32::from(sel.n_select_row),
    )?;
    let n_ob_sat = w.is_ordered();
    let e_distinct = w.is_distinct();
    Ok(WhereResult {
        w,
        n_ob_sat,
        e_distinct,
    })
}

// ---------------------------------------------------------------------
// sqlite3Select.
// ---------------------------------------------------------------------

/// `sqlite3Select`: code the (prepared) SELECT `sel` into `dest`.
pub fn sqlite3_select(p: &mut Parse, sel: &mut Select, dest: &mut SelectDest) -> Result<()> {
    // `if( p==0 || pParse->nErr ) return 1;`: an error recorded while
    // coding (a subquery's) stops the select; its caller goes on coding.
    if let Some(m) = &p.z_err_msg {
        p.select_abort = true;
        return Err(Error::Error(m.clone()));
    }
    if !super::auth::auth_select(p)? {
        return Ok(());
    }
    // `p->pNext!=0`: the left part of a UNION ALL compound.
    let has_next = core::mem::take(&mut p.sq.select_has_next);
    let compound = sel.p_prior.is_some();
    p.sq.multi_select_has_next = has_next;
    let r = sqlite3_select_body(p, sel, dest);
    // select_end: ExplainQueryPlanPop (subqueries area: closes the
    // CO-ROUTINE / MATERIALIZE / SUBQUERY line of a nested select); a
    // compound pops only when it is not itself the left part of one.
    if !(compound && has_next) {
        crate::vm::planner::where_::sqlite3_vdbe_explain_pop(p);
    }
    r
}

/// The body of [`sqlite3_select`].
fn sqlite3_select_body(p: &mut Parse, sel: &mut Select, dest: &mut SelectDest) -> Result<()> {
    // Compound SELECTs recurse once per arm: the native-stack budget
    // (`crate::util::stack`) fails the statement cleanly.
    crate::util::stack::check()?;
    // IgnorableDistinct(pDest): these destinations ignore ORDER BY too.
    if dest.e_dest <= SRT_DistQueue {
        if sel.p_order_by.is_some() {
            sel.p_order_by = None; // selectOmitOrderBy
        }
        let limit_no_offset = sel.p_limit.as_ref().is_some_and(|l| l.1.is_none());
        if (dest.e_dest != SRT_Exists || limit_no_offset)
            && (dest.e_dest != SRT_Discard || sel.p_limit.is_none())
        {
            sel.sel_flags &= !SF_Distinct;
        }
    }
    if dest.e_dest == SRT_Output {
        generate_column_names(p, sel);
    }
    // Window functions area: move the query into a FROM-clause subquery.
    super::window::sqlite3_window_rewrite(p, sel)?;
    let is_agg = sel.sel_flags & SF_Aggregate != 0;
    // Subqueries area: OUTER JOIN strength reduction, ORDER BY elimination
    // in and flattening of FROM-clause subqueries (tag-select-0200).
    if sel.p_prior.is_none() {
        super::subquery::select_from_terms_simplify(p, sel, is_agg)?;
    }
    if sel.p_prior.is_some() {
        return multi_select(p, sel, dest);
    }
    select_core(p, sel, dest, is_agg)
}

/// [`sqlite3_select_body`] of a simple (non-compound) SELECT, in a frame of
/// its own: a compound recurses through `multi_select` once per arm without
/// holding this frame (native-stack budget).
#[inline(never)]
fn select_core(p: &mut Parse, sel: &mut Select, dest: &mut SelectDest, is_agg: bool) -> Result<()> {
    let mut s_sort = SortCtx {
        p_order_by: sel.p_order_by.clone(),
        ..SortCtx::default()
    };

    // Subqueries area: existsToJoin (tag-select-0310).
    if p.sq.b_has_exists {
        super::subquery::exists_to_join(p, sel)?;
    }
    // WHERE-clause constant propagation (tag-select-0330).
    from::sqlite3_propagate_constants(p, sel)?;
    // Subqueries area: code the FROM-clause subqueries (tag-select-0400).
    // Count()-of-VIEW optimization (tag-select-0350). `is_agg` keeps its
    // value, as in C.
    super::subquery::count_of_view_optimization(sel);
    super::subquery::select_code_from_subqueries(p, sel)?;

    let mut s_distinct = DistinctCtx {
        is_tnct: u8::from(sel.sel_flags & SF_Distinct != 0),
        ..DistinctCtx::default()
    };

    // DISTINCT with an identical ORDER BY becomes a GROUP BY
    // (tag-select-0500).
    if sel.sel_flags & (SF_Distinct | SF_Aggregate) == SF_Distinct
        && copy_sort_order(&mut sel.p_e_list, s_sort.p_order_by.as_ref())
        && expr_list_compare(&sel.p_e_list, s_sort.p_order_by.as_ref().expect("ORDER BY")) == 0
    {
        sel.sel_flags &= !SF_Distinct;
        let mut gb = sel.p_e_list.clone();
        for (i, it) in gb.a.iter_mut().enumerate() {
            it.i_order_by_col = i as u16 + 1;
        }
        sel.p_group_by = Some(gb);
        sel.sel_flags |= SF_Aggregate;
        // isTnct keeps the original SF_Distinct setting.
        s_distinct.is_tnct = 2;
    }

    // The ORDER BY sorting index (made a no-op later if not needed).
    if let Some(ob) = &s_sort.p_order_by {
        let ki = sqlite3_key_info_from_expr_list(p, ob, 0, sel.p_e_list.a.len())?;
        s_sort.i_e_cursor = p.n_tab;
        p.n_tab += 1;
        s_sort.addr_sort_index = p.v.add_op4(
            OP_OpenEphemeral,
            s_sort.i_e_cursor,
            ob.n_expr() + 1 + sel.p_e_list.n_expr(),
            0,
            P4::KeyInfo(Rc::new(ki)),
        );
    } else {
        s_sort.addr_sort_index = -1;
    }

    if dest.e_dest == SRT_EphemTab {
        p.v.add_op2(OP_OpenEphemeral, dest.i_sd_parm, sel.p_e_list.n_expr());
        if sel.sel_flags & SF_NestedFrom != 0 {
            // Delete or NULL-out result columns that will never be used.
            let list = &mut sel.p_e_list.a;
            while list.len() > 1 && !list.last().expect("column").b_used {
                list.pop();
            }
            for it in list.iter_mut() {
                if !it.b_used {
                    it.p_expr.op = TK_NULL;
                }
            }
        }
    }

    // The limiter.
    let i_end = p.make_label();
    if sel.sel_flags & SF_FixedLimit == 0 {
        sel.n_select_row = 320;
    }
    if sel.p_limit.is_some() {
        compute_limit_registers(p, sel, i_end)?;
    }
    if sel.i_limit == 0 && s_sort.addr_sort_index >= 0 {
        p.v.change_opcode(s_sort.addr_sort_index, OP_SorterOpen);
        s_sort.sort_flags |= SORTFLAG_UseSorter;
    }

    // The ephemeral index for the distinct set.
    if sel.sel_flags & SF_Distinct != 0 {
        s_distinct.tab_tnct = p.n_tab;
        p.n_tab += 1;
        let ki = sqlite3_key_info_from_expr_list(p, &sel.p_e_list, 0, 0)?;
        s_distinct.addr_tnct = p.v.add_op4(
            OP_OpenEphemeral,
            s_distinct.tab_tnct,
            0,
            0,
            P4::KeyInfo(Rc::new(ki)),
        );
        p.v.change_p5(BTREE_UNORDERED);
        s_distinct.e_tnct_type = WHERE_DISTINCT_UNORDERED;
    } else {
        s_distinct.e_tnct_type = WHERE_DISTINCT_NOOP;
    }

    if is_agg || sel.p_group_by.is_some() {
        // Aggregate functions, a GROUP BY clause, or both (aggregates area).
        super::aggregate::sqlite3_select_aggregate(p, sel, dest, &mut s_sort, &mut s_distinct)?;
        if s_distinct.e_tnct_type == WHERE_DISTINCT_UNORDERED {
            crate::vm::planner::where_::sqlite3_vdbe_explain(
                p,
                0,
                "USE TEMP B-TREE FOR DISTINCT".into(),
            );
        }
        if s_sort.p_order_by.is_some() {
            let n = sel.p_e_list.n_expr();
            generate_sort_tail(p, sel, &s_sort, n, dest)?;
        }
        p.resolve_label(i_end);
        return Ok(());
    }

    // No aggregates and no GROUP BY.
    let wctrl_flags = (sel.sel_flags & SF_FixedLimit) as u16;
    let has_win = !sel.p_win_obj.is_empty();
    if has_win {
        super::window::sqlite3_window_code_init(p, sel)?;
    }
    let r = select_where_begin(
        p,
        sel,
        s_sort.p_order_by.as_ref(),
        s_distinct.is_tnct != 0,
        wctrl_flags,
    )?;
    if r.w.n_row_out < sel.n_select_row {
        sel.n_select_row = r.w.n_row_out;
        if dest.e_dest <= SRT_DistQueue && dest.e_dest >= SRT_DistFifo {
            sel.n_select_row -= 30;
        }
    }
    if s_distinct.is_tnct != 0 && r.e_distinct != 0 {
        s_distinct.e_tnct_type = r.e_distinct;
    }
    if let Some(ob) = &s_sort.p_order_by {
        s_sort.n_ob_sat = r.n_ob_sat;
        s_sort.label_ob_lopt = r.w.order_by_limit_opt_label();
        if s_sort.n_ob_sat == ob.n_expr() {
            s_sort.p_order_by = None;
        }
    }
    if s_sort.addr_sort_index >= 0 && s_sort.p_order_by.is_none() {
        p.v.change_to_noop(s_sort.addr_sort_index);
    }
    let w = r.w;
    if has_win {
        let addr_gosub = p.make_label();
        let i_cont = p.make_label();
        let i_break = p.make_label();
        let reg_gosub = p.alloc_mem();
        super::window::sqlite3_window_code_step(p, sel, w, reg_gosub, addr_gosub)?;
        p.v.add_op2(OP_Goto, 0, i_break);
        p.resolve_label(addr_gosub);
        p.v.noop_comment("inner-loop subroutine");
        s_sort.label_ob_lopt = 0;
        select_inner_loop(
            p,
            sel,
            -1,
            Some(&mut s_sort),
            Some(&s_distinct),
            dest,
            i_cont,
            i_break,
        )?;
        p.resolve_label(i_cont);
        p.v.add_op1(OP_Return, reg_gosub);
        p.v.comment("end inner-loop subroutine");
        p.resolve_label(i_break);
    } else {
        let (i_cont, i_brk) = (w.continue_label(), w.break_label());
        select_inner_loop(
            p,
            sel,
            -1,
            Some(&mut s_sort),
            Some(&s_distinct),
            dest,
            i_cont,
            i_brk,
        )?;
        sqlite3_where_end(p, w)?;
    }

    if s_distinct.e_tnct_type == WHERE_DISTINCT_UNORDERED {
        crate::vm::planner::where_::sqlite3_vdbe_explain(
            p,
            0,
            "USE TEMP B-TREE FOR DISTINCT".into(),
        );
    }
    if s_sort.p_order_by.is_some() {
        let n = sel.p_e_list.n_expr();
        generate_sort_tail(p, sel, &s_sort, n, dest)?;
    }
    p.resolve_label(i_end);
    Ok(())
}

/// `sqlite3CopySortOrder`.
pub(super) fn copy_sort_order(p1: &mut ExprList, p2: Option<&ExprList>) -> bool {
    match p2 {
        Some(p2) if p1.a.len() == p2.a.len() => {
            for (a, b) in p1.a.iter_mut().zip(&p2.a) {
                a.sort_flags = b.sort_flags & KEYINFO_ORDER_DESC;
            }
            true
        }
        _ => false,
    }
}

/// `sqlite3ExprListCompare(pA, pB, -1)`.
pub(super) fn expr_list_compare(a: &ExprList, b: &ExprList) -> i32 {
    if a.a.len() != b.a.len() {
        return 1;
    }
    for (x, y) in a.a.iter().zip(&b.a) {
        if x.sort_flags != y.sort_flags {
            return 1;
        }
        if sqlite3_expr_compare(Some(&x.p_expr), Some(&y.p_expr), -1) != 0 {
            return 1;
        }
    }
    0
}

// ---------------------------------------------------------------------
// Compound SELECT.
// ---------------------------------------------------------------------

/// `multiSelectCollSeq`: the collating sequence of column `i_col` of the
/// compound ending at `sel` (the leftmost arm that has one).
fn multi_select_coll_seq(p: &Parse, sel: &Select, i_col: usize) -> Result<Option<CollSeq>> {
    let mut ret = match &sel.p_prior {
        Some(prior) => multi_select_coll_seq(p, prior, i_col)?,
        None => None,
    };
    if ret.is_none()
        && i_col < sel.p_e_list.a.len()
        && (sel.sel_flags & SF_Values == 0 || sel.p_src.a.is_empty())
    {
        ret = sqlite3_expr_coll_seq(p, &sel.p_e_list.a[i_col].p_expr)?;
    }
    Ok(ret)
}

/// `multiSelectByMergeKeyInfo`: the KeyInfo for a compound's ORDER BY;
/// also adds the implied COLLATE to every ORDER BY term.
fn multi_select_by_merge_key_info(p: &Parse, sel: &mut Select, n_extra: usize) -> Result<KeyInfo> {
    let mut ob = sel.p_order_by.take().unwrap_or_default();
    let n = ob.a.len();
    let mut ki = KeyInfo::alloc(n + n_extra, 1);
    for i in 0..n {
        let coll = if ob.a[i].p_expr.flags & EP_Collate != 0 {
            sqlite3_expr_coll_seq(p, &ob.a[i].p_expr)?
        } else {
            let c = multi_select_coll_seq(p, sel, ob.a[i].i_order_by_col as usize - 1)?
                .unwrap_or_else(CollSeq::binary);
            let t = core::mem::take(&mut ob.a[i].p_expr);
            ob.a[i].p_expr = expr_add_collate_string(t, &c.name);
            Some(c)
        };
        ki.a_coll[i] = coll;
        ki.a_sort_flags[i] = ob.a[i].sort_flags;
    }
    sel.p_order_by = Some(ob);
    Ok(ki)
}

/// `selectIsUnionAll`.
fn select_is_union_all(sel: &Select) -> bool {
    let mut s = sel;
    while let Some(prior) = &s.p_prior {
        if s.op != TK_ALL {
            return false;
        }
        s = prior;
    }
    true
}

/// `selectIsUnionAndUnionAll`.
fn select_is_union_and_union_all(sel: &Select) -> bool {
    let mut s = sel.p_prior.as_deref().expect("compound");
    while s.p_prior.is_some() && s.op == TK_UNION {
        s = s.p_prior.as_deref().expect("compound");
    }
    select_is_union_all(s)
}

/// `unionWithLimitOne`.
fn union_with_limit_one(sel: &Select) -> bool {
    if sel.op != TK_UNION {
        return false;
    }
    match &sel.p_limit {
        Some((l, None)) => expr_is_integer(l, false) == Some(1),
        _ => false,
    }
}

/// `multiSelectValues`: code a compound that is a multi-row VALUES clause
/// (`SF_MultiValue`) as one `selectInnerLoop` per row, leftmost first. With
/// a LIMIT (exactly 1: `SELECT (VALUES(1),(2))`) only the first row is
/// coded. Returns false (`rc < 0`) for a row with window functions.
#[inline(never)]
fn multi_select_values(p: &mut Parse, sel: &mut Select, dest: &mut SelectDest) -> Result<bool> {
    let b_show_all = sel.p_limit.is_none();
    let mut n_row = 1;
    let mut s = Some(&*sel);
    while let Some(x) = s {
        if !x.p_win.is_empty() {
            return Ok(false);
        }
        if x.p_prior.is_some() && b_show_all {
            n_row += 1;
        }
        s = x.p_prior.as_deref();
    }
    let plural = if n_row == 1 { "" } else { "S" };
    crate::vm::planner::where_::sqlite3_vdbe_explain(
        p,
        0,
        format!("SCAN {n_row} CONSTANT ROW{plural}"),
    );
    let mut arms = select_unlink(core::mem::take(sel));
    let mut r = Ok(());
    for arm in arms.iter_mut() {
        r = select_inner_loop(p, arm, -1, None, None, dest, 1, 1);
        if r.is_err() || !b_show_all {
            break;
        }
        arm.n_select_row = n_row as _;
    }
    *sel = select_relink(arms);
    r.map(|()| true)
}

/// `multiSelect`: code a compound SELECT (`sel` is the rightmost arm).
fn multi_select(p: &mut Parse, sel: &mut Select, p_dest: &mut SelectDest) -> Result<()> {
    let has_next = core::mem::take(&mut p.sq.multi_select_has_next);
    let mut dest = p_dest.clone();
    if dest.e_dest == SRT_EphemTab {
        p.v.add_op2(OP_OpenEphemeral, dest.i_sd_parm, sel.p_e_list.n_expr());
        dest.e_dest = SRT_Table;
    }
    if sel.sel_flags & SF_MultiValue != 0 && multi_select_values(p, sel, &mut dest)? {
        p_dest.i_sdst = dest.i_sdst;
        p_dest.n_sdst = dest.n_sdst;
        p_dest.i_sd_parm2 = dest.i_sd_parm2;
        return Ok(());
    }
    if sel.sel_flags & SF_Recursive != 0 && has_anchor(sel) {
        // Subqueries area: a recursive CTE.
        let r = generate_with_recursive_query(p, sel, &mut dest);
        p_dest.i_sdst = dest.i_sdst;
        p_dest.n_sdst = dest.n_sdst;
        return r;
    }
    if sel.p_order_by.is_some() {
        return multi_select_by_merge(p, sel, p_dest);
    } else if !select_is_union_all(sel)
        && !(union_with_limit_one(sel) && select_is_union_and_union_all(sel))
    {
        // EXCEPT, INTERSECT and UNION always merge: invent an ORDER BY 1.
        invent_order_by_1(sel);
        return multi_select_by_merge(p, sel, p_dest);
    }
    multi_select_union_all(p, sel, p_dest, &mut dest, has_next)
}

/// The UNION ALL (without ORDER BY, or UNION with LIMIT 1) half of
/// [`multi_select`]: run the left compound, then this arm. A frame of its
/// own: a compound recurses through it once per arm.
#[inline(never)]
fn multi_select_union_all(
    p: &mut Parse,
    sel: &mut Select,
    p_dest: &mut SelectDest,
    dest: &mut SelectDest,
    has_next: bool,
) -> Result<()> {
    let mut prior = sel.p_prior.take().expect("compound");
    union_all_prior_setup(p, sel, &mut prior);
    p.sq.select_has_next = true;
    let rc = sqlite3_select(p, &mut prior, dest);
    prior.p_limit = None;
    rc?;
    sel.i_limit = prior.i_limit;
    sel.i_offset = prior.i_offset;
    let mut addr = 0;
    if sel.i_limit != 0 {
        addr = p.v.add_op1(OP_IfNot, sel.i_limit);
        p.v.comment("Jump ahead if LIMIT reached");
        if sel.i_offset != 0 {
            p.v.add_op3(OP_OffsetLimit, sel.i_limit, sel.i_offset + 1, sel.i_offset);
        }
    }
    crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, "UNION ALL".into());
    let rc = sqlite3_select(p, sel, dest);
    sel.n_select_row =
        crate::vm::planner::sqlite3_log_est_add(sel.n_select_row, prior.n_select_row);
    sel.p_prior = Some(prior);
    rc?;
    union_all_limit_rows(sel);
    if addr != 0 {
        p.v.jump_here(addr);
    }
    if !has_next {
        crate::vm::planner::where_::sqlite3_vdbe_explain_pop(p);
    }
    p_dest.i_sdst = dest.i_sdst;
    p_dest.n_sdst = dest.n_sdst;
    p_dest.i_sd_parm2 = dest.i_sd_parm2;
    Ok(())
}

/// The `ORDER BY 1` of a compound that merges (EXCEPT, INTERSECT, UNION).
#[inline(never)]
fn invent_order_by_1(sel: &mut Select) {
    let mut ob = ExprList::default();
    ob.append(Expr::int(1));
    ob.a[0].i_order_by_col = 1;
    sel.p_order_by = Some(ob);
}

/// The left compound of a UNION ALL: its plan lines and the LIMIT /
/// OFFSET it shares (a frame of its own, off the per-arm recursion).
#[inline(never)]
fn union_all_prior_setup(p: &mut Parse, sel: &Select, prior: &mut Select) {
    if prior.p_prior.is_none() {
        crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, "COMPOUND QUERY".into());
        crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, "LEFT-MOST SUBQUERY".into());
    }
    prior.i_limit = sel.i_limit;
    prior.i_offset = sel.i_offset;
    prior.p_limit = sel.p_limit.clone();
}

/// A constant LIMIT bounds the estimated rows of a UNION ALL.
#[inline(never)]
fn union_all_limit_rows(sel: &mut Select) {
    if let Some((l, _)) = &sel.p_limit
        && let Some(n) = expr_is_integer(l, false)
        && n > 0
        && sel.n_select_row > sqlite3_log_est(n as u64)
    {
        sel.n_select_row = sqlite3_log_est(n as u64);
    }
}

/// `generateOutputSubroutine`: the subroutine of `multiSelectByMerge` that
/// outputs the current row of coroutine `p_in`.
#[allow(clippy::too_many_arguments)]
fn generate_output_subroutine(
    p: &mut Parse,
    sel: &Select,
    p_in: &SelectDest,
    dest: &mut SelectDest,
    reg_return: i32,
    reg_prev: i32,
    key_info: Option<&Rc<KeyInfo>>,
    i_break: i32,
) -> Result<i32> {
    let addr = p.v.current_addr();
    let i_continue = p.make_label();
    if reg_prev != 0 {
        let addr1 = p.v.add_op1(OP_IfNot, reg_prev);
        let ki = key_info.expect("dedup key info").clone();
        let addr2 = p.v.add_op4(
            OP_Compare,
            p_in.i_sdst,
            reg_prev + 1,
            p_in.n_sdst,
            P4::KeyInfo(ki),
        );
        p.v.add_op3(OP_Jump, addr2 + 2, i_continue, addr2 + 2);
        p.v.jump_here(addr1);
        p.v.add_op3(OP_Copy, p_in.i_sdst, reg_prev + 1, p_in.n_sdst - 1);
        p.v.add_op2(OP_Integer, 1, reg_prev);
    }
    code_offset(p, sel.i_offset, i_continue);
    match dest.e_dest {
        SRT_Fifo | SRT_DistFifo | SRT_Table | SRT_EphemTab => {
            let r1 = p.get_temp_reg();
            let r2 = p.get_temp_reg();
            let i_parm = dest.i_sd_parm;
            p.v.add_op3(OP_MakeRecord, p_in.i_sdst, p_in.n_sdst, r1);
            if dest.e_dest == SRT_DistFifo {
                p.v.add_op4_int(OP_IdxInsert, i_parm + 1, r1, p_in.i_sdst, p_in.n_sdst);
            }
            p.v.add_op2(OP_NewRowid, i_parm, r2);
            p.v.add_op3(OP_Insert, i_parm, r1, r2);
            p.v.change_p5(OPFLAG_APPEND);
            p.release_temp_reg(r2);
            p.release_temp_reg(r1);
        }
        SRT_Exists => {
            p.v.add_op2(OP_Integer, 1, dest.i_sd_parm);
        }
        SRT_Set => {
            let r1 = p.get_temp_reg();
            let aff = dest.z_aff_sdst.clone().unwrap_or_default();
            p.v.add_op4(
                OP_MakeRecord,
                p_in.i_sdst,
                p_in.n_sdst,
                r1,
                P4::Dynamic(aff),
            );
            p.v.add_op4_int(OP_IdxInsert, dest.i_sd_parm, r1, p_in.i_sdst, p_in.n_sdst);
            if dest.i_sd_parm2 > 0 {
                p.v.add_op4_int(OP_FilterAdd, dest.i_sd_parm2, 0, p_in.i_sdst, p_in.n_sdst);
                crate::vm::planner::where_::sqlite3_vdbe_explain(
                    p,
                    0,
                    String::from("CREATE BLOOM FILTER"),
                );
            }
            p.release_temp_reg(r1);
        }
        SRT_Mem => {
            sqlite3_expr_code_move(p, p_in.i_sdst, dest.i_sd_parm, p_in.n_sdst);
        }
        SRT_Coroutine => {
            if dest.i_sdst == 0 {
                dest.i_sdst = p.get_temp_range(p_in.n_sdst);
                dest.n_sdst = p_in.n_sdst;
            }
            sqlite3_expr_code_move(p, p_in.i_sdst, dest.i_sdst, p_in.n_sdst);
            p.v.add_op1(OP_Yield, dest.i_sd_parm);
        }
        SRT_DistQueue | SRT_Queue => {
            let so = dest
                .p_order_by
                .clone()
                .ok_or_else(|| super::internal_error("queue without ORDER BY"))?;
            let n_key = so.n_expr();
            let i_parm = dest.i_sd_parm;
            let r1 = p.get_temp_reg();
            let r2 = p.get_temp_range(n_key + 2);
            let r3 = r2 + n_key + 1;
            p.v.add_op3(OP_MakeRecord, p_in.i_sdst, p_in.n_sdst, r3);
            if dest.e_dest == SRT_DistQueue {
                p.v.add_op2(OP_IdxInsert, i_parm + 1, r3);
            }
            for ii in 0..n_key {
                let c = so.a[ii as usize].i_order_by_col as i32;
                p.v.add_op2(OP_SCopy, p_in.i_sdst + c - 1, r2 + ii);
            }
            p.v.add_op2(OP_Sequence, i_parm, r2 + n_key);
            p.v.add_op3(OP_MakeRecord, r2, n_key + 2, r1);
            p.v.add_op4_int(OP_IdxInsert, i_parm, r1, r2, n_key + 2);
            p.release_temp_reg(r1);
            p.release_temp_range(r2, n_key + 2);
        }
        SRT_Discard => {}
        _ => {
            p.v.add_op2(OP_ResultRow, p_in.i_sdst, p_in.n_sdst);
        }
    }
    if sel.i_limit != 0 {
        p.v.add_op2(OP_DecrJumpZero, sel.i_limit, i_break);
    }
    p.resolve_label(i_continue);
    p.v.add_op1(OP_Return, reg_return);
    Ok(addr)
}

/// Split the compound chain ending at `sel` into the right group (from
/// `sel` down to the split point, which keeps no prior) and the left group
/// (returned): the `pSplit->pPrior = 0` of `multiSelectByMerge`.
/// `depth` is how many `p_prior` links separate `sel` from `pSplit`.
fn detach_prior_at(sel: &mut Select, depth: usize) -> Box<Select> {
    if depth == 0 {
        sel.p_prior.take().expect("compound")
    } else {
        detach_prior_at(sel.p_prior.as_deref_mut().expect("compound"), depth - 1)
    }
}

/// Undo [`detach_prior_at`].
fn reattach_prior_at(sel: &mut Select, depth: usize, prior: Box<Select>) {
    if depth == 0 {
        sel.p_prior = Some(prior);
    } else {
        reattach_prior_at(
            sel.p_prior.as_deref_mut().expect("compound"),
            depth - 1,
            prior,
        );
    }
}

/// `multiSelectByMerge`: code a compound SELECT with an ORDER BY as two
/// co-routines merged in order.
#[inline(never)]
fn multi_select_by_merge(p: &mut Parse, sel: &mut Select, p_dest: &mut SelectDest) -> Result<()> {
    let label_end = p.make_label();
    let label_cmpr = p.make_label();
    let op = sel.op;
    let mut n_order_by = sel.p_order_by.as_ref().map_or(0, |o| o.a.len());

    // For operators other than UNION ALL (anywhere to the left), make the
    // ORDER BY cover every result column.
    let needs_all = {
        let mut s: Option<&Select> = Some(sel);
        while let Some(x) = s {
            if x.op != TK_ALL {
                break;
            }
            s = x.p_prior.as_deref();
        }
        s.is_some_and(|x| x.p_prior.is_some())
    };
    if needs_all {
        let n_expr = sel.p_e_list.n_expr();
        let ob = sel.p_order_by.as_mut().expect("ORDER BY");
        for i in 1..=n_expr {
            if !ob.a.iter().any(|it| it.i_order_by_col as i32 == i) {
                ob.append(Expr::int(i));
                ob.a[n_order_by].i_order_by_col = i as u16;
                n_order_by += 1;
            }
        }
    }

    // The comparison permutation.
    let mut a_permute: Option<Vec<u32>> = None;
    {
        let ob = sel.p_order_by.as_ref().expect("ORDER BY");
        let mut perm = Vec::with_capacity(n_order_by + 1);
        perm.push(n_order_by as u32);
        let mut b_keep = false;
        for (i, it) in ob.a.iter().enumerate() {
            let v = it.i_order_by_col as u32 - 1;
            perm.push(v);
            if v != i as u32 {
                b_keep = true;
            }
        }
        if b_keep {
            a_permute = Some(perm);
        }
    }
    let key_merge = Rc::new(multi_select_by_merge_key_info(p, sel, 1)?);

    // Registers and KeyInfo for duplicate removal.
    let (reg_prev, key_dup) = if op == TK_ALL {
        (0, None)
    } else {
        let n_expr = sel.p_e_list.n_expr();
        let reg_prev = p.n_mem + 1;
        p.n_mem += n_expr + 1;
        p.v.add_op2(OP_Integer, 0, reg_prev);
        let mut kd = KeyInfo::alloc(n_expr as usize, 1);
        let ob = sel.p_order_by.as_ref().expect("ORDER BY");
        for (i, it) in ob.a.iter().enumerate() {
            kd.a_coll[it.i_order_by_col as usize - 1] = key_merge.a_coll[i].clone();
        }
        (reg_prev, Some(Rc::new(kd)))
    };

    // Separate the left and the right query.
    let mut n_select = 1;
    if op == TK_ALL || op == TK_UNION {
        let mut s: &Select = sel;
        while let Some(prior) = &s.p_prior {
            if s.op != op {
                break;
            }
            n_select += 1;
            s = prior;
        }
    }
    // depth of pSplit below `sel`.
    let split_depth = if n_select <= 3 {
        0
    } else {
        let mut d = 0;
        let mut i = 2;
        while i < n_select {
            d += 1;
            i += 2;
        }
        d
    };
    let mut prior = detach_prior_at(sel, split_depth);
    prior.p_order_by = sel.p_order_by.clone();
    {
        let mut ob = sel.p_order_by.take().expect("ORDER BY");
        sqlite3_resolve_order_group_by(p, &sel.p_e_list, &mut ob, "ORDER")?;
        sel.p_order_by = Some(ob);
        let mut ob = prior.p_order_by.take().expect("ORDER BY");
        sqlite3_resolve_order_group_by(p, &prior.p_e_list, &mut ob, "ORDER")?;
        prior.p_order_by = Some(ob);
    }

    // The limit registers.
    compute_limit_registers(p, sel, label_end)?;
    let (reg_limit_a, reg_limit_b) =
        if sel.i_limit != 0 && (op == TK_ALL || union_with_limit_one(sel)) {
            let a = p.alloc_mem();
            let b = p.alloc_mem();
            let src = if sel.i_offset != 0 {
                sel.i_offset + 1
            } else {
                sel.i_limit
            };
            p.v.add_op2(OP_Copy, src, a);
            p.v.add_op2(OP_Copy, a, b);
            (a, b)
        } else {
            (0, 0)
        };
    let saved_p_limit = sel.p_limit.take();

    let reg_addr_a = p.alloc_mem();
    let reg_addr_b = p.alloc_mem();
    let reg_out_a = p.alloc_mem();
    let reg_out_b = p.alloc_mem();
    let mut dest_a = sqlite3_select_dest_init(SRT_Coroutine, reg_addr_a);
    let mut dest_b = sqlite3_select_dest_init(SRT_Coroutine, reg_addr_b);
    crate::vm::planner::where_::sqlite3_vdbe_explain(
        p,
        1,
        format!("MERGE ({})", sqlite3_select_op_name(op)),
    );

    // Co-routine A: the left SELECT.
    let addr_select_a = p.v.current_addr() + 1;
    let addr1 = p.v.add_op3(OP_InitCoroutine, reg_addr_a, 0, addr_select_a);
    p.v.comment("SUBR: next-A");
    prior.i_limit = reg_limit_a;
    crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, "LEFT".into());
    sqlite3_select(p, &mut prior, &mut dest_a)?;
    p.end_coroutine(reg_addr_a);
    p.v.jump_here(addr1);

    // Co-routine B: the right SELECT.
    let addr_select_b = p.v.current_addr() + 1;
    let addr1 = p.v.add_op3(OP_InitCoroutine, reg_addr_b, 0, addr_select_b);
    p.v.comment("SUBR: next-B");
    let saved_limit = sel.i_limit;
    let saved_offset = sel.i_offset;
    sel.i_limit = reg_limit_b;
    sel.i_offset = 0;
    crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, "RIGHT".into());
    sqlite3_select(p, sel, &mut dest_b)?;
    sel.i_limit = saved_limit;
    sel.i_offset = saved_offset;
    p.end_coroutine(reg_addr_b);

    // outA / outB.
    p.v.noop_comment("SUBR: out-A");
    let addr_out_a = generate_output_subroutine(
        p,
        sel,
        &dest_a,
        p_dest,
        reg_out_a,
        reg_prev,
        key_dup.as_ref(),
        label_end,
    )?;
    let mut addr_out_b = 0;
    if op == TK_ALL || op == TK_UNION {
        p.v.noop_comment("SUBR: out-B");
        addr_out_b = generate_output_subroutine(
            p,
            sel,
            &dest_b,
            p_dest,
            reg_out_b,
            reg_prev,
            key_dup.as_ref(),
            label_end,
        )?;
    }

    // EofA.
    let (addr_eof_a, addr_eof_a_no_b);
    if op == TK_EXCEPT || op == TK_INTERSECT {
        addr_eof_a = label_end;
        addr_eof_a_no_b = label_end;
    } else {
        p.v.noop_comment("SUBR: eof-A");
        addr_eof_a = p.v.add_op2(OP_Gosub, reg_out_b, addr_out_b);
        p.v.comment("out-B");
        addr_eof_a_no_b = p.v.add_op2(OP_Yield, reg_addr_b, label_end);
        p.v.comment("next-B");
        p.v.goto(addr_eof_a);
        sel.n_select_row =
            crate::vm::planner::sqlite3_log_est_add(sel.n_select_row, prior.n_select_row);
    }

    // EofB.
    let addr_eof_b;
    if op == TK_INTERSECT {
        addr_eof_b = addr_eof_a;
        if sel.n_select_row > prior.n_select_row {
            sel.n_select_row = prior.n_select_row;
        }
    } else {
        p.v.noop_comment("SUBR: eof-B");
        addr_eof_b = p.v.add_op2(OP_Gosub, reg_out_a, addr_out_a);
        p.v.comment("out-A");
        p.v.add_op2(OP_Yield, reg_addr_a, label_end);
        p.v.comment("next-A");
        p.v.goto(addr_eof_b);
    }

    // A<B.
    let mut addr_alt_b = p.v.add_op2(OP_Gosub, reg_out_a, addr_out_a);
    p.v.comment("out-A");
    p.v.add_op2(OP_Yield, reg_addr_a, addr_eof_a);
    p.v.comment("next-A");
    p.v.goto(label_cmpr);

    // A==B.
    let addr_aeq_b = if op == TK_ALL {
        addr_alt_b
    } else if op == TK_INTERSECT {
        let a = addr_alt_b;
        addr_alt_b += 1;
        a
    } else {
        addr_alt_b + 1
    };

    // A>B.
    let mut addr_agt_b = p.v.current_addr();
    if op == TK_ALL || op == TK_UNION {
        p.v.add_op2(OP_Gosub, reg_out_b, addr_out_b);
        p.v.comment("out-B");
        p.v.add_op2(OP_Yield, reg_addr_b, addr_eof_b);
        p.v.comment("next-B");
        p.v.goto(label_cmpr);
    } else {
        addr_agt_b += 1;
    }

    // Initialization.
    p.v.jump_here(addr1);
    p.v.add_op2(OP_Yield, reg_addr_a, addr_eof_a_no_b);
    p.v.comment("next-A");
    p.v.add_op2(OP_Yield, reg_addr_b, addr_eof_b);
    p.v.comment("next-B");

    // The merge loop.
    if let Some(perm) = &a_permute {
        p.v.add_op4(OP_Permutation, 0, 0, 0, P4::IntArray(perm[1..].to_vec()));
    }
    p.resolve_label(label_cmpr);
    p.v.add_op4(
        OP_Compare,
        dest_a.i_sdst,
        dest_b.i_sdst,
        n_order_by as i32,
        P4::KeyInfo(key_merge),
    );
    if a_permute.is_some() {
        p.v.change_p5(OPFLAG_PERMUTE);
    }
    p.v.add_op3(OP_Jump, addr_alt_b, addr_aeq_b, addr_agt_b);
    p.resolve_label(label_end);

    // Reassemble the compound.
    prior.p_order_by = None;
    reattach_prior_at(sel, split_depth, prior);
    sel.p_limit = saved_p_limit;
    crate::vm::planner::where_::sqlite3_vdbe_explain_pop(p);
    Ok(())
}

/// `sqlite3Select` for a top-level SELECT statement (`SRT_Output`).
pub fn sqlite3_select_stmt(p: &mut Parse, s: &ast::Select) -> Result<()> {
    let mut sel = sqlite3_run_parser(p, |p| sqlite3_select_parse(p, s))?;
    if !super::auth::auth_select_before_prep(p)? {
        return Ok(());
    }
    sqlite3_select_prep_tree(p, &mut sel)?;
    let mut dest = sqlite3_select_dest_init(SRT_Output, 0);
    p.v.b_is_reader = true;
    sqlite3_select(p, &mut sel, &mut dest)
}

// ---------------------------------------------------------------------
// Subqueries area: recursive common table expressions.
// ---------------------------------------------------------------------

/// `generateWithRecursiveQuery`: code the recursive CTE body `sel` (a
/// compound whose right-hand arms read the CTE itself) with a queue table:
/// the setup arms fill the queue, then each row taken off it is output
/// and fed to the recursive arms through the pseudo-table `Current`.
#[inline(never)]
fn generate_with_recursive_query(
    p: &mut Parse,
    sel: &mut Select,
    p_dest: &mut SelectDest,
) -> Result<()> {
    if !sel.p_win.is_empty() {
        let msg = String::from("cannot use window functions in recursive queries");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    // Obtain authorization to do a recursive query.
    if !super::auth::auth_check(p, super::auth::action::RECURSIVE, None, None, None)? {
        return Ok(());
    }
    let n_col = sel.p_e_list.n_expr();
    let addr_break = p.make_label();
    sel.n_select_row = 320;
    compute_limit_registers(p, sel, addr_break)?;
    let p_limit = sel.p_limit.take();
    let reg_limit = sel.i_limit;
    let reg_offset = sel.i_offset;
    sel.i_limit = 0;
    sel.i_offset = 0;
    let p_order_by = sel.p_order_by.clone();

    // Locate the cursor number of the Current table.
    let i_current = sel
        .p_src
        .a
        .iter()
        .find(|it| it.is_recursive)
        .map_or(0, |it| it.i_cursor);

    let i_queue = p.n_tab;
    p.n_tab += 1;
    let mut i_distinct = 0;
    let e_dest = if sel.op == TK_UNION {
        i_distinct = p.n_tab;
        p.n_tab += 1;
        if p_order_by.is_some() {
            SRT_DistQueue
        } else {
            SRT_DistFifo
        }
    } else if p_order_by.is_some() {
        SRT_Queue
    } else {
        SRT_Fifo
    };
    let mut dest_queue = sqlite3_select_dest_init(e_dest, i_queue);

    let reg_current = p.alloc_mem();
    p.v.add_op3(OP_OpenPseudo, i_current, reg_current, n_col);
    if let Some(ob) = &p_order_by {
        let key_info = multi_select_by_merge_key_info(p, sel, 1)?;
        p.v.add_op4(
            OP_OpenEphemeral,
            i_queue,
            ob.n_expr() + 2,
            0,
            P4::KeyInfo(Rc::new(key_info)),
        );
        dest_queue.p_order_by = Some(ob.clone());
    } else {
        p.v.add_op2(OP_OpenEphemeral, i_queue, n_col);
    }
    p.v.comment("Queue table");
    if i_distinct != 0 {
        let mut key_info = KeyInfo::alloc(n_col as usize, 1);
        for (i, c) in key_info.a_coll.iter_mut().enumerate().take(n_col as usize) {
            *c = Some(multi_select_coll_seq(p, sel, i)?.unwrap_or_else(CollSeq::binary));
        }
        p.v.add_op4(
            OP_OpenEphemeral,
            i_distinct,
            n_col,
            0,
            P4::KeyInfo(Rc::new(key_info)),
        );
    }
    sel.p_order_by = None;

    let r = (|| -> Result<()> {
        // Find the left-most recursive arm (pFirstRec) and detach the
        // setup arms (pSetup) from it.
        let mut depth = 0usize;
        {
            let mut x: &mut Select = sel;
            loop {
                if x.sel_flags & SF_Aggregate != 0 {
                    let msg = "recursive aggregate queries not supported".to_string();
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
                x.op = TK_ALL;
                let prior = x.p_prior.as_deref_mut().expect("setup query");
                if prior.sel_flags & SF_Recursive == 0 {
                    break;
                }
                x = prior;
                depth += 1;
            }
        }
        let first_rec = nth_prior(sel, depth);
        let mut setup = first_rec.p_prior.take().expect("setup query");
        crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, "SETUP".into());
        let r = sqlite3_select(p, &mut setup, &mut dest_queue);
        if let Err(e) = r {
            nth_prior(sel, depth).p_prior = Some(setup);
            return Err(e);
        }
        // Find the next row in the Queue and output that row.
        let addr_top = p.v.add_op2(OP_Rewind, i_queue, addr_break);
        // Transfer the next row in Queue over to Current.
        p.v.add_op1(OP_Stale, i_current);
        if let Some(ob) = &p_order_by {
            p.v.add_op3(OP_Column, i_queue, ob.n_expr() + 1, reg_current);
        } else {
            p.v.add_op2(OP_RowData, i_queue, reg_current);
        }
        p.v.add_op1(OP_Delete, i_queue);
        // Output the single row in Current.
        let addr_cont = p.make_label();
        code_offset(p, reg_offset, addr_cont);
        let r = select_inner_loop(p, sel, i_current, None, None, p_dest, addr_cont, addr_break);
        if let Err(e) = r {
            nth_prior(sel, depth).p_prior = Some(setup);
            return Err(e);
        }
        if reg_limit != 0 {
            p.v.add_op2(OP_DecrJumpZero, reg_limit, addr_break);
        }
        p.resolve_label(addr_cont);
        // Execute the recursive SELECT taking the single row in Current as
        // the value for the recursive-table, and store the results in the
        // Queue.
        crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, "RECURSIVE STEP".into());
        let r = sqlite3_select(p, sel, &mut dest_queue);
        nth_prior(sel, depth).p_prior = Some(setup);
        r?;
        // Keep running the loop until the Queue is empty.
        p.v.goto(addr_top);
        p.resolve_label(addr_break);
        Ok(())
    })();
    sel.p_order_by = p_order_by;
    sel.p_limit = p_limit;
    r
}

/// The `n`-th prior arm of `sel` (`sel` itself for 0).
fn nth_prior(sel: &mut Select, n: usize) -> &mut Select {
    let mut x = sel;
    for _ in 0..n {
        x = x.p_prior.as_deref_mut().expect("prior arm");
    }
    x
}

/// `hasAnchor`: whether the compound `sel` has a non-recursive arm.
fn has_anchor(sel: &Select) -> bool {
    let mut x = Some(sel);
    while let Some(s) = x {
        if s.sel_flags & SF_Recursive == 0 {
            return true;
        }
        x = s.p_prior.as_deref();
    }
    false
}
