//! Window functions (window.c): the `Window` object and its parse actions
//! (`sqlite3WindowAlloc`, `sqlite3WindowAssemble`, `sqlite3WindowAttach`).
//!
//! A `FILTER (WHERE …)` clause on an ordinary aggregate is represented, as
//! in SQLite, by a `Window` whose `eFrmType` is `TK_FILTER`: the aggregate
//! code (codegen::aggregate) reads `pFilter` from it. Window functions proper
//! (`OVER (…)`) are rewritten by `sqlite3WindowRewrite`, which is not ported
//! yet: a statement using one returns `Unsupported`.

use super::expr::sqlite3_expr_is_constant;
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use alloc::boxed::Box;
use alloc::string::String;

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
}

/// `sqlite3WindowOffsetExpr`: a non-constant frame offset becomes NULL.
fn window_offset_expr(e: Option<Expr>) -> Option<Box<Expr>> {
    e.map(|e| {
        if sqlite3_expr_is_constant(&e) {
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
            let only_name =
                spec.partition_by.is_empty() && spec.order_by.is_empty() && spec.frame.is_none();
            if !only_name {
                return Err(Error::Unsupported("vm: OVER name with a spec"));
            }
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
