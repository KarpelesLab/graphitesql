//! Window functions (window.c): the `Window` object and its parse actions
//! (`sqlite3WindowAlloc`, `sqlite3WindowAssemble`, `sqlite3WindowAttach`).
//!
//! A `FILTER (WHERE …)` clause on an ordinary aggregate is represented, as
//! in SQLite, by a `Window` whose `eFrmType` is `TK_FILTER`: the aggregate
//! code (codegen::aggregate) reads `pFilter` from it.
//!
//! Window functions proper (`OVER (…)`) are resolved by
//! [`sqlite3_window_update`] / [`sqlite3_window_link`], then
//! [`sqlite3_window_rewrite`] moves the query into a FROM-clause subquery
//! and [`sqlite3_window_code_init`] / [`sqlite3_window_code_step`] generate
//! the partition-buffer code. A window lives inside the function call that
//! owns it (`Expr::y_win`); a SELECT's `pWin` list holds the identities
//! (`Window::i_win`) of the windows linked to it, and after the rewrite the
//! fully set-up windows themselves (`Select::p_win_obj`).
//!
//! Known difference: graphite's AST does not distinguish an explicit
//! `EXCLUDE NO OTHERS` (`TK_NO`) from no EXCLUDE clause, so such a frame
//! is coded as the latter (same results; SQLite's bytecode takes the
//! full-scan path).

use super::Parse;
use super::expr::sqlite3_expr_is_constant;
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::WhereInfo;
use crate::vm::schema::{
    CollSeq, FuncDef, KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, KeyInfo, OE_ABORT,
    SQLITE_AFF_NUMERIC, SQLITE_JUMPIFNULL, SQLITE_NULLEQ, Table,
};
use crate::vm::vdbe::{OPFLAG_SAVEPOSITION, P4};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

// Window-frame token codes (parse.h).
/// `TK_NO` (`EXCLUDE NO OTHERS`).
pub const TK_NO: u8 = 67;
/// `TK_ROWS`.
pub const TK_ROWS: u8 = 77;
/// `TK_CURRENT`.
pub const TK_CURRENT: u8 = 86;
/// `TK_FOLLOWING`.
pub const TK_FOLLOWING: u8 = 87;
/// `TK_PRECEDING`.
pub const TK_PRECEDING: u8 = 89;
/// `TK_RANGE`.
pub const TK_RANGE: u8 = 90;
/// `TK_UNBOUNDED`.
pub const TK_UNBOUNDED: u8 = 91;
/// `TK_GROUPS`.
pub const TK_GROUPS: u8 = 93;
/// `TK_TIES`.
pub const TK_TIES: u8 = 95;
/// `TK_GROUP`.
pub const TK_GROUP: u8 = 147;

/// `struct Window`.
#[derive(Debug, Clone, Default)]
pub struct Window {
    /// `zName`: name of the window (`OVER name`, `WINDOW name AS`).
    pub z_name: Option<String>,
    /// `zBase`: name of the base window for chaining.
    pub z_base: Option<String>,
    /// `pPartition`.
    pub p_partition: Option<ExprList>,
    /// `pOrderBy`.
    pub p_order_by: Option<ExprList>,
    /// `eFrmType`: `TK_RANGE`, `TK_GROUPS`, `TK_ROWS`, `TK_FILTER` or 0.
    pub e_frm_type: u8,
    /// `eStart`.
    pub e_start: u8,
    /// `eEnd`.
    pub e_end: u8,
    /// `bImplicitFrame`.
    pub b_implicit_frame: bool,
    /// `eExclude`: `TK_NO`, `TK_CURRENT`, `TK_TIES`, `TK_GROUP` or 0.
    pub e_exclude: u8,
    /// `pStart`.
    pub p_start: Option<Box<Expr>>,
    /// `pEnd`.
    pub p_end: Option<Box<Expr>>,
    /// `pFilter`.
    pub p_filter: Option<Box<Expr>>,
    // --- set by name resolution and sqlite3WindowRewrite ---
    /// The identity of this window in its SELECT's `pWin` list (the C
    /// object address): non-zero once `sqlite3WindowLink` linked it. A
    /// copy made by `sqlite3ExprDup` is a different window: see
    /// [`window_clear_ids`].
    pub i_win: u32,
    /// `pWFunc`: the window function.
    pub p_w_func: Option<alloc::rc::Rc<FuncDef>>,
    /// `pOwner->x.pList`: the arguments of the owning call (as rewritten).
    pub p_owner_args: Option<ExprList>,
    /// `iEphCsr`: partition buffer (+1, +2, +3 are its duplicates).
    pub i_eph_csr: i32,
    /// `regAccum`.
    pub reg_accum: i32,
    /// `regResult`.
    pub reg_result: i32,
    /// `csrApp`: auxiliary cursor.
    pub csr_app: i32,
    /// `regApp`: auxiliary registers.
    pub reg_app: i32,
    /// `regPart`: the PARTITION BY values of the current row.
    pub reg_part: i32,
    /// `nBufferCol`: number of result-set columns in the buffer.
    pub n_buffer_col: i32,
    /// `iArgCol`: offset of the first argument in the buffer.
    pub i_arg_col: i32,
    /// `regOne`: register holding the constant 1.
    pub reg_one: i32,
    /// `regStartRowid`.
    pub reg_start_rowid: i32,
    /// `regEndRowid`.
    pub reg_end_rowid: i32,
    /// `bExprArgs`: the arguments are evaluated in place (SQLITE_SUBTYPE).
    pub b_expr_args: bool,
}

/// `sqlite3WindowOffsetExpr`: a non-constant frame offset becomes NULL.
fn window_offset_expr(e: Option<Expr>) -> Option<Box<Expr>> {
    // sqlite3ExprIsConstant(0, pExpr): without a parse context (before name
    // resolution) a function call is never constant.
    fn has_function(e: &Expr) -> bool {
        e.op == TK_FUNCTION
            || e.p_left.as_deref().is_some_and(has_function)
            || e.p_right.as_deref().is_some_and(has_function)
            || e.x_list
                .as_ref()
                .is_some_and(|l| l.a.iter().any(|it| has_function(&it.p_expr)))
    }
    e.map(|e| {
        if !has_function(&e) && sqlite3_expr_is_constant(&e) {
            Box::new(e)
        } else {
            Box::new(Expr::leaf(TK_NULL))
        }
    })
}

/// `sqlite3WindowAlloc`.
fn sqlite3_window_alloc(
    e_type: u8,
    e_start: u8,
    p_start: Option<Expr>,
    e_end: u8,
    p_end: Option<Expr>,
    e_exclude: u8,
) -> Result<Window> {
    let (e_type, b_implicit_frame) = if e_type == 0 {
        (TK_RANGE, true)
    } else {
        (e_type, false)
    };
    if (e_start == TK_CURRENT && e_end == TK_PRECEDING)
        || (e_start == TK_FOLLOWING && (e_end == TK_PRECEDING || e_end == TK_CURRENT))
    {
        return Err(Error::Error("unsupported frame specification".into()));
    }
    Ok(Window {
        e_frm_type: e_type,
        e_start,
        e_end,
        e_exclude,
        b_implicit_frame,
        p_end: window_offset_expr(p_end),
        p_start: window_offset_expr(p_start),
        ..Window::default()
    })
}

/// A frame bound (`frame_bound_s` / `frame_bound_e`): its type and offset.
fn frame_bound(b: &ast::FrameBound, vars: &mut VarList) -> Result<(u8, Option<Expr>)> {
    Ok(match b {
        ast::FrameBound::UnboundedPreceding | ast::FrameBound::UnboundedFollowing => {
            (TK_UNBOUNDED, None)
        }
        ast::FrameBound::CurrentRow => (TK_CURRENT, None),
        ast::FrameBound::Preceding(e) => (TK_PRECEDING, Some(expr_from_ast(e, vars)?)),
        ast::FrameBound::Following(e) => (TK_FOLLOWING, Some(expr_from_ast(e, vars)?)),
    })
}

/// The `window` grammar rule: `[base] [PARTITION BY …] [ORDER BY …]
/// [frame]` (`sqlite3WindowAssemble` over `frame_opt`). Expressions are
/// built in source order so parameters number as in SQLite.
pub fn window_from_ast(spec: &ast::WindowSpec, vars: &mut VarList) -> Result<Window> {
    let mut part = None;
    if !spec.partition_by.is_empty() {
        let mut l = ExprList::default();
        for e in &spec.partition_by {
            l.append(expr_from_ast(e, vars)?);
        }
        part = Some(l);
    }
    let mut ob = None;
    if !spec.order_by.is_empty() {
        let mut l = ExprList::default();
        for t in &spec.order_by {
            l.a.push(sort_item_from_ast(t, vars)?);
        }
        ob = Some(l);
    }
    let mut w = match &spec.frame {
        None => sqlite3_window_alloc(0, TK_UNBOUNDED, None, TK_CURRENT, None, 0)?,
        Some(f) => {
            let e_type = match f.mode {
                ast::FrameMode::Rows => TK_ROWS,
                ast::FrameMode::Range => TK_RANGE,
                ast::FrameMode::Groups => TK_GROUPS,
            };
            let (s, ps) = frame_bound(&f.start, vars)?;
            let (e, pe) = frame_bound(&f.end, vars)?;
            // graphite's AST does not tell an explicit `EXCLUDE NO OTHERS`
            // (TK_NO) from no EXCLUDE clause (0).
            let x = match f.exclude {
                ast::FrameExclude::NoOthers => 0,
                ast::FrameExclude::CurrentRow => TK_CURRENT,
                ast::FrameExclude::Group => TK_GROUP,
                ast::FrameExclude::Ties => TK_TIES,
            };
            sqlite3_window_alloc(e_type, s, ps, e, pe, x)?
        }
    };
    w.p_partition = part;
    w.p_order_by = ob;
    w.z_base = spec.base_name.clone();
    Ok(w)
}

/// The `filter_over` grammar rule: a FILTER clause and/or an OVER clause.
pub fn filter_over_from_ast(
    filter: Option<&ast::Expr>,
    over: Option<&ast::WindowSpec>,
    vars: &mut VarList,
) -> Result<Window> {
    let f = match filter {
        Some(e) => Some(Box::new(expr_from_ast(e, vars)?)),
        None => None,
    };
    let mut w = match over {
        None => Window {
            e_frm_type: TK_FILTER,
            ..Window::default()
        },
        Some(spec) if !spec.base_parenthesized && spec.base_name.is_some() => {
            // `OVER name`: only the name.
            Window {
                z_name: spec.base_name.clone(),
                ..Window::default()
            }
        }
        Some(spec) => window_from_ast(spec, vars)?,
    };
    w.p_filter = f;
    Ok(w)
}

/// `sqlite3WindowAttach`.
pub fn sqlite3_window_attach(p: &mut Expr, win: Window) -> Result<()> {
    let is_filter = win.e_frm_type == TK_FILTER;
    p.y_win = Some(Box::new(win));
    p.flags |= EP_WinFunc;
    if p.has(EP_Distinct) && !is_filter {
        return Err(Error::Error(
            "DISTINCT is not supported for window functions".into(),
        ));
    }
    Ok(())
}

/// `IsWindowFunc(p)`: a window function proper (not a FILTER-only
/// aggregate).
pub fn is_window_func(e: &Expr) -> bool {
    e.has(EP_WinFunc) && e.y_win.as_ref().is_some_and(|w| w.e_frm_type != TK_FILTER)
}

/// `sqlite3ExprListCompare(pA, pB, -1)` of two optional lists.
fn list_compare(a: Option<&ExprList>, b: Option<&ExprList>) -> i32 {
    match (a, b) {
        (None, None) => 0,
        (Some(a), Some(b)) => {
            if a.a.len() != b.a.len() {
                return 1;
            }
            for (x, y) in a.a.iter().zip(&b.a) {
                if x.sort_flags != y.sort_flags
                    || super::expr::sqlite3_expr_compare(Some(&x.p_expr), Some(&y.p_expr), -1) != 0
                {
                    return 1;
                }
            }
            0
        }
        _ => 1,
    }
}

/// `sqlite3WindowCompare`: 0 if the two windows are identical (including
/// the FILTER when `b_filter`), non-zero otherwise.
pub fn sqlite3_window_compare(p1: &Window, p2: &Window, b_filter: bool) -> i32 {
    use super::expr::sqlite3_expr_compare;
    if p1.e_frm_type != p2.e_frm_type
        || p1.e_start != p2.e_start
        || p1.e_end != p2.e_end
        || p1.e_exclude != p2.e_exclude
        || sqlite3_expr_compare(p1.p_start.as_deref(), p2.p_start.as_deref(), -1) != 0
        || sqlite3_expr_compare(p1.p_end.as_deref(), p2.p_end.as_deref(), -1) != 0
    {
        return 1;
    }
    let res = list_compare(p1.p_partition.as_ref(), p2.p_partition.as_ref());
    if res != 0 {
        return res;
    }
    let res = list_compare(p1.p_order_by.as_ref(), p2.p_order_by.as_ref());
    if res != 0 {
        return res;
    }
    if b_filter {
        return sqlite3_expr_compare(p1.p_filter.as_deref(), p2.p_filter.as_deref(), -1);
    }
    0
}

// ---------------------------------------------------------------------
// Name resolution: sqlite3WindowUpdate, sqlite3WindowChain,
// sqlite3WindowLink.
// ---------------------------------------------------------------------

/// The `pWinSelect` of the name context being resolved: its WINDOW clause
/// and the windows linked to it so far.
#[derive(Debug, Default)]
pub struct WinSelectCtx {
    /// `pWinDefn`, most recent definition first (as the C list).
    pub defn: Vec<Window>,
    /// `pWin`: `(identity, window)` of the linked windows, head first.
    pub linked: Vec<(u32, Window)>,
    /// `SF_MultiPart` was set.
    pub multi_part: bool,
}

/// Names of the built-in window functions (window.c).
const ROW_NUMBER: &str = "row_number";
const DENSE_RANK: &str = "dense_rank";
const RANK: &str = "rank";
const PERCENT_RANK: &str = "percent_rank";
const CUME_DIST: &str = "cume_dist";
const NTILE: &str = "ntile";
const NTH_VALUE: &str = "nth_value";
const FIRST_VALUE: &str = "first_value";
const LEAD: &str = "lead";
const LAG: &str = "lag";

/// `pFunc->zName==xxxName`: the built-in window function `name`.
fn is_builtin(def: &FuncDef, name: &str) -> bool {
    def.func_flags & super::func::SQLITE_FUNC_WINDOW != 0 && def.name == name
}

/// `windowFind`.
fn window_find<'a>(list: &'a [Window], z_name: &str) -> core::result::Result<&'a Window, String> {
    list.iter()
        .find(|w| {
            w.z_name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(z_name))
        })
        .ok_or_else(|| alloc::format!("no such window: {z_name}"))
}

/// `sqlite3WindowChain`: apply the base window `w.z_base` (from `list`)
/// to `w`.
pub fn sqlite3_window_chain(w: &mut Window, list: &[Window]) -> core::result::Result<(), String> {
    let Some(base) = w.z_base.clone() else {
        return Ok(());
    };
    let exist = window_find(list, &base)?;
    let z_err = if w.p_partition.is_some() {
        Some("PARTITION clause")
    } else if exist.p_order_by.is_some() && w.p_order_by.is_some() {
        Some("ORDER BY clause")
    } else if !exist.b_implicit_frame {
        Some("frame specification")
    } else {
        None
    };
    if let Some(z) = z_err {
        return Err(alloc::format!("cannot override {z} of window: {base}"));
    }
    w.p_partition = exist.p_partition.clone();
    if exist.p_order_by.is_some() {
        w.p_order_by = exist.p_order_by.clone();
    }
    w.z_base = None;
    Ok(())
}

/// The WINDOW clause of a SELECT (`windowdefn_list`): each definition is
/// chained to the earlier ones. The result is in C list order (the last
/// definition first).
pub fn window_defn_from_ast(
    defs: &[(String, ast::WindowSpec)],
    vars: &mut VarList,
) -> Result<Vec<Window>> {
    let mut out: Vec<Window> = Vec::new();
    for (name, spec) in defs {
        let mut w = window_from_ast(spec, vars)?;
        w.z_name = Some(name.clone());
        sqlite3_window_chain(&mut w, &out).map_err(Error::Error)?;
        out.insert(0, w);
    }
    Ok(out)
}

/// `sqlite3WindowUpdate`: complete the window `w` of a call to `def` from
/// the named windows `list` and the built-in function's fixed frame.
pub fn sqlite3_window_update(
    list: &[Window],
    w: &mut Window,
    def: &Rc<FuncDef>,
) -> core::result::Result<(), String> {
    let mut err = None;
    if let Some(name) = w.z_name.clone()
        && w.e_frm_type == 0
    {
        let p = window_find(list, &name)?;
        w.p_partition = p.p_partition.clone();
        w.p_order_by = p.p_order_by.clone();
        w.p_start = p.p_start.clone();
        w.p_end = p.p_end.clone();
        w.e_start = p.e_start;
        w.e_end = p.e_end;
        w.e_frm_type = p.e_frm_type;
        w.e_exclude = p.e_exclude;
    } else if let Err(e) = sqlite3_window_chain(w, list) {
        err = Some(e);
    }
    if w.e_frm_type == TK_RANGE
        && (w.p_start.is_some() || w.p_end.is_some())
        && w.p_order_by.as_ref().is_none_or(|o| o.a.len() != 1)
    {
        err = Some(String::from(
            "RANGE with offset PRECEDING/FOLLOWING requires one ORDER BY expression",
        ));
    } else if def.func_flags & super::func::SQLITE_FUNC_WINDOW != 0 {
        if w.p_filter.is_some() {
            err = Some(String::from(
                "FILTER clause may only be used with aggregate window functions",
            ));
        } else {
            let up: [(&str, u8, u8, u8); 8] = [
                (ROW_NUMBER, TK_ROWS, TK_UNBOUNDED, TK_CURRENT),
                (DENSE_RANK, TK_RANGE, TK_UNBOUNDED, TK_CURRENT),
                (RANK, TK_RANGE, TK_UNBOUNDED, TK_CURRENT),
                (PERCENT_RANK, TK_GROUPS, TK_CURRENT, TK_UNBOUNDED),
                (CUME_DIST, TK_GROUPS, TK_FOLLOWING, TK_UNBOUNDED),
                (NTILE, TK_ROWS, TK_CURRENT, TK_UNBOUNDED),
                (LEAD, TK_ROWS, TK_UNBOUNDED, TK_UNBOUNDED),
                (LAG, TK_ROWS, TK_UNBOUNDED, TK_CURRENT),
            ];
            if let Some(&(_, t, s, e)) = up.iter().find(|u| u.0 == def.name) {
                w.p_start = None;
                w.p_end = None;
                w.e_frm_type = t;
                w.e_start = s;
                w.e_end = e;
                w.e_exclude = 0;
                if w.e_start == TK_FOLLOWING {
                    w.p_start = Some(Box::new(Expr::int(1)));
                }
            }
        }
    }
    w.p_w_func = Some(Rc::clone(def));
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// `sqlite3WindowLink`: link the window `w` (just resolved) into the
/// SELECT being resolved if it can share the scan of the windows already
/// there. Returns the identity given to `w` (0: not linked).
pub fn sqlite3_window_link(ctx: &mut WinSelectCtx, next_id: &mut u32, w: &Window) -> u32 {
    match ctx.linked.first() {
        Some((_, head)) if sqlite3_window_compare(head, w, false) != 0 => {
            if list_compare(w.p_partition.as_ref(), head.p_partition.as_ref()) != 0 {
                ctx.multi_part = true;
            }
            0
        }
        _ => {
            *next_id += 1;
            ctx.linked.insert(0, (*next_id, w.clone()));
            *next_id
        }
    }
}

/// Clear the identities of the windows in a copy of an expression
/// (`sqlite3ExprDup` makes new, unlinked, Window objects).
pub fn window_clear_ids(e: &mut Expr) {
    if let Some(w) = e.y_win.as_deref_mut() {
        w.i_win = 0;
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        window_clear_ids(l);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        window_clear_ids(r);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            window_clear_ids(&mut it.p_expr);
        }
    }
}

/// The window function (owner) of identity `id` in `e`, not descending
/// into subqueries.
fn find_owner_mut(e: &mut Expr, id: u32) -> Option<&mut Expr> {
    if e.op == TK_FUNCTION && e.has(EP_WinFunc) && e.y_win.as_ref().is_some_and(|w| w.i_win == id) {
        return Some(e);
    }
    if let Some(l) = e.p_left.as_deref_mut()
        && let Some(x) = find_owner_mut(l, id)
    {
        return Some(x);
    }
    if let Some(r) = e.p_right.as_deref_mut()
        && let Some(x) = find_owner_mut(r, id)
    {
        return Some(x);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            if let Some(x) = find_owner_mut(&mut it.p_expr, id) {
                return Some(x);
            }
        }
    }
    None
}

/// The owner of window `id` among the result set and ORDER BY of `sel`.
fn select_owner_mut(sel: &mut Select, id: u32) -> Option<&mut Expr> {
    for it in &mut sel.p_e_list.a {
        if let Some(x) = find_owner_mut(&mut it.p_expr, id) {
            return Some(x);
        }
    }
    if let Some(ob) = sel.p_order_by.as_mut() {
        for it in &mut ob.a {
            if let Some(x) = find_owner_mut(&mut it.p_expr, id) {
                return Some(x);
            }
        }
    }
    None
}

/// `p->pWin`: the head window of `sel` (still owned by its result set or
/// ORDER BY), if any.
pub fn select_head_window(sel: &mut Select) -> Option<Window> {
    if let Some(w) = sel.p_win_obj.first() {
        return Some(w.clone());
    }
    for id in sel.p_win.clone() {
        if let Some(o) = select_owner_mut(sel, id) {
            return o.y_win.as_deref().cloned();
        }
    }
    None
}

// ---------------------------------------------------------------------
// sqlite3WindowRewrite.
// ---------------------------------------------------------------------

/// The `struct WindowRewrite` of `selectWindowRewriteEList`.
struct WindowRewrite<'a> {
    /// The identities of the windows of the query (`p->pWin`).
    ids: &'a [u32],
    /// The cursors of the query's FROM clause (`p->pSrc`).
    cursors: &'a [i32],
    /// The partition buffer (`pWin->iEphCsr`).
    i_eph: i32,
}

/// `selectWindowRewriteExprCb` over `e` and its children (the
/// `sqlite3WalkExpr` of `selectWindowRewriteEList`). `depth` is the walker
/// depth: non-zero inside a scalar subquery (`p->pSubSelect`).
fn rewrite_walk(rw: &WindowRewrite, depth: i32, sub: &mut ExprList, e: &mut Expr) -> Result<()> {
    let mut is_col_like = match e.op {
        TK_FUNCTION => {
            if !e.has(EP_WinFunc) {
                false
            } else if e
                .y_win
                .as_ref()
                .is_some_and(|w| w.i_win != 0 && rw.ids.contains(&w.i_win))
            {
                return Ok(()); // WRC_Prune
            } else {
                true
            }
        }
        TK_IF_NULL_ROW | TK_AGG_FUNCTION | TK_COLUMN => true,
        _ => false,
    };
    if depth > 0 {
        // Within a scalar subquery: only the columns (and aggregates) of
        // the query being rewritten.
        is_col_like = match e.op {
            TK_AGG_FUNCTION => i32::from(e.op2) == depth,
            TK_COLUMN => rw.cursors.contains(&e.i_table),
            _ => false,
        };
    }
    if is_col_like {
        let i_col =
            match sub.a.iter().position(|it| {
                super::expr::sqlite3_expr_compare(Some(&it.p_expr), Some(e), -1) == 0
            }) {
                Some(i) => i,
                None => {
                    let mut dup = e.clone();
                    // A copy of a window function is a new (unlinked) window.
                    window_clear_ids(&mut dup);
                    if dup.op == TK_AGG_FUNCTION {
                        dup.op = TK_FUNCTION;
                    }
                    sub.append(dup);
                    sub.a.len() - 1
                }
            };
        let f = e.flags & (EP_Collate | EP_OuterON | EP_InnerON);
        let i_join = e.w_i_join;
        *e = Expr {
            op: TK_COLUMN,
            i_column: i_col as i16,
            i_table: rw.i_eph,
            flags: f,
            w_i_join: if f & (EP_OuterON | EP_InnerON) != 0 {
                i_join
            } else {
                0
            },
            ..Expr::default()
        };
        return Ok(());
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        rewrite_walk(rw, depth, sub, l)?;
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        rewrite_walk(rw, depth, sub, r)?;
    }
    if let Some(sel) = e.x_select.as_deref_mut() {
        // selectWindowRewriteSelectCb
        rewrite_select(rw, depth + 1, sub, sel)?;
    } else if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            rewrite_walk(rw, depth, sub, &mut it.p_expr)?;
        }
    }
    if e.has(EP_WinFunc)
        && let Some(w) = e.y_win.as_deref_mut()
    {
        // walkWindowList
        for l in [w.p_order_by.as_mut(), w.p_partition.as_mut()]
            .into_iter()
            .flatten()
        {
            for it in &mut l.a {
                rewrite_walk(rw, depth, sub, &mut it.p_expr)?;
            }
        }
        if let Some(x) = w.p_filter.as_deref_mut() {
            rewrite_walk(rw, depth, sub, x)?;
        }
    }
    Ok(())
}

/// Every expression of `sel` (`sqlite3WalkSelect`: the result set, WHERE,
/// GROUP BY, HAVING, ORDER BY, LIMIT, then the FROM-clause subqueries at
/// `depth + 1`, for each arm of a compound). Each earlier arm of a
/// compound is one level deeper than the arm after it: in C,
/// `selectWindowRewriteSelectCb` sees `pPrior` as a new subquery
/// (`pSubSelect` is the later arm) and walks it with `walkerDepth++`.
fn for_each_select_expr(
    sel: &mut Select,
    mut depth: i32,
    f: &mut dyn FnMut(&mut Expr, i32) -> Result<()>,
) -> Result<()> {
    let mut cur = Some(sel);
    let mut first = true;
    while let Some(s) = cur {
        if !first {
            depth += 1;
        }
        first = false;
        for it in &mut s.p_e_list.a {
            f(&mut it.p_expr, depth)?;
        }
        if let Some(w) = s.p_where.as_mut() {
            f(w, depth)?;
        }
        if let Some(gb) = s.p_group_by.as_mut() {
            for it in &mut gb.a {
                f(&mut it.p_expr, depth)?;
            }
        }
        if let Some(h) = s.p_having.as_mut() {
            f(h, depth)?;
        }
        if let Some(ob) = s.p_order_by.as_mut() {
            for it in &mut ob.a {
                f(&mut it.p_expr, depth)?;
            }
        }
        if let Some((l, o)) = s.p_limit.as_mut() {
            f(l, depth)?;
            if let Some(o) = o {
                f(o, depth)?;
            }
        }
        for it in &mut s.p_src.a {
            if let Some(ps) = it.p_select.as_deref_mut() {
                for_each_select_expr(ps, depth + 1, f)?;
            }
        }
        cur = s.p_prior.as_deref_mut();
    }
    Ok(())
}

/// The walk of a scalar subquery by `selectWindowRewriteSelectCb`.
fn rewrite_select(
    rw: &WindowRewrite,
    depth: i32,
    sub: &mut ExprList,
    sel: &mut Select,
) -> Result<()> {
    for_each_select_expr(sel, depth, &mut |e, d| rewrite_walk(rw, d, sub, e))
}

/// `selectWindowRewriteEList`.
fn rewrite_e_list(
    rw: &WindowRewrite,
    list: Option<&mut ExprList>,
    sub: &mut ExprList,
) -> Result<()> {
    if let Some(list) = list {
        for it in &mut list.a {
            rewrite_walk(rw, 0, sub, &mut it.p_expr)?;
        }
    }
    Ok(())
}

/// `sqlite3ExprSkipCollateAndLikely`, mutably.
pub(super) fn skip_collate_and_likely_mut(e: &mut Expr) -> &mut Expr {
    if e.has(EP_Skip | EP_Unlikely) {
        if e.has(EP_Unlikely) {
            if e.x_list.as_ref().is_some_and(|l| !l.a.is_empty()) {
                return skip_collate_and_likely_mut(
                    &mut e.x_list.as_mut().expect("list").a[0].p_expr,
                );
            }
        } else if e.op == TK_COLLATE && e.p_left.is_some() {
            return skip_collate_and_likely_mut(e.p_left.as_deref_mut().expect("left"));
        }
    }
    e
}

/// `exprListAppendList`.
fn expr_list_append_list(list: &mut ExprList, append: Option<&ExprList>, b_int_to_null: bool) {
    if let Some(app) = append {
        for it in &app.a {
            let mut dup = it.p_expr.clone();
            window_clear_ids(&mut dup);
            if b_int_to_null {
                let sub = skip_collate_and_likely_mut(&mut dup);
                if super::select::expr_is_integer(sub, false).is_some() {
                    sub.op = TK_NULL;
                    sub.flags &= !(EP_IntValue | EP_IsTrue | EP_IsFalse);
                    sub.u_token = None;
                }
            }
            list.append(dup);
            list.a.last_mut().expect("item").sort_flags = it.sort_flags;
        }
    }
}

/// Fill in `y_tab` of the columns of the rewritten query that read the
/// partition buffer `i_eph` (in C they point at the `Table` that
/// `sqlite3ResultSetOfSelect` later fills in).
fn set_eph_tab(e: &mut Expr, i_eph: i32, tab: &Rc<Table>) {
    if e.op == TK_COLUMN && e.i_table == i_eph && e.y_tab.is_none() {
        e.y_tab = Some(Rc::clone(tab));
    }
    if let Some(sel) = e.x_select.as_deref_mut() {
        let _ = for_each_select_expr(sel, 1, &mut |x, _| {
            set_eph_tab(x, i_eph, tab);
            Ok(())
        });
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        set_eph_tab(l, i_eph, tab);
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        set_eph_tab(r, i_eph, tab);
    }
    if let Some(list) = e.x_list.as_mut() {
        for it in &mut list.a {
            set_eph_tab(&mut it.p_expr, i_eph, tab);
        }
    }
    if let Some(w) = e.y_win.as_deref_mut() {
        for l in [w.p_order_by.as_mut(), w.p_partition.as_mut()]
            .into_iter()
            .flatten()
        {
            for it in &mut l.a {
                set_eph_tab(&mut it.p_expr, i_eph, tab);
            }
        }
    }
}

/// `disallowAggregatesInOrderByCb`: an aggregate in the ORDER BY of a
/// non-aggregate window query (also inside a subquery of that ORDER BY,
/// when it aggregates over this query: `op2` is the walker depth).
fn disallow_aggregates(e: &Expr, depth: u8, err: &mut Option<String>) {
    if e.op == TK_AGG_FUNCTION && e.p_agg_info == 0 && e.op2 == depth && err.is_none() {
        *err = Some(alloc::format!(
            "misuse of aggregate: {}()",
            e.u_token.as_deref().unwrap_or("")
        ));
    }
    if let Some(l) = e.p_left.as_deref() {
        disallow_aggregates(l, depth, err);
    }
    if let Some(r) = e.p_right.as_deref() {
        disallow_aggregates(r, depth, err);
    }
    if let Some(list) = e.x_list.as_ref() {
        disallow_aggregates_list(list, depth, err);
    }
    if let Some(sel) = e.x_select.as_deref() {
        disallow_aggregates_select(sel, depth + 1, err);
    }
    if e.has(EP_WinFunc)
        && let Some(w) = e.y_win.as_deref()
    {
        for l in [w.p_partition.as_ref(), w.p_order_by.as_ref()]
            .into_iter()
            .flatten()
        {
            disallow_aggregates_list(l, depth, err);
        }
        for x in [
            w.p_filter.as_deref(),
            w.p_start.as_deref(),
            w.p_end.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            disallow_aggregates(x, depth, err);
        }
    }
}

fn disallow_aggregates_list(list: &ExprList, depth: u8, err: &mut Option<String>) {
    for it in &list.a {
        disallow_aggregates(&it.p_expr, depth, err);
    }
}

/// `sqlite3WalkSelect` with `sqlite3WalkerDepthIncrease` (the caller
/// passes the increased depth).
fn disallow_aggregates_select(sel: &Select, depth: u8, err: &mut Option<String>) {
    let mut arm = Some(sel);
    while let Some(s) = arm {
        disallow_aggregates_list(&s.p_e_list, depth, err);
        for x in [s.p_where.as_ref(), s.p_having.as_ref()]
            .into_iter()
            .flatten()
        {
            disallow_aggregates(x, depth, err);
        }
        for l in [s.p_group_by.as_ref(), s.p_order_by.as_ref()]
            .into_iter()
            .flatten()
        {
            disallow_aggregates_list(l, depth, err);
        }
        if let Some((a, b)) = &s.p_limit {
            disallow_aggregates(a, depth, err);
            if let Some(b) = b {
                disallow_aggregates(b, depth, err);
            }
        }
        for it in &s.p_src.a {
            if let Some(sub) = it.p_select.as_deref() {
                disallow_aggregates_select(sub, depth + 1, err);
            }
            if let Some(args) = &it.func_args {
                disallow_aggregates_list(args, depth, err);
            }
        }
        arm = s.p_prior.as_deref();
    }
}

/// `sqlite3WindowRewrite`: move the FROM, WHERE, GROUP BY and HAVING of a
/// query with window functions into a subquery that delivers the rows in
/// PARTITION BY / ORDER BY order, whose result set holds every value the
/// window functions and the outer query need.
#[inline(never)]
pub fn sqlite3_window_rewrite(p: &mut Parse, sel: &mut Select) -> Result<()> {
    if sel.p_win.is_empty() || sel.p_prior.is_some() || sel.sel_flags & SF_WinRewrite != 0 {
        return Ok(());
    }
    // The windows still owned by the query (sqlite3WindowUnlinkFromSelect
    // dropped those of an omitted or replaced ORDER BY term).
    let mut wins: Vec<Window> = Vec::new();
    for id in sel.p_win.clone() {
        if let Some(o) = select_owner_mut(sel, id) {
            let mut w = o.y_win.as_deref().cloned().expect("window");
            w.p_owner_args = o.x_list.clone();
            wins.push(w);
        }
    }
    sel.p_win = wins.iter().map(|w| w.i_win).collect();
    if wins.is_empty() {
        return Ok(());
    }
    let ids = sel.p_win.clone();
    let cursors: Vec<i32> = sel.p_src.a.iter().map(|it| it.i_cursor).collect();
    if sel.sel_flags & SF_Aggregate == 0 {
        let mut err = None;
        if let Some(ob) = &sel.p_order_by {
            disallow_aggregates_list(ob, 0, &mut err);
        }
        if let Some(msg) = err {
            // sqlite3ErrorMsg with `%s`: no error offset.
            p.z_err_msg = Some(msg.clone());
            p.err_offset = super::resolve::ErrOffset::None;
            return Err(Error::Error(msg));
        }
    }
    let src = core::mem::take(&mut sel.p_src);
    let p_where = sel.p_where.take();
    let p_group_by = sel.p_group_by.take();
    let p_having = sel.p_having.take();
    let sel_flags = sel.sel_flags;
    sel.sel_flags &= !SF_Aggregate;
    sel.sel_flags |= SF_WinRewrite;

    // The ORDER BY of the subquery: the PARTITION BY then ORDER BY of the
    // window. Drop the ORDER BY of the query if this makes it redundant.
    let mut p_sort = ExprList::default();
    expr_list_append_list(&mut p_sort, wins[0].p_partition.as_ref(), true);
    expr_list_append_list(&mut p_sort, wins[0].p_order_by.as_ref(), true);
    if let Some(ob) = &sel.p_order_by
        && !p_sort.a.is_empty()
        && ob.a.len() <= p_sort.a.len()
    {
        let prefix = ExprList {
            a: p_sort.a[..ob.a.len()].to_vec(),
        };
        if super::select::expr_list_compare(&prefix, ob) == 0 {
            sel.p_order_by = None;
        }
    }

    let i_eph = p.n_tab;
    p.n_tab += 4;
    let rw = WindowRewrite {
        ids: &ids,
        cursors: &cursors,
        i_eph,
    };
    let mut sublist = ExprList::default();
    rewrite_e_list(&rw, Some(&mut sel.p_e_list), &mut sublist)?;
    rewrite_e_list(&rw, sel.p_order_by.as_mut(), &mut sublist)?;
    let n_buffer_col = sublist.a.len() as i32;
    expr_list_append_list(&mut sublist, wins[0].p_partition.as_ref(), false);
    expr_list_append_list(&mut sublist, wins[0].p_order_by.as_ref(), false);

    for w in wins.iter_mut() {
        let def = w.p_w_func.clone().expect("window function");
        if def.func_flags & super::func::SQLITE_SUBTYPE != 0 {
            // The arguments are evaluated in place, from the buffer.
            let owner = select_owner_mut(sel, w.i_win).expect("owner");
            rewrite_e_list(&rw, owner.x_list.as_mut(), &mut sublist)?;
            w.p_owner_args = owner.x_list.clone();
            w.i_arg_col = sublist.a.len() as i32;
            w.b_expr_args = true;
        } else {
            w.i_arg_col = sublist.a.len() as i32;
            expr_list_append_list(&mut sublist, w.p_owner_args.as_ref(), false);
        }
        if let Some(f) = &w.p_filter {
            let mut dup = (**f).clone();
            window_clear_ids(&mut dup);
            sublist.append(dup);
        }
        w.reg_accum = p.alloc_mem();
        w.reg_result = p.alloc_mem();
        p.v.add_op2(OP_Null, 0, w.reg_accum);
    }
    wins[0].i_eph_csr = i_eph;
    wins[0].n_buffer_col = n_buffer_col;
    if sublist.a.is_empty() {
        sublist.append(Expr::int(0));
    }
    // Tell the owners where their results are.
    for w in &wins {
        if let Some(o) = select_owner_mut(sel, w.i_win)
            && let Some(ow) = o.y_win.as_deref_mut()
        {
            ow.reg_accum = w.reg_accum;
            ow.reg_result = w.reg_result;
            ow.i_arg_col = w.i_arg_col;
            ow.b_expr_args = w.b_expr_args;
        }
    }

    // pSub = sqlite3SelectNew(pParse, pSublist, pSrc, pWhere, pGroupBy,
    // pHaving, pSort, 0, 0)
    let mut sub = Select {
        op: TK_SELECT,
        p_e_list: sublist,
        p_src: src,
        p_where,
        p_group_by,
        p_having,
        p_order_by: if p_sort.a.is_empty() {
            None
        } else {
            Some(p_sort)
        },
        ..Select::default()
    };
    sub.sel_id = super::subquery::next_sel_id(p);
    let mut item = SrcItem {
        i_cursor: -1,
        is_correlated: true,
        ..SrcItem::default()
    };
    sub.sel_flags |= SF_Expanded | SF_OrderByReqd;
    // sqlite3ResultSetOfSelect(pParse, pSub, SQLITE_AFF_NONE): prepares
    // (resolves) the subquery again, which links its window functions.
    super::select::sqlite3_resolve_select_names(p, &mut sub)?;
    let cols = super::subquery::sqlite3_columns_from_expr_list(&sub.p_e_list);
    let mut tab = super::subquery::ephemeral_table(String::new(), cols, 0);
    super::subquery::sqlite3_subquery_column_types(
        p,
        &mut tab,
        &sub,
        crate::vm::schema::SQLITE_AFF_NONE,
    )?;
    tab.tab_flags |= super::subquery::TF_Ephemeral;
    tab.i_db = -32768;
    sub.sel_flags |= sel_flags & SF_Aggregate;
    let tab = Rc::new(tab);
    item.p_tab = Some(Rc::clone(&tab));
    item.p_select = Some(Box::new(sub));
    sel.p_src = SrcList {
        a: alloc::vec![item],
    };
    super::subquery::src_list_assign_cursors(p, &mut sel.p_src);
    for it in &mut sel.p_e_list.a {
        set_eph_tab(&mut it.p_expr, i_eph, &tab);
    }
    if let Some(ob) = sel.p_order_by.as_mut() {
        for it in &mut ob.a {
            set_eph_tab(&mut it.p_expr, i_eph, &tab);
        }
    }
    for w in wins.iter_mut() {
        if w.b_expr_args
            && let Some(args) = w.p_owner_args.as_mut()
        {
            for it in &mut args.a {
                set_eph_tab(&mut it.p_expr, i_eph, &tab);
            }
        }
    }
    sel.p_win_obj = wins;
    Ok(())
}

// ---------------------------------------------------------------------
// Code generation: sqlite3WindowCodeInit, sqlite3WindowCodeStep.
// ---------------------------------------------------------------------

/// The window function of `w`.
fn wfunc(w: &Window) -> &Rc<FuncDef> {
    w.p_w_func.as_ref().expect("resolved window function")
}

/// `windowArgCount`.
fn window_arg_count(w: &Window) -> i32 {
    w.p_owner_args.as_ref().map_or(0, |l| l.a.len() as i32)
}

/// `sqlite3KeyInfoFromExprList(pParse, list, 0, 0)`.
fn key_info(p: &mut Parse, list: &ExprList) -> Result<Rc<KeyInfo>> {
    Ok(Rc::new(super::select::sqlite3_key_info_from_expr_list(
        p, list, 0, 0,
    )?))
}

/// `sqlite3ExprNNCollSeq`.
fn expr_nn_coll_seq(p: &Parse, e: &Expr) -> Result<CollSeq> {
    Ok(super::expr::sqlite3_expr_coll_seq(p, e)?.unwrap_or_else(CollSeq::binary))
}

/// Whether `f` is an aggregate registered on the connection
/// (`Connection::register_aggregate_function`).
pub fn is_app_aggregate(f: &FuncDef) -> bool {
    f.x_finalize
        && f.vtab_func.is_none()
        && super::func::sqlite3_find_function(&f.name, -2).is_none()
}

/// `sqlite3WindowCodeInit`: open the partition buffer (and its
/// duplicates) and the auxiliary cursors and registers of the windows of
/// the rewritten query `sel` (before `sqlite3WhereBegin`).
pub fn sqlite3_window_code_init(p: &mut Parse, sel: &mut Select) -> Result<()> {
    let n_eph_expr = sel.p_src.a[0]
        .p_select
        .as_ref()
        .expect("window subquery")
        .p_e_list
        .n_expr();
    let wins = &mut sel.p_win_obj;
    let i_eph = wins[0].i_eph_csr;
    p.v.add_op2(OP_OpenEphemeral, i_eph, n_eph_expr);
    p.v.add_op2(OP_OpenDup, i_eph + 1, i_eph);
    p.v.add_op2(OP_OpenDup, i_eph + 2, i_eph);
    p.v.add_op2(OP_OpenDup, i_eph + 3, i_eph);

    if let Some(part) = &wins[0].p_partition {
        let n_expr = part.n_expr();
        wins[0].reg_part = p.n_mem + 1;
        p.n_mem += n_expr;
        p.v.add_op3(OP_Null, 0, wins[0].reg_part, wins[0].reg_part + n_expr - 1);
    }
    wins[0].reg_one = p.alloc_mem();
    p.v.add_op2(OP_Integer, 1, wins[0].reg_one);

    // An aggregate registered on the connection has no xInverse / xValue:
    // the frame of every row is recomputed with a fresh accumulator, the
    // full-scan path SQLite takes for `EXCLUDE NO OTHERS` (and with the
    // window-function optimization disabled, `eExclude = TK_NO`).
    if wins[0].e_exclude == 0
        && wins
            .iter()
            .any(|w| w.p_w_func.as_deref().is_some_and(is_app_aggregate))
    {
        wins[0].e_exclude = TK_NO;
    }
    if wins[0].e_exclude != 0 {
        wins[0].reg_start_rowid = p.alloc_mem();
        wins[0].reg_end_rowid = p.alloc_mem();
        wins[0].csr_app = p.n_tab;
        p.n_tab += 1;
        p.v.add_op2(OP_Integer, 1, wins[0].reg_start_rowid);
        p.v.add_op2(OP_Integer, 0, wins[0].reg_end_rowid);
        p.v.add_op2(OP_OpenDup, wins[0].csr_app, i_eph);
        return Ok(());
    }

    for w in wins.iter_mut() {
        let f = Rc::clone(wfunc(w));
        if f.func_flags & super::func::SQLITE_FUNC_MINMAX != 0 && w.e_start != TK_UNBOUNDED {
            // The inline min() / max(): an ordered index of the frame's
            // values and 3 registers (value, sequence, record).
            let list = w.p_owner_args.clone().unwrap_or_default();
            let mut ki = super::select::sqlite3_key_info_from_expr_list(p, &list, 0, 0)?;
            w.csr_app = p.n_tab;
            p.n_tab += 1;
            w.reg_app = p.n_mem + 1;
            p.n_mem += 3;
            if f.name.as_bytes().get(1) == Some(&b'i') && !ki.a_sort_flags.is_empty() {
                ki.a_sort_flags[0] = KEYINFO_ORDER_DESC;
            }
            p.v.add_op2(OP_OpenEphemeral, w.csr_app, 2);
            p.v.append_p4(P4::KeyInfo(Rc::new(ki)));
            p.v.add_op2(OP_Integer, 0, w.reg_app + 1);
        } else if is_builtin(&f, NTH_VALUE) || is_builtin(&f, FIRST_VALUE) {
            // The start and end index of the current frame.
            w.reg_app = p.n_mem + 1;
            w.csr_app = p.n_tab;
            p.n_tab += 1;
            p.n_mem += 2;
            p.v.add_op2(OP_OpenDup, w.csr_app, i_eph);
        } else if is_builtin(&f, LEAD) || is_builtin(&f, LAG) {
            w.csr_app = p.n_tab;
            p.n_tab += 1;
            p.v.add_op2(OP_OpenDup, w.csr_app, i_eph);
        }
    }
    Ok(())
}

const WINDOW_STARTING_NUM: usize = 3;

/// `windowCheckValue`: the frame offset (or nth_value() argument) in `reg`
/// must be a non-negative integer (positive for `e_cond == 2`), or a
/// non-negative number for RANGE frames.
fn window_check_value(p: &mut Parse, reg: i32, e_cond: usize) {
    const AZ_ERR: [&str; 5] = [
        "frame starting offset must be a non-negative integer",
        "frame ending offset must be a non-negative integer",
        "second argument to nth_value must be a positive integer",
        "frame starting offset must be a non-negative number",
        "frame ending offset must be a non-negative number",
    ];
    const A_OP: [u8; 5] = [OP_Ge, OP_Ge, OP_Gt, OP_Ge, OP_Ge];
    let reg_zero = p.get_temp_reg();
    p.v.add_op2(OP_Integer, 0, reg_zero);
    if e_cond >= WINDOW_STARTING_NUM {
        let reg_string = p.get_temp_reg();
        p.v.add_op4(OP_String8, 0, reg_string, 0, P4::Static(""));
        let a = p.v.current_addr() + 2;
        p.v.add_op3(OP_Ge, reg_string, a, reg);
        p.v.change_p5(u16::from(SQLITE_AFF_NUMERIC | SQLITE_JUMPIFNULL));
    } else {
        let a = p.v.current_addr() + 2;
        p.v.add_op2(OP_MustBeInt, reg, a);
    }
    let a = p.v.current_addr() + 2;
    p.v.add_op3(A_OP[e_cond], reg_zero, a, reg);
    p.v.change_p5(u16::from(SQLITE_AFF_NUMERIC));
    p.may_abort();
    p.v.add_op2(OP_Halt, 1 /* SQLITE_ERROR */, i32::from(OE_ABORT));
    p.v.append_p4(P4::Static(AZ_ERR[e_cond]));
    p.release_temp_reg(reg_zero);
}

/// A cursor on the partition buffer and its peer-value registers
/// (`WindowCsrAndReg`).
#[derive(Clone, Copy, Default)]
struct CsrAndReg {
    csr: i32,
    reg: i32,
}

/// `struct WindowCodeArg`.
struct WindowCodeArg<'a> {
    wins: &'a [Window],
    addr_gosub: i32,
    reg_gosub: i32,
    reg_arg: i32,
    e_delete: i32,
    reg_rowid: i32,
    reg_skip_step: i32,
    reg_skip_inv: i32,
    start: CsrAndReg,
    current: CsrAndReg,
    end: CsrAndReg,
}

impl WindowCodeArg<'_> {
    /// `pMWin`.
    fn m(&self) -> &Window {
        &self.wins[0]
    }
}

/// `windowReadPeerValues`.
fn window_read_peer_values(p: &mut Parse, s: &WindowCodeArg, csr: i32, reg: i32) {
    let m = s.m();
    if let Some(ob) = &m.p_order_by {
        let off = m.n_buffer_col + m.p_partition.as_ref().map_or(0, |l| l.n_expr());
        for i in 0..ob.n_expr() {
            p.v.add_op3(OP_Column, csr, off + i, reg + i);
        }
    }
}

/// `windowAggStep`: xStep (or xInverse) of every window function, with
/// the arguments read from `csr` into the registers at `reg`.
fn window_agg_step(
    p: &mut Parse,
    s: &WindowCodeArg,
    csr: i32,
    b_inverse: bool,
    reg: i32,
) -> Result<()> {
    let m = s.m();
    for w in s.wins {
        let f = Rc::clone(wfunc(w));
        let mut n_arg = if w.b_expr_args {
            0
        } else {
            window_arg_count(w)
        };
        let mut addr_if = 0;
        for i in 0..n_arg {
            if i != 1 || !is_builtin(&f, NTH_VALUE) {
                p.v.add_op3(OP_Column, csr, w.i_arg_col + i, reg + i);
            } else {
                p.v.add_op3(OP_Column, m.i_eph_csr, w.i_arg_col + i, reg + i);
            }
        }
        let mut reg_arg = reg;
        if w.p_filter.is_some() {
            let reg_tmp = p.get_temp_reg();
            p.v.add_op3(OP_Column, csr, w.i_arg_col + n_arg, reg_tmp);
            addr_if = p.v.add_op3(OP_IfNot, reg_tmp, 0, 1);
            p.release_temp_reg(reg_tmp);
        }
        if m.reg_start_rowid == 0
            && f.func_flags & super::func::SQLITE_FUNC_MINMAX != 0
            && w.e_start != TK_UNBOUNDED
        {
            let addr_is_null = p.v.add_op1(OP_IsNull, reg_arg);
            if !b_inverse {
                p.v.add_op2(OP_AddImm, w.reg_app + 1, 1);
                p.v.add_op2(OP_SCopy, reg_arg, w.reg_app);
                p.v.add_op3(OP_MakeRecord, w.reg_app, 2, w.reg_app + 2);
                p.v.add_op2(OP_IdxInsert, w.csr_app, w.reg_app + 2);
            } else {
                p.v.add_op4_int(OP_SeekGE, w.csr_app, 0, reg_arg, 1);
                p.v.add_op1(OP_Delete, w.csr_app);
                let a = p.v.current_addr() - 2;
                p.v.jump_here(a);
            }
            p.v.jump_here(addr_is_null);
        } else if w.reg_app != 0 {
            p.v.add_op2(OP_AddImm, w.reg_app + 1 - i32::from(b_inverse), 1);
        } else if !is_builtin(&f, LEAD) && !is_builtin(&f, LAG) {
            // (xSFunc != noopStepFunc)
            if w.b_expr_args {
                let args = w.p_owner_args.clone().unwrap_or_default();
                let mut i_op = p.v.current_addr();
                n_arg = args.n_expr();
                reg_arg = p.get_temp_range(n_arg);
                super::expr::sqlite3_expr_code_expr_list(p, &args, reg_arg, 0, 0)?;
                let i_end = p.v.current_addr();
                while i_op < i_end {
                    let op = p.v.get_op(i_op);
                    if op.opcode == OP_Column && op.p1 == m.i_eph_csr {
                        op.p1 = csr;
                    }
                    i_op += 1;
                }
            }
            if f.func_flags & super::func::SQLITE_FUNC_NEEDCOLL != 0 {
                let args = w.p_owner_args.as_ref().expect("NEEDCOLL arguments");
                let c = expr_nn_coll_seq(p, &args.a[0].p_expr)?;
                p.v.add_op4(OP_CollSeq, 0, 0, 0, P4::CollSeq(c));
            }
            p.may_abort();
            let i_skip = if b_inverse {
                s.reg_skip_inv
            } else {
                s.reg_skip_step
            };
            let addr_skip = if i_skip != 0 {
                p.v.add_op3(OP_IfPos, i_skip, 0, 1)
            } else {
                0
            };
            p.v.add_op3(
                if b_inverse { OP_AggInverse } else { OP_AggStep },
                i32::from(b_inverse),
                reg_arg,
                w.reg_accum,
            );
            p.v.append_p4(P4::FuncDef(Rc::clone(&f)));
            p.v.change_p5(n_arg as u16);
            if addr_skip != 0 {
                p.v.jump_here(addr_skip);
            }
            if w.b_expr_args {
                p.release_temp_range(reg_arg, n_arg);
            }
        }
        if addr_if != 0 {
            p.v.jump_here(addr_if);
        }
    }
    Ok(())
}

const WINDOW_RETURN_ROW: i32 = 1;
const WINDOW_AGGINVERSE: i32 = 2;
const WINDOW_AGGSTEP: i32 = 3;

/// `windowAggFinal`: xValue (or xFinalize when `b_fin`) of every window
/// function into its result register.
fn window_agg_final(p: &mut Parse, s: &WindowCodeArg, b_fin: bool) {
    let m = s.m();
    for w in s.wins {
        let f = Rc::clone(wfunc(w));
        if m.reg_start_rowid == 0
            && f.func_flags & super::func::SQLITE_FUNC_MINMAX != 0
            && w.e_start != TK_UNBOUNDED
        {
            p.v.add_op2(OP_Null, 0, w.reg_result);
            p.v.add_op1(OP_Last, w.csr_app);
            p.v.add_op3(OP_Column, w.csr_app, 0, w.reg_result);
            let a = p.v.current_addr() - 2;
            p.v.jump_here(a);
        } else if w.reg_app != 0 {
        } else {
            let n_arg = window_arg_count(w);
            p.may_abort();
            if b_fin {
                p.v.add_op2(OP_AggFinal, w.reg_accum, n_arg);
                p.v.append_p4(P4::FuncDef(Rc::clone(&f)));
                p.v.add_op2(OP_Copy, w.reg_accum, w.reg_result);
                p.v.add_op2(OP_Null, 0, w.reg_accum);
            } else {
                p.v.add_op3(OP_AggValue, w.reg_accum, n_arg, w.reg_result);
                p.v.append_p4(P4::FuncDef(Rc::clone(&f)));
            }
        }
    }
}

/// `windowFullScan`: the window function values of the current row by a
/// full scan of its frame (EXCLUDE frames).
fn window_full_scan(p: &mut Parse, s: &WindowCodeArg) -> Result<()> {
    let m = s.m();
    let csr = m.csr_app;
    let n_peer = m.p_order_by.as_ref().map_or(0, |l| l.n_expr());
    let lbl_next = p.make_label();
    let lbl_brk = p.make_label();
    let reg_c_rowid = p.get_temp_reg();
    let reg_rowid = p.get_temp_reg();
    let (mut reg_c_peer, mut reg_peer) = (0, 0);
    if n_peer != 0 {
        reg_c_peer = p.get_temp_range(n_peer);
        reg_peer = p.get_temp_range(n_peer);
    }
    p.v.add_op2(OP_Rowid, m.i_eph_csr, reg_c_rowid);
    window_read_peer_values(p, s, m.i_eph_csr, reg_c_peer);
    for w in s.wins {
        p.v.add_op2(OP_Null, 0, w.reg_accum);
    }
    p.v.add_op3(OP_SeekGE, csr, lbl_brk, m.reg_start_rowid);
    let addr_next = p.v.current_addr();
    p.v.add_op2(OP_Rowid, csr, reg_rowid);
    p.v.add_op3(OP_Gt, m.reg_end_rowid, lbl_brk, reg_rowid);
    if m.e_exclude == TK_CURRENT {
        p.v.add_op3(OP_Eq, reg_c_rowid, lbl_next, reg_rowid);
    } else if m.e_exclude != TK_NO {
        let mut addr_eq = 0;
        let ki = match &m.p_order_by {
            Some(ob) => Some(key_info(p, ob)?),
            None => None,
        };
        if m.e_exclude == TK_TIES {
            addr_eq = p.v.add_op3(OP_Eq, reg_c_rowid, 0, reg_rowid);
        }
        if let Some(ki) = ki {
            window_read_peer_values(p, s, csr, reg_peer);
            p.v.add_op3(OP_Compare, reg_peer, reg_c_peer, n_peer);
            p.v.append_p4(P4::KeyInfo(ki));
            let addr = p.v.current_addr() + 1;
            p.v.add_op3(OP_Jump, addr, lbl_next, addr);
        } else {
            p.v.add_op2(OP_Goto, 0, lbl_next);
        }
        if addr_eq != 0 {
            p.v.jump_here(addr_eq);
        }
    }
    window_agg_step(p, s, csr, false, s.reg_arg)?;
    p.resolve_label(lbl_next);
    p.v.add_op2(OP_Next, csr, addr_next);
    p.v.jump_here(addr_next - 1);
    p.v.jump_here(addr_next + 1);
    p.release_temp_reg(reg_rowid);
    p.release_temp_reg(reg_c_rowid);
    if n_peer != 0 {
        p.release_temp_range(reg_peer, n_peer);
        p.release_temp_range(reg_c_peer, n_peer);
    }
    window_agg_final(p, s, true);
    Ok(())
}

/// `windowReturnOneRow`: call the inner-loop subroutine for the current
/// row of the buffer, after computing the per-row built-ins
/// (nth_value, first_value, lead, lag).
fn window_return_one_row(p: &mut Parse, s: &WindowCodeArg) -> Result<()> {
    let m = s.m();
    if m.reg_start_rowid != 0 {
        window_full_scan(p, s)?;
    } else {
        for w in s.wins {
            let f = Rc::clone(wfunc(w));
            if is_builtin(&f, NTH_VALUE) || is_builtin(&f, FIRST_VALUE) {
                let csr = w.csr_app;
                let lbl = p.make_label();
                let tmp_reg = p.get_temp_reg();
                p.v.add_op2(OP_Null, 0, w.reg_result);
                if is_builtin(&f, NTH_VALUE) {
                    p.v.add_op3(OP_Column, m.i_eph_csr, w.i_arg_col + 1, tmp_reg);
                    window_check_value(p, tmp_reg, 2);
                } else {
                    p.v.add_op2(OP_Integer, 1, tmp_reg);
                }
                p.v.add_op3(OP_Add, tmp_reg, w.reg_app, tmp_reg);
                p.v.add_op3(OP_Gt, w.reg_app + 1, lbl, tmp_reg);
                p.v.add_op3(OP_SeekRowid, csr, 0, tmp_reg);
                p.v.add_op3(OP_Column, csr, w.i_arg_col, w.reg_result);
                p.resolve_label(lbl);
                p.release_temp_reg(tmp_reg);
            } else if is_builtin(&f, LEAD) || is_builtin(&f, LAG) {
                let n_arg = window_arg_count(w);
                let csr = w.csr_app;
                let lbl = p.make_label();
                let tmp_reg = p.get_temp_reg();
                let i_eph = m.i_eph_csr;
                if n_arg < 3 {
                    p.v.add_op2(OP_Null, 0, w.reg_result);
                } else {
                    p.v.add_op3(OP_Column, i_eph, w.i_arg_col + 2, w.reg_result);
                }
                p.v.add_op2(OP_Rowid, i_eph, tmp_reg);
                if n_arg < 2 {
                    let val = if is_builtin(&f, LEAD) { 1 } else { -1 };
                    p.v.add_op2(OP_AddImm, tmp_reg, val);
                } else {
                    let op = if is_builtin(&f, LEAD) {
                        OP_Add
                    } else {
                        OP_Subtract
                    };
                    let tmp_reg2 = p.get_temp_reg();
                    p.v.add_op3(OP_Column, i_eph, w.i_arg_col + 1, tmp_reg2);
                    p.v.add_op3(op, tmp_reg2, tmp_reg, tmp_reg);
                    p.release_temp_reg(tmp_reg2);
                }
                p.v.add_op3(OP_SeekRowid, csr, lbl, tmp_reg);
                p.v.add_op3(OP_Column, csr, w.i_arg_col, w.reg_result);
                p.resolve_label(lbl);
                p.release_temp_reg(tmp_reg);
            }
        }
    }
    p.v.add_op2(OP_Gosub, s.reg_gosub, s.addr_gosub);
    Ok(())
}

/// `windowInitAccum`: reset the accumulators (and the built-ins' state)
/// at the start of a partition. Returns the first of the argument
/// registers.
fn window_init_accum(p: &mut Parse, wins: &[Window]) -> i32 {
    let mut n_arg = 0;
    for w in wins {
        let f = wfunc(w);
        p.v.add_op2(OP_Null, 0, w.reg_accum);
        n_arg = n_arg.max(window_arg_count(w));
        if wins[0].reg_start_rowid == 0 {
            if is_builtin(f, NTH_VALUE) || is_builtin(f, FIRST_VALUE) {
                p.v.add_op2(OP_Integer, 0, w.reg_app);
                p.v.add_op2(OP_Integer, 0, w.reg_app + 1);
            }
            if f.func_flags & super::func::SQLITE_FUNC_MINMAX != 0 && w.csr_app != 0 {
                p.v.add_op1(OP_ResetSorter, w.csr_app);
                p.v.add_op2(OP_Integer, 0, w.reg_app + 1);
            }
        }
    }
    let reg_arg = p.n_mem + 1;
    p.n_mem += n_arg;
    reg_arg
}

/// `windowCacheFrame`: whether the frame must be kept in the buffer even
/// with no xInverse calls.
fn window_cache_frame(wins: &[Window]) -> bool {
    if wins[0].reg_start_rowid != 0 {
        return true;
    }
    wins.iter().any(|w| {
        let f = wfunc(w);
        is_builtin(f, NTH_VALUE)
            || is_builtin(f, FIRST_VALUE)
            || is_builtin(f, LEAD)
            || is_builtin(f, LAG)
    })
}

/// `windowIfNewPeer`: jump to `addr` if the peer values at `reg_new` equal
/// those at `reg_old`; otherwise copy them over and fall through.
fn window_if_new_peer(
    p: &mut Parse,
    order_by: Option<&ExprList>,
    reg_new: i32,
    reg_old: i32,
    addr: i32,
) -> Result<()> {
    if let Some(ob) = order_by {
        let n_val = ob.n_expr();
        let ki = key_info(p, ob)?;
        p.v.add_op3(OP_Compare, reg_old, reg_new, n_val);
        p.v.append_p4(P4::KeyInfo(ki));
        let a = p.v.current_addr() + 1;
        p.v.add_op3(OP_Jump, a, addr, a);
        p.v.add_op3(OP_Copy, reg_new, reg_old, n_val - 1);
    } else {
        p.v.add_op2(OP_Goto, 0, addr);
    }
    Ok(())
}

/// `windowCodeRangeTest`: `if( csr1.peerVal + regVal OP csr2.peerVal )
/// goto lbl;` for RANGE offset frames (reversed for DESC).
fn window_code_range_test(
    p: &mut Parse,
    s: &WindowCodeArg,
    mut op: u8,
    csr1: i32,
    reg_val: i32,
    csr2: i32,
    lbl: i32,
) -> Result<()> {
    let ob = s.m().p_order_by.as_ref().expect("RANGE ORDER BY");
    let reg1 = p.get_temp_reg();
    let reg2 = p.get_temp_reg();
    let reg_string = p.alloc_mem();
    let mut reg_arith = reg1;
    let mut b_desc = false;
    let addr_done = p.make_label();
    window_read_peer_values(p, s, csr1, reg1);
    window_read_peer_values(p, s, csr2, reg2);
    let sort_flags = ob.a[0].sort_flags;
    if sort_flags & KEYINFO_ORDER_DESC != 0 {
        op = match op {
            OP_Ge => OP_Le,
            OP_Gt => OP_Lt,
            _ => OP_Ge,
        };
        b_desc = true;
        reg_arith = reg2;
    }
    if sort_flags & KEYINFO_ORDER_BIGNULL != 0 {
        let addr = p.v.add_op1(OP_NotNull, reg1);
        match op {
            OP_Ge => {
                p.v.add_op2(OP_Goto, 0, lbl);
            }
            OP_Gt => {
                p.v.add_op2(OP_NotNull, reg2, lbl);
            }
            OP_Le => {
                p.v.add_op2(OP_IsNull, reg2, lbl);
            }
            _ => {}
        }
        p.v.add_op2(OP_Goto, 0, addr_done);
        p.v.jump_here(addr);
        p.v.add_op2(
            OP_IsNull,
            reg2,
            if op == OP_Gt || op == OP_Ge {
                addr_done
            } else {
                lbl
            },
        );
    }
    p.v.add_op4(OP_String8, 0, reg_string, 0, P4::Static(""));
    let addr_ge = p.v.add_op3(OP_Ge, reg_string, 0, reg_arith);
    if (!b_desc && (op == OP_Ge || op == OP_Gt)) || (b_desc && (op == OP_Le || op == OP_Lt)) {
        p.v.add_op3(op, reg2, lbl, reg1);
    }
    p.v.add_op3(OP_Add, reg_val, reg_arith, reg_arith);
    p.v.jump_here(addr_ge);
    p.v.add_op3(op, reg2, lbl, reg1);
    let c = expr_nn_coll_seq(p, &ob.a[0].p_expr)?;
    p.v.append_p4(P4::CollSeq(c));
    p.v.change_p5(u16::from(SQLITE_NULLEQ));
    p.resolve_label(addr_done);
    p.release_temp_reg(reg1);
    p.release_temp_reg(reg2);
    Ok(())
}

/// `windowCodeOp`: one RETURN_ROW, AGGSTEP or AGGINVERSE operation.
/// Returns the address of the `OP_Goto` taken at EOF (with
/// `jump_on_eof`), or 0.
fn window_code_op(
    p: &mut Parse,
    s: &WindowCodeArg,
    op: i32,
    reg_countdown: i32,
    jump_on_eof: bool,
) -> Result<i32> {
    let m = s.m();
    let mut ret = 0;
    let b_peer = m.e_frm_type != TK_ROWS;
    let lbl_done = p.make_label();
    let mut addr_next_range = 0;

    // WINDOW_AGGINVERSE is a no-op for UNBOUNDED PRECEDING frames.
    if op == WINDOW_AGGINVERSE && m.e_start == TK_UNBOUNDED {
        return Ok(0);
    }
    if reg_countdown > 0 {
        if m.e_frm_type == TK_RANGE {
            addr_next_range = p.v.current_addr();
            if op == WINDOW_AGGINVERSE {
                if m.e_start == TK_FOLLOWING {
                    window_code_range_test(
                        p,
                        s,
                        OP_Le,
                        s.current.csr,
                        reg_countdown,
                        s.start.csr,
                        lbl_done,
                    )?;
                } else {
                    window_code_range_test(
                        p,
                        s,
                        OP_Ge,
                        s.start.csr,
                        reg_countdown,
                        s.current.csr,
                        lbl_done,
                    )?;
                }
            } else {
                window_code_range_test(
                    p,
                    s,
                    OP_Gt,
                    s.end.csr,
                    reg_countdown,
                    s.current.csr,
                    lbl_done,
                )?;
            }
        } else {
            p.v.add_op3(OP_IfPos, reg_countdown, lbl_done, 1);
        }
    }
    if op == WINDOW_RETURN_ROW && m.reg_start_rowid == 0 {
        window_agg_final(p, s, false);
    }
    let addr_continue = p.v.current_addr();

    // RANGE BETWEEN a FOLLOWING AND b FOLLOWING (or b PRECEDING AND a
    // PRECEDING): the start cursor may not pass the end cursor, nor the
    // end cursor the input.
    if m.e_start == m.e_end && reg_countdown != 0 && m.e_frm_type == TK_RANGE {
        let reg_rowid1 = p.get_temp_reg();
        let reg_rowid2 = p.get_temp_reg();
        if op == WINDOW_AGGINVERSE {
            p.v.add_op2(OP_Rowid, s.start.csr, reg_rowid1);
            p.v.add_op2(OP_Rowid, s.end.csr, reg_rowid2);
            p.v.add_op3(OP_Ge, reg_rowid2, lbl_done, reg_rowid1);
        } else if s.reg_rowid != 0 {
            p.v.add_op2(OP_Rowid, s.end.csr, reg_rowid1);
            p.v.add_op3(OP_Ge, s.reg_rowid, lbl_done, reg_rowid1);
        }
        p.release_temp_reg(reg_rowid1);
        p.release_temp_reg(reg_rowid2);
    }

    let (csr, reg) = match op {
        WINDOW_RETURN_ROW => {
            window_return_one_row(p, s)?;
            (s.current.csr, s.current.reg)
        }
        WINDOW_AGGINVERSE => {
            if m.reg_start_rowid != 0 {
                p.v.add_op2(OP_AddImm, m.reg_start_rowid, 1);
            } else {
                window_agg_step(p, s, s.start.csr, true, s.reg_arg)?;
            }
            (s.start.csr, s.start.reg)
        }
        _ => {
            if m.reg_start_rowid != 0 {
                p.v.add_op2(OP_AddImm, m.reg_end_rowid, 1);
            } else {
                window_agg_step(p, s, s.end.csr, false, s.reg_arg)?;
            }
            (s.end.csr, s.end.reg)
        }
    };

    if op == s.e_delete {
        p.v.add_op1(OP_Delete, csr);
        p.v.change_p5(OPFLAG_SAVEPOSITION);
    }

    if jump_on_eof {
        let a = p.v.current_addr() + 2;
        p.v.add_op2(OP_Next, csr, a);
        ret = p.v.add_op0(OP_Goto);
    } else {
        let a = p.v.current_addr() + 1 + i32::from(b_peer);
        p.v.add_op2(OP_Next, csr, a);
        if b_peer {
            p.v.add_op2(OP_Goto, 0, lbl_done);
        }
    }

    if b_peer {
        let n_reg = m.p_order_by.as_ref().map_or(0, |l| l.n_expr());
        let reg_tmp = if n_reg != 0 {
            p.get_temp_range(n_reg)
        } else {
            0
        };
        window_read_peer_values(p, s, csr, reg_tmp);
        window_if_new_peer(p, m.p_order_by.as_ref(), reg_tmp, reg, addr_continue)?;
        p.release_temp_range(reg_tmp, n_reg);
    }

    if addr_next_range != 0 {
        p.v.add_op2(OP_Goto, 0, addr_next_range);
    }
    p.resolve_label(lbl_done);
    Ok(ret)
}

/// `windowExprGtZero`: whether the (constant) frame offset `e` is known to
/// be greater than zero.
fn window_expr_gt_zero(e: Option<&Expr>) -> bool {
    fn val(e: &Expr) -> Option<f64> {
        match e.op {
            TK_INTEGER => Some(e.i_value as f64),
            TK_FLOAT => Some(e.r_value),
            TK_STRING => {
                let z = e.u_token.as_deref().unwrap_or("");
                Some(crate::util::fpdecode::atof(z.as_bytes()).0)
            }
            TK_UPLUS => val(e.left()),
            TK_UMINUS => val(e.left()).map(|v| -v),
            _ => None,
        }
    }
    e.and_then(val).is_some_and(|v| (v as i64) > 0)
}

/// `sqlite3WindowCodeStep`: the body of the main loop of a rewritten window
/// query (`sel`), from `sqlite3WhereBegin` (`w_info`) to (and including)
/// `sqlite3WhereEnd`, plus the flush of the last partition. Each output row
/// is returned through the subroutine at `addr_gosub` (`reg_gosub`).
pub fn sqlite3_window_code_step(
    p: &mut Parse,
    sel: &Select,
    w_info: WhereInfo,
    reg_gosub: i32,
    addr_gosub: i32,
) -> Result<()> {
    let wins = &sel.p_win_obj[..];
    let m = &wins[0];
    let order_by = m.p_order_by.as_ref();
    let csr_input = sel.p_src.a[0].i_cursor;
    let n_input = sel.p_src.a[0].p_tab.as_ref().expect("table").a_col.len() as i32;
    let mut addr_gosub_flush = 0;
    let mut addr_integer = 0;
    let mut reg_new_peer = 0;
    let mut reg_peer = 0;
    let mut reg_flush_part = 0;
    let mut reg_start = 0;
    let mut reg_end = 0;

    let lbl_where_end = p.make_label();
    let cur = m.i_eph_csr;
    let csr_write = cur + 1;
    let mut s = WindowCodeArg {
        wins,
        addr_gosub,
        reg_gosub,
        reg_arg: 0,
        e_delete: 0,
        reg_rowid: 0,
        reg_skip_step: 0,
        reg_skip_inv: 0,
        start: CsrAndReg {
            csr: cur + 2,
            reg: 0,
        },
        current: CsrAndReg { csr: cur, reg: 0 },
        end: CsrAndReg {
            csr: cur + 3,
            reg: 0,
        },
    };

    // When rows may be deleted from the buffer.
    match m.e_start {
        TK_FOLLOWING => {
            if m.e_frm_type != TK_RANGE && window_expr_gt_zero(m.p_start.as_deref()) {
                s.e_delete = WINDOW_RETURN_ROW;
            }
        }
        TK_UNBOUNDED => {
            if !window_cache_frame(wins) {
                if m.e_end == TK_PRECEDING {
                    if m.e_frm_type != TK_RANGE && window_expr_gt_zero(m.p_end.as_deref()) {
                        s.e_delete = WINDOW_AGGSTEP;
                    }
                } else {
                    s.e_delete = WINDOW_RETURN_ROW;
                }
            }
        }
        _ => s.e_delete = WINDOW_AGGINVERSE,
    }

    // The input row, as registers and as a record, and its rowid.
    let reg_new = p.n_mem + 1;
    p.n_mem += n_input;
    let reg_record = p.alloc_mem();
    s.reg_rowid = p.alloc_mem();
    if m.e_start == TK_FOLLOWING && m.e_frm_type == TK_ROWS && m.reg_start_rowid == 0 {
        s.reg_skip_step = p.alloc_mem();
        s.reg_skip_inv = p.alloc_mem();
    }
    if m.e_start == TK_PRECEDING || m.e_start == TK_FOLLOWING {
        reg_start = p.alloc_mem();
    }
    if m.e_end == TK_PRECEDING || m.e_end == TK_FOLLOWING {
        reg_end = p.alloc_mem();
    }
    // Peer values (not for ROWS frames).
    if m.e_frm_type != TK_ROWS {
        let n_peer = order_by.map_or(0, |l| l.n_expr());
        reg_new_peer = reg_new + m.n_buffer_col;
        if let Some(part) = &m.p_partition {
            reg_new_peer += part.n_expr();
        }
        reg_peer = p.n_mem + 1;
        p.n_mem += n_peer;
        s.start.reg = p.n_mem + 1;
        p.n_mem += n_peer;
        s.current.reg = p.n_mem + 1;
        p.n_mem += n_peer;
        s.end.reg = p.n_mem + 1;
        p.n_mem += n_peer;
    }

    for i_input in 0..n_input {
        p.v.add_op3(OP_Column, csr_input, i_input, reg_new + i_input);
    }
    p.v.add_op3(OP_MakeRecord, reg_new, n_input, reg_record);

    // The start of a new partition: flush the previous one.
    if let Some(part) = &m.p_partition {
        let n_part = part.n_expr();
        let reg_new_part = reg_new + m.n_buffer_col;
        let ki = key_info(p, part)?;
        reg_flush_part = p.alloc_mem();
        let addr = p.v.add_op3(OP_Compare, reg_new_part, m.reg_part, n_part);
        p.v.append_p4(P4::KeyInfo(ki));
        p.v.add_op3(OP_Jump, addr + 2, addr + 4, addr + 2);
        addr_gosub_flush = p.v.add_op1(OP_Gosub, reg_flush_part);
        p.v.comment("call flush_partition");
        p.v.add_op3(OP_Copy, reg_new_part, m.reg_part, n_part - 1);
    }

    // Insert the new row into the buffer.
    p.v.add_op2(OP_NewRowid, csr_write, s.reg_rowid);
    p.v.add_op3(OP_Insert, csr_write, reg_record, s.reg_rowid);
    let addr_ne = p.v.add_op3(OP_Ne, m.reg_one, 0, s.reg_rowid);

    // The first row of each partition.
    s.reg_arg = window_init_accum(p, wins);
    let is_range = m.e_frm_type == TK_RANGE;
    if reg_start != 0 {
        super::expr::sqlite3_expr_code(p, m.p_start.as_deref().expect("start"), reg_start)?;
        window_check_value(p, reg_start, if is_range { 3 } else { 0 });
    }
    if reg_end != 0 {
        super::expr::sqlite3_expr_code(p, m.p_end.as_deref().expect("end"), reg_end)?;
        window_check_value(p, reg_end, if is_range { 4 } else { 1 });
    }
    if !is_range && m.e_start == m.e_end && reg_start != 0 {
        let op = if m.e_start == TK_FOLLOWING {
            OP_Ge
        } else {
            OP_Le
        };
        let addr_ge = p.v.add_op3(op, reg_start, 0, reg_end);
        window_agg_final(p, &s, false);
        p.v.add_op1(OP_Rewind, s.current.csr);
        window_return_one_row(p, &s)?;
        p.v.add_op1(OP_ResetSorter, s.current.csr);
        p.v.add_op2(OP_Goto, 0, lbl_where_end);
        p.v.jump_here(addr_ge);
    }
    if s.reg_skip_step != 0 {
        // The first <expr> rows of the partition are in no frame.
        p.v.add_op2(OP_Copy, reg_start, s.reg_skip_step);
        p.v.add_op2(OP_Copy, reg_start, s.reg_skip_inv);
    }
    if m.e_start == TK_FOLLOWING && !is_range && reg_end != 0 {
        p.v.add_op3(OP_Subtract, reg_start, reg_end, reg_start);
    }
    if m.e_start != TK_UNBOUNDED {
        p.v.add_op1(OP_Rewind, s.start.csr);
    }
    p.v.add_op1(OP_Rewind, s.current.csr);
    p.v.add_op1(OP_Rewind, s.end.csr);
    if reg_peer != 0
        && let Some(ob) = order_by
    {
        let n = ob.n_expr() - 1;
        p.v.add_op3(OP_Copy, reg_new_peer, reg_peer, n);
        p.v.add_op3(OP_Copy, reg_peer, s.start.reg, n);
        p.v.add_op3(OP_Copy, reg_peer, s.current.reg, n);
        p.v.add_op3(OP_Copy, reg_peer, s.end.reg, n);
    }
    p.v.add_op2(OP_Goto, 0, lbl_where_end);
    p.v.jump_here(addr_ne);

    // The second and subsequent rows.
    if reg_peer != 0 {
        window_if_new_peer(p, order_by, reg_new_peer, reg_peer, lbl_where_end)?;
    }
    if m.e_start == TK_FOLLOWING {
        window_code_op(p, &s, WINDOW_AGGSTEP, 0, false)?;
        if m.e_end != TK_UNBOUNDED {
            if is_range {
                let lbl = p.make_label();
                let addr_next = p.v.current_addr();
                window_code_range_test(p, &s, OP_Ge, s.current.csr, reg_end, s.end.csr, lbl)?;
                window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, false)?;
                window_code_op(p, &s, WINDOW_RETURN_ROW, 0, false)?;
                p.v.add_op2(OP_Goto, 0, addr_next);
                p.resolve_label(lbl);
            } else {
                window_code_op(p, &s, WINDOW_RETURN_ROW, reg_end, false)?;
                window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, false)?;
            }
        }
    } else if m.e_end == TK_PRECEDING {
        let b_rps = m.e_start == TK_PRECEDING && is_range;
        window_code_op(p, &s, WINDOW_AGGSTEP, reg_end, false)?;
        if b_rps {
            window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, false)?;
        }
        window_code_op(p, &s, WINDOW_RETURN_ROW, 0, false)?;
        if !b_rps {
            window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, false)?;
        }
    } else {
        window_code_op(p, &s, WINDOW_AGGSTEP, 0, false)?;
        if m.e_end != TK_UNBOUNDED {
            if is_range {
                let mut lbl = 0;
                let addr = p.v.current_addr();
                if reg_end != 0 {
                    lbl = p.make_label();
                    window_code_range_test(p, &s, OP_Ge, s.current.csr, reg_end, s.end.csr, lbl)?;
                }
                window_code_op(p, &s, WINDOW_RETURN_ROW, 0, false)?;
                window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, false)?;
                if reg_end != 0 {
                    p.v.add_op2(OP_Goto, 0, addr);
                    p.resolve_label(lbl);
                }
            } else {
                let mut addr = 0;
                if reg_end != 0 {
                    addr = p.v.add_op3(OP_IfPos, reg_end, 0, 1);
                }
                window_code_op(p, &s, WINDOW_RETURN_ROW, 0, false)?;
                window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, false)?;
                if reg_end != 0 {
                    p.v.jump_here(addr);
                }
            }
        }
    }

    // End of the main input loop.
    p.resolve_label(lbl_where_end);
    crate::vm::planner::sqlite3_where_end(p, w_info)?;

    // Fall through: flush the last partition.
    if m.p_partition.is_some() {
        addr_integer = p.v.add_op2(OP_Integer, 0, reg_flush_part);
        p.v.jump_here(addr_gosub_flush);
    }
    s.reg_rowid = 0;
    let addr_empty = p.v.add_op1(OP_Rewind, csr_write);
    if m.e_end == TK_PRECEDING {
        let b_rps = m.e_start == TK_PRECEDING && is_range;
        window_code_op(p, &s, WINDOW_AGGSTEP, reg_end, false)?;
        if b_rps {
            window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, false)?;
        }
        window_code_op(p, &s, WINDOW_RETURN_ROW, 0, false)?;
    } else if m.e_start == TK_FOLLOWING {
        window_code_op(p, &s, WINDOW_AGGSTEP, 0, false)?;
        let (addr_start, addr_break1, addr_break2);
        if is_range {
            addr_start = p.v.current_addr();
            addr_break2 = window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, true)?;
            addr_break1 = window_code_op(p, &s, WINDOW_RETURN_ROW, 0, true)?;
        } else if m.e_end == TK_UNBOUNDED {
            addr_start = p.v.current_addr();
            addr_break1 = window_code_op(p, &s, WINDOW_RETURN_ROW, reg_start, true)?;
            addr_break2 = window_code_op(p, &s, WINDOW_AGGINVERSE, 0, true)?;
        } else {
            p.v.add_op3(OP_Subtract, reg_start, reg_end, reg_end);
            p.v.add_op2(OP_Integer, 0, reg_start);
            addr_start = p.v.current_addr();
            addr_break1 = window_code_op(p, &s, WINDOW_RETURN_ROW, reg_end, true)?;
            addr_break2 = window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, true)?;
        }
        p.v.add_op2(OP_Goto, 0, addr_start);
        p.v.jump_here(addr_break2);
        let addr_start = p.v.current_addr();
        let addr_break3 = window_code_op(p, &s, WINDOW_RETURN_ROW, 0, true)?;
        p.v.add_op2(OP_Goto, 0, addr_start);
        p.v.jump_here(addr_break1);
        p.v.jump_here(addr_break3);
    } else {
        window_code_op(p, &s, WINDOW_AGGSTEP, 0, false)?;
        let addr_start = p.v.current_addr();
        let addr_break = window_code_op(p, &s, WINDOW_RETURN_ROW, 0, true)?;
        window_code_op(p, &s, WINDOW_AGGINVERSE, reg_start, false)?;
        p.v.add_op2(OP_Goto, 0, addr_start);
        p.v.jump_here(addr_break);
    }
    p.v.jump_here(addr_empty);

    p.v.add_op1(OP_ResetSorter, s.current.csr);
    if m.p_partition.is_some() {
        if m.reg_start_rowid != 0 {
            p.v.add_op2(OP_Integer, 1, m.reg_start_rowid);
            p.v.add_op2(OP_Integer, 0, m.reg_end_rowid);
        }
        let a = p.v.current_addr();
        p.v.change_p1(addr_integer, a);
        p.v.add_op1(OP_Return, reg_flush_part);
    }
    Ok(())
}
