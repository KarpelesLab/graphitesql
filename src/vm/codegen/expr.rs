//! Expression code generation (expr.c).
//!
//! Ports `sqlite3ExprCodeTarget` and its helpers. Each function names its C
//! counterpart; an expression form not ported yet returns `Unsupported`.

use super::Parse;
use super::tree::*;
use crate::error::{Error, Result};
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::mem::{MEM_INT, MEM_REAL, MEM_STR, Mem};
use crate::vm::vdbe::{OPFLAG_TYPEOFARG, P4};
use alloc::boxed::Box;
use alloc::format;

/// `SQLITE_ECEL_DUP`: use `OP_Copy` rather than `OP_SCopy`.
pub const SQLITE_ECEL_DUP: u8 = 0x01;
/// `SQLITE_ECEL_FACTOR`: factor out constant terms.
pub const SQLITE_ECEL_FACTOR: u8 = 0x02;
/// `SQLITE_ECEL_REF`: use `ExprList.u.x.iOrderByCol`.
pub const SQLITE_ECEL_REF: u8 = 0x04;
/// `SQLITE_ECEL_OMITREF`: omit if `ExprList.u.x.iOrderByCol`.
pub const SQLITE_ECEL_OMITREF: u8 = 0x08;

/// `sqlite3IsNumericAffinity`.
pub fn is_numeric_affinity(aff: u8) -> bool {
    aff >= SQLITE_AFF_NUMERIC
}

/// `sqlite3ExprSkipCollate`.
pub fn sqlite3_expr_skip_collate(mut e: &Expr) -> &Expr {
    while e.has(EP_Skip) {
        e = e.left();
    }
    e
}

/// `sqlite3ExprSkipCollateAndLikely`.
pub fn sqlite3_expr_skip_collate_and_likely(mut e: &Expr) -> &Expr {
    while e.has(EP_Skip | EP_Unlikely) {
        if e.has(EP_Unlikely) {
            match e.x_list.as_ref().and_then(|l| l.a.first()) {
                Some(it) => e = &it.p_expr,
                None => break,
            }
        } else if e.op == TK_COLLATE {
            e = e.left();
        } else {
            break;
        }
    }
    e
}

/// `sqlite3ExprAffinity`.
pub fn sqlite3_expr_affinity(mut e: &Expr) -> u8 {
    let mut op = e.op;
    loop {
        if op == TK_COLUMN || (op == TK_AGG_COLUMN && e.y_tab.is_some()) {
            return match &e.y_tab {
                Some(t) => t.column_affinity(e.i_column as i32),
                None => e.aff_expr,
            };
        }
        if op == TK_SELECT
            && let Some(sel) = &e.x_select
        {
            // Subqueries area.
            return sqlite3_expr_affinity(&sel.p_e_list.a[0].p_expr);
        }
        if op == TK_CAST {
            return sqlite3_affinity_type(e.u_token.as_deref().unwrap_or("")).0;
        }
        if op == TK_SELECT_COLUMN
            && let Some(sel) = e.p_left.as_ref().and_then(|l| l.x_select.as_ref())
        {
            return sqlite3_expr_affinity(&sel.p_e_list.a[e.i_column as usize].p_expr);
        }
        if op == TK_VECTOR || (op == TK_FUNCTION && e.aff_expr == super::resolve::SQLITE_AFF_DEFER)
        {
            return sqlite3_expr_affinity(&e.x_list.as_ref().expect("vector list").a[0].p_expr);
        }
        if e.has(EP_Skip | EP_IfNullRow) {
            e = e.left();
            op = e.op;
            continue;
        }
        if op != TK_REGISTER {
            break;
        }
        op = e.op2;
        if op == TK_REGISTER {
            break;
        }
    }
    e.aff_expr
}

/// `sqlite3ExprCollSeq`: the collating sequence of `e`, or `None`.
pub fn sqlite3_expr_coll_seq(parse: &Parse, e: &Expr) -> Result<Option<CollSeq>> {
    let mut cur = Some(e);
    let mut coll: Option<CollSeq> = None;
    while let Some(p) = cur {
        let mut op = p.op;
        if op == TK_REGISTER {
            op = p.op2;
        }
        if (op == TK_AGG_COLUMN && p.y_tab.is_some())
            || op == TK_COLUMN
            || op == super::trigger::TK_TRIGGER
        {
            if p.i_column >= 0
                && let Some(t) = &p.y_tab
            {
                let z = t.a_col[p.i_column as usize].z_coll.as_deref();
                coll = Some(match z {
                    Some(z) => parse
                        .locate_coll_seq(z)
                        .ok_or_else(|| Error::Error(format!("no such collation sequence: {z}")))?,
                    None => CollSeq::binary(),
                });
            }
            break;
        }
        if op == TK_CAST || op == TK_UPLUS {
            cur = p.p_left.as_deref();
            continue;
        }
        if op == TK_VECTOR || (op == TK_FUNCTION && p.aff_expr == super::resolve::SQLITE_AFF_DEFER)
        {
            cur = p.x_list.as_ref().map(|l| &l.a[0].p_expr);
            continue;
        }
        if op == TK_COLLATE {
            let z = p.u_token.as_deref().unwrap_or("");
            coll = Some(
                parse
                    .locate_coll_seq(z)
                    .ok_or_else(|| Error::Error(format!("no such collation sequence: {z}")))?,
            );
            break;
        }
        if p.has(EP_Collate) {
            if p.p_left.as_ref().is_some_and(|l| l.has(EP_Collate)) {
                cur = p.p_left.as_deref();
            } else {
                let mut next = p.p_right.as_deref();
                if let Some(list) = &p.x_list {
                    for it in &list.a {
                        if it.p_expr.has(EP_Collate) {
                            next = Some(&it.p_expr);
                            break;
                        }
                    }
                }
                cur = next;
            }
        } else {
            break;
        }
    }
    Ok(coll)
}

/// `sqlite3CompareAffinity`.
pub fn sqlite3_compare_affinity(e: &Expr, aff2: u8) -> u8 {
    let aff1 = sqlite3_expr_affinity(e);
    if aff1 > SQLITE_AFF_NONE && aff2 > SQLITE_AFF_NONE {
        if is_numeric_affinity(aff1) || is_numeric_affinity(aff2) {
            SQLITE_AFF_NUMERIC
        } else {
            SQLITE_AFF_BLOB
        }
    } else {
        (if aff1 <= SQLITE_AFF_NONE { aff2 } else { aff1 }) | SQLITE_AFF_NONE
    }
}

/// `comparisonAffinity`.
pub fn comparison_affinity(e: &Expr) -> u8 {
    let mut aff = sqlite3_expr_affinity(e.left());
    if let Some(r) = &e.p_right {
        aff = sqlite3_compare_affinity(r, aff);
    } else if aff == 0 {
        aff = SQLITE_AFF_BLOB;
    }
    aff
}

/// `sqlite3IndexAffinityOk`.
pub fn sqlite3_index_affinity_ok(e: &Expr, idx_affinity: u8) -> bool {
    let aff = comparison_affinity(e);
    if aff < SQLITE_AFF_TEXT {
        return true;
    }
    if aff == SQLITE_AFF_TEXT {
        return idx_affinity == SQLITE_AFF_TEXT;
    }
    is_numeric_affinity(idx_affinity)
}

/// `binaryCompareP5`.
fn binary_compare_p5(e1: &Expr, e2: &Expr, jump_if_null: u8) -> u8 {
    let aff = sqlite3_expr_affinity(e2);
    sqlite3_compare_affinity(e1, aff) | jump_if_null
}

/// `sqlite3BinaryCompareCollSeq`.
pub fn sqlite3_binary_compare_coll_seq(
    p: &Parse,
    left: &Expr,
    right: Option<&Expr>,
) -> Result<Option<CollSeq>> {
    if left.has(EP_Collate) {
        sqlite3_expr_coll_seq(p, left)
    } else if let Some(r) = right.filter(|r| r.has(EP_Collate)) {
        sqlite3_expr_coll_seq(p, r)
    } else {
        let c = sqlite3_expr_coll_seq(p, left)?;
        if c.is_none()
            && let Some(r) = right
        {
            return sqlite3_expr_coll_seq(p, r);
        }
        Ok(c)
    }
}

/// `sqlite3GetCollSeq`'s failure as SQLite raises it: a missing collating
/// sequence is a `sqlite3ErrorMsg` (the message replaces any earlier one)
/// and coding goes on with no sequence, so a later error of the same
/// statement is the one reported (or a `pParse->nErr` check stops it).
pub(super) fn record_coll_error(
    p: &mut Parse,
    r: Result<Option<CollSeq>>,
) -> Result<Option<CollSeq>> {
    match r {
        Err(Error::Error(m)) if m.starts_with("no such collation sequence: ") => {
            p.z_err_msg = Some(m);
            // (sqlite3ErrorMsg: the message has no position.)
            p.err_offset = super::resolve::ErrOffset::None;
            Ok(None)
        }
        r => r,
    }
}

/// `sqlite3ExprCompareCollSeq`.
pub fn sqlite3_expr_compare_coll_seq(p: &Parse, e: &Expr) -> Result<Option<CollSeq>> {
    if e.has(EP_Commuted) {
        sqlite3_binary_compare_coll_seq(p, e.right(), e.p_left.as_deref())
    } else {
        sqlite3_binary_compare_coll_seq(p, e.left(), e.p_right.as_deref())
    }
}

/// `codeCompare`.
#[allow(clippy::too_many_arguments)]
fn code_compare(
    p: &mut Parse,
    left: &Expr,
    right: &Expr,
    opcode: u8,
    in1: i32,
    in2: i32,
    dest: i32,
    jump_if_null: u8,
    is_commuted: bool,
) -> Result<i32> {
    // `if( pParse->nErr ) return 0;`: no collating sequence is looked up
    // (nor its error raised) once coding has failed.
    if p.z_err_msg.is_some() || p.hex_err.is_some() {
        return Ok(0);
    }
    let p4 = if is_commuted {
        sqlite3_binary_compare_coll_seq(p, right, Some(left))
    } else {
        sqlite3_binary_compare_coll_seq(p, left, Some(right))
    };
    let p4 = record_coll_error(p, p4)?;
    let p5 = binary_compare_p5(left, right, jump_if_null);
    let addr =
        p.v.add_op4(opcode, in2, dest, in1, p4.map_or(P4::NotUsed, P4::CollSeq));
    p.v.change_p5(p5 as u16);
    Ok(addr)
}

/// `sqlite3ExprIsVector`.
pub fn sqlite3_expr_is_vector(e: &Expr) -> bool {
    sqlite3_expr_vector_size(e) > 1
}

/// `sqlite3ExprVectorSize`.
pub fn sqlite3_expr_vector_size(e: &Expr) -> i32 {
    let mut op = e.op;
    if op == TK_REGISTER {
        op = e.op2;
    }
    if op == TK_VECTOR {
        e.x_list.as_ref().map_or(0, |l| l.n_expr())
    } else if op == TK_SELECT {
        e.x_select.as_ref().map_or(1, |s| s.p_e_list.n_expr())
    } else {
        1
    }
}

/// `sqlite3VectorFieldSubexpr`.
pub fn sqlite3_vector_field_subexpr(v: &Expr, i: usize) -> &Expr {
    if sqlite3_expr_is_vector(v) {
        if v.op == TK_SELECT || v.op2 == TK_SELECT {
            &v.x_select.as_ref().expect("select").p_e_list.a[i].p_expr
        } else {
            &v.x_list.as_ref().expect("vector list").a[i].p_expr
        }
    } else {
        v
    }
}

/// `sqlite3VectorFieldCollExpr`.
pub fn sqlite3_vector_field_coll_expr(v: &Expr, i: usize) -> &Expr {
    if v.op == TK_SELECT {
        return v;
    }
    sqlite3_vector_field_subexpr(v, i)
}

/// `exprNodeIsConstant` walk for `eCode` 1 (`sqlite3ExprIsConstant`) and 2
/// (`sqlite3ExprIsConstantNotJoin`).
fn expr_is_const(e: &Expr, e_code: u8) -> bool {
    if e_code == 2 && e.has(EP_OuterON) {
        return false;
    }
    if e.x_select.is_some() {
        // sqlite3SelectWalkFail: a subquery is never constant.
        return false;
    }
    match e.op {
        TK_FUNCTION => {
            if e.has(EP_WinFunc) {
                return false;
            }
            if !e.has(EP_ConstFunc) {
                // A call resolved to a non-constant definition of the
                // connection (sqlite3FindFunction(db, …) finds it again).
                if e.conn_func {
                    return false;
                }
                // exprNodeIsConstantFunction: constant if every argument is
                // and the function is SQLITE_FUNC_CONSTANT or _SLOCHNG.
                let n = match &e.x_list {
                    Some(list) if !e.has(EP_TokenOnly) => {
                        if !list.a.iter().all(|it| expr_is_const(&it.p_expr, e_code)) {
                            return false;
                        }
                        list.n_expr()
                    }
                    _ => 0,
                };
                let name = e.u_token.as_deref().unwrap_or("");
                return super::func::sqlite3_find_function(name, n).is_some_and(|d| {
                    !d.x_finalize
                        && d.func_flags
                            & (super::func::SQLITE_FUNC_CONSTANT | super::func::SQLITE_FUNC_SLOCHNG)
                            != 0
                });
            }
        }
        TK_ID
            if e.p_left.is_none()
                && !e.has(EP_IntValue | EP_DblQuoted)
                && e.u_token.as_deref().is_some_and(|z| {
                    z.eq_ignore_ascii_case("true") || z.eq_ignore_ascii_case("false")
                }) =>
        {
            // sqlite3ExprIdToTrueFalse: prune.
            return true;
        }
        TK_ID | TK_COLUMN | TK_AGG_FUNCTION | TK_AGG_COLUMN => {
            if e.has(EP_FixedCol) && e_code != 2 {
                // fall through to children
            } else {
                return false;
            }
        }
        TK_IF_NULL_ROW | TK_REGISTER | TK_RAISE => return false,
        TK_SELECT | TK_EXISTS => return false,
        _ => {}
    }
    if let Some(l) = &e.p_left
        && !expr_is_const(l, e_code)
    {
        return false;
    }
    if let Some(r) = &e.p_right
        && !expr_is_const(r, e_code)
    {
        return false;
    }
    if let Some(list) = &e.x_list {
        for it in &list.a {
            if !expr_is_const(&it.p_expr, e_code) {
                return false;
            }
        }
    }
    true
}

/// `sqlite3ExprIsConstant`.
pub fn sqlite3_expr_is_constant(e: &Expr) -> bool {
    expr_is_const(e, 1)
}

/// `sqlite3ExprIsConstantNotJoin`.
pub fn sqlite3_expr_is_constant_not_join(e: &Expr) -> bool {
    expr_is_const(e, 2)
}

/// `sqlite3ExprCompare`: 0 if identical, 1 if they differ only in COLLATE,
/// 2 if different.
pub fn sqlite3_expr_compare(a: Option<&Expr>, b: Option<&Expr>, i_tab: i32) -> i32 {
    let (a, b) = match (a, b) {
        (None, None) => return 0,
        (Some(a), Some(b)) => (a, b),
        _ => return 2,
    };
    let combined = a.flags | b.flags;
    if combined & EP_IntValue != 0 {
        if a.flags & b.flags & EP_IntValue != 0 && a.i_value == b.i_value {
            return 0;
        }
        return 2;
    }
    if a.op != b.op || a.op == TK_RAISE {
        if a.op == TK_COLLATE && sqlite3_expr_compare(a.p_left.as_deref(), Some(b), i_tab) < 2 {
            return 1;
        }
        if b.op == TK_COLLATE && sqlite3_expr_compare(Some(a), b.p_left.as_deref(), i_tab) < 2 {
            return 1;
        }
        if !(a.op == TK_AGG_COLUMN && b.op == TK_COLUMN && b.i_table < 0 && a.i_table == i_tab) {
            return 2;
        }
    }
    if a.op == TK_NULL {
        return 0;
    }
    match a.op {
        // (The token text, for the literals SQLite compares by it.)
        TK_INTEGER | TK_FLOAT | TK_BLOB if a.tok_form != b.tok_form => return 2,
        TK_INTEGER if a.i_value != b.i_value => return 2,
        TK_FLOAT if a.r_value.to_bits() != b.r_value.to_bits() => return 2,
        TK_BLOB if a.blob != b.blob => return 2,
        TK_COLLATE => {
            if !a
                .u_token
                .as_deref()
                .unwrap_or("")
                .eq_ignore_ascii_case(b.u_token.as_deref().unwrap_or(""))
            {
                return 2;
            }
        }
        TK_COLUMN | TK_AGG_COLUMN => {}
        TK_FUNCTION | TK_AGG_FUNCTION => {
            if !a
                .u_token
                .as_deref()
                .unwrap_or("")
                .eq_ignore_ascii_case(b.u_token.as_deref().unwrap_or(""))
                || a.has(EP_WinFunc) != b.has(EP_WinFunc)
            {
                return 2;
            }
            if let (Some(wa), Some(wb)) = (a.y_win.as_deref(), b.y_win.as_deref())
                && super::window::sqlite3_window_compare(wa, wb, true) != 0
            {
                return 2;
            }
        }
        _ => {
            if a.u_token.is_some() && b.u_token.is_some() && a.u_token != b.u_token {
                return 2;
            }
        }
    }
    if (a.flags & (EP_Distinct | EP_Commuted)) != (b.flags & (EP_Distinct | EP_Commuted)) {
        return 2;
    }
    if combined & EP_TokenOnly == 0 {
        if combined & EP_xIsSelect != 0 {
            return 2;
        }
        if combined & EP_FixedCol == 0
            && sqlite3_expr_compare(a.p_left.as_deref(), b.p_left.as_deref(), i_tab) != 0
        {
            return 2;
        }
        if sqlite3_expr_compare(a.p_right.as_deref(), b.p_right.as_deref(), i_tab) != 0 {
            return 2;
        }
        match (&a.x_list, &b.x_list) {
            (None, None) => {}
            (Some(la), Some(lb)) => {
                if la.a.len() != lb.a.len() {
                    return 2;
                }
                for (x, y) in la.a.iter().zip(&lb.a) {
                    if x.sort_flags != y.sort_flags
                        || sqlite3_expr_compare(Some(&x.p_expr), Some(&y.p_expr), i_tab) != 0
                    {
                        return 2;
                    }
                }
            }
            _ => return 2,
        }
        if a.op != TK_STRING && a.op != TK_TRUEFALSE {
            if a.i_column != b.i_column {
                return 2;
            }
            if a.op2 != b.op2 && a.op == TK_TRUTH {
                return 2;
            }
            if a.op != TK_IN && a.i_table != b.i_table && a.i_table != i_tab {
                return 2;
            }
        }
    }
    0
}

/// `sqlite3ExprCanBeNull`.
pub fn sqlite3_expr_can_be_null(mut e: &Expr) -> bool {
    while e.op == TK_UPLUS || e.op == TK_UMINUS {
        e = e.left();
    }
    let mut op = e.op;
    if op == TK_REGISTER {
        op = e.op2;
    }
    match op {
        TK_INTEGER | TK_STRING | TK_FLOAT | TK_BLOB => false,
        TK_COLUMN => {
            e.has(EP_CanBeNull)
                || e.y_tab.as_ref().is_none_or(|t| {
                    e.i_column >= 0 && t.a_col[e.i_column as usize].not_null == OE_NONE
                })
        }
        _ => true,
    }
}

/// `sqlite3ExprNeedsNoAffinityChange`.
pub fn sqlite3_expr_needs_no_affinity_change(mut e: &Expr, aff: u8) -> bool {
    if aff == SQLITE_AFF_BLOB {
        return true;
    }
    let mut unary_minus = false;
    while e.op == TK_UPLUS || e.op == TK_UMINUS {
        if e.op == TK_UMINUS {
            unary_minus = true;
        }
        e = e.left();
    }
    let mut op = e.op;
    if op == TK_REGISTER {
        op = e.op2;
    }
    match op {
        TK_INTEGER | TK_FLOAT => aff >= SQLITE_AFF_NUMERIC,
        TK_STRING => !unary_minus && aff == SQLITE_AFF_TEXT,
        TK_BLOB => !unary_minus,
        TK_COLUMN => aff >= SQLITE_AFF_NUMERIC && e.i_column < 0,
        _ => false,
    }
}

/// `sqlite3ExprTruthValue`.
pub fn sqlite3_expr_truth_value(e: &Expr) -> bool {
    sqlite3_expr_skip_collate_and_likely(e).has(EP_IsTrue)
}

/// `ExprAlwaysTrue`.
pub fn expr_always_true(e: &Expr) -> bool {
    e.flags & (EP_OuterON | EP_IsTrue) == EP_IsTrue
}

/// `ExprAlwaysFalse`.
pub fn expr_always_false(e: &Expr) -> bool {
    e.flags & (EP_OuterON | EP_IsFalse) == EP_IsFalse
}

/// `sqlite3ExprSimplifiedAndOr`.
pub fn sqlite3_expr_simplified_and_or(e: &Expr) -> &Expr {
    if e.op == TK_AND || e.op == TK_OR {
        let r = sqlite3_expr_simplified_and_or(e.right());
        let l = sqlite3_expr_simplified_and_or(e.left());
        if expr_always_true(l) || expr_always_false(r) {
            return if e.op == TK_AND { r } else { l };
        } else if expr_always_true(r) || expr_always_false(l) {
            return if e.op == TK_AND { l } else { r };
        }
    }
    e
}

/// `exprEvalRhsFirst`.
fn expr_eval_rhs_first(e: &Expr) -> bool {
    e.left().has(EP_Subquery) && !e.right().has(EP_Subquery)
}

/// `codeReal`.
fn code_real(p: &mut Parse, value: f64, negate: bool, i_mem: i32) {
    let v = if negate { -value } else { value };
    p.v.add_double(i_mem, v);
}

/// `codeInteger`.
/// `codeInteger`'s "hex literal too big: [-]0x…" for a literal the parser
/// carried (a `TK_FLOAT` holding the message: see
/// `crate::sql::parser::hex_carrier`). Coding goes on; of several, the last
/// one coded is reported.
fn hex_too_big(p: &mut Parse, e: &Expr) {
    if let Some(m) = &e.u_token {
        let ofs = usize::try_from(e.w_i_ofst).unwrap_or(usize::MAX);
        p.hex_err = Some((m.clone(), ofs));
        // (sqlite3ErrorMsg: it replaces an earlier coding error.)
        p.z_err_msg = None;
    }
}

fn code_integer(p: &mut Parse, e: &Expr, neg_flag: bool, i_mem: i32) {
    if e.has(EP_IntValue) {
        let mut i = e.i_value as i32;
        if neg_flag {
            i = -i;
        }
        p.v.add_op2(OP_Integer, i, i_mem);
    } else {
        let value = e.i_value;
        if value == i64::MIN {
            // The token 9223372036854775808 (c==3 in sqlite3DecOrHexToI64).
            if neg_flag {
                p.v.add_int64(i_mem, i64::MIN);
            } else {
                code_real(p, 9223372036854775808.0, false, i_mem);
            }
        } else {
            p.v.add_int64(i_mem, if neg_flag { -value } else { value });
        }
    }
}

/// `valueFromExpr` (vdbemem.c, no STAT4 context) for a column `DEFAULT`:
/// the value of a constant expression, with `aff` applied. `Ok(None)` when
/// the expression has no such value (a function call, an operator, ...).
///
/// `int_tok` is the DEFAULT's source text reduced to `[-]digits` when it is
/// a single integer literal (see [`default_int_token`]): the AST lexes an
/// integer that overflows i64 as a real, but `valueFromExpr` keeps its text.
fn value_from_expr(
    e: &crate::sql::ast::Expr,
    aff: u8,
    int_tok: Option<&str>,
) -> Result<Option<Mem>> {
    use crate::sql::ast::{Expr as A, Literal as L, UnaryOp as U};
    let mut m = Mem::default();
    match e {
        // TK_UPLUS / TK_SPAN (and the parentheses the AST keeps).
        A::Paren(inner)
        | A::Unary {
            op: U::Identity,
            expr: inner,
        } => return value_from_expr(inner, aff, int_tok),
        A::Cast { expr, type_name } => {
            let (to, _) = crate::vm::schema::sqlite3_affinity_type(type_name);
            let v = value_from_expr(expr, SQLITE_AFF_BLOB, None)?;
            return Ok(v.map(|mut m| {
                m.cast(to);
                m.apply_affinity(aff);
                m
            }));
        }
        A::Unary {
            op: U::Negate,
            expr,
        } => match &**expr {
            // Negative numbers in a single step.
            // Only a hex literal negates to this (a decimal -2^63 folds into
            // the literal): valueFromExpr does not fold a negated hex literal,
            // and the generic negation of SMALLEST_INT64 is a real.
            A::Literal(L::Integer(i64::MIN), _) => {
                m.set_real(9223372036854775808.0);
                if aff != SQLITE_AFF_BLOB {
                    m.apply_affinity(aff);
                }
            }
            A::Literal(L::Integer(i), _) => {
                m.set_int(i.wrapping_neg());
                if aff != SQLITE_AFF_BLOB {
                    m.apply_affinity(aff);
                }
            }
            A::Literal(L::Real(r), _) => {
                // A TK_FLOAT becomes a MEM_Real before the affinity, so TEXT
                // renders it with "%!.15g"; an over-long TK_INTEGER (lexed
                // as a real) stays "-" and the token's text.
                if aff == SQLITE_AFF_TEXT
                    && let Some(t) = int_tok
                    && t.starts_with('-')
                {
                    m.set_str(t.as_bytes());
                    return Ok(Some(m));
                }
                m.set_real(-r);
                if aff != SQLITE_AFF_BLOB {
                    m.apply_affinity(aff);
                }
            }
            // Several negative signs: -(-5).
            inner => {
                let Some(mut v) = value_from_expr(inner, aff, None)? else {
                    return Ok(None);
                };
                v.numerify();
                if v.flags & MEM_REAL != 0 {
                    v.r = -v.r;
                } else if v.i == i64::MIN {
                    v.r = -(i64::MIN as f64);
                    crate::vm::vdbe::mem::mem_set_type_flag(&mut v, MEM_REAL);
                } else {
                    v.i = -v.i;
                }
                v.apply_affinity(aff);
                return Ok(Some(v));
            }
        },
        A::Literal(L::Null, _) => m.set_null(),
        A::Literal(L::Integer(i), _) => {
            // The placeholder of a hex literal over 64 bits stays its text.
            if *i == 0
                && let Some(t) = int_tok
                && t.len() > 2
                && t[..2].eq_ignore_ascii_case("0x")
            {
                m.set_str(t.as_bytes());
            } else {
                m.set_int(*i);
            }
            if aff != SQLITE_AFF_BLOB {
                m.apply_affinity(aff);
            }
        }
        A::Literal(L::Real(r), _) => {
            // A TK_FLOAT becomes a MEM_Real before the affinity, so TEXT
            // renders it with "%!.15g"; an over-long TK_INTEGER (lexed as a
            // real) stays the token's text.
            if aff == SQLITE_AFF_TEXT
                && let Some(t) = int_tok
                && !t.starts_with('-')
            {
                m.set_str(t.as_bytes());
                return Ok(Some(m));
            }
            m.set_real(*r);
            if aff != SQLITE_AFF_BLOB {
                m.apply_affinity(aff);
            }
        }
        A::Literal(L::Str(z), _) => {
            m.set_str(z.as_bytes());
            if aff != SQLITE_AFF_BLOB {
                m.apply_affinity(aff);
            }
        }
        A::Literal(L::Blob(b), _) => m.set_blob(b),
        A::Literal(L::Boolean(b), _) => {
            m.set_int(i64::from(*b));
            m.apply_affinity(aff);
        }
        _ => return Ok(None),
    }
    if m.flags & (MEM_INT | MEM_REAL | crate::vm::vdbe::mem::MEM_INTREAL) != 0 {
        m.flags &= !MEM_STR;
    }
    Ok(Some(m))
}

/// A DEFAULT's source text reduced to `[-]digits` when it is one decimal
/// integer literal, possibly signed and parenthesised (`(-99999999999999999999)`),
/// or to the literal when it is one hex literal over 64 bits (`0x1ffffffffffffffff`).
fn default_int_token(text: &str) -> Option<alloc::string::String> {
    let t = text.trim_start_matches(|c: char| c == '(' || c == '+' || c.is_ascii_whitespace());
    let t = t.trim_end_matches(|c: char| c == ')' || c.is_ascii_whitespace());
    if t.len() > 2
        && t.as_bytes()[..2].eq_ignore_ascii_case(b"0x")
        && t[2..].bytes().all(|b| b.is_ascii_hexdigit() || b == b'_')
    {
        // A hex literal: kept (dequoted) only when it does not fit 64 bits.
        let h: alloc::string::String = t.chars().filter(|&c| c != '_').collect();
        return u64::from_str_radix(&h[2..], 16).is_err().then_some(h);
    }
    let mut neg = false;
    let mut digits = alloc::string::String::new();
    for c in text.chars() {
        match c {
            '0'..='9' => digits.push(c),
            '_' if !digits.is_empty() => {}
            '-' if digits.is_empty() && !neg => neg = true,
            '(' | '+' if digits.is_empty() => {}
            ')' if !digits.is_empty() => {}
            c if c.is_ascii_whitespace() => {}
            _ => return None,
        }
    }
    if digits.is_empty() {
        return None;
    }
    Some(if neg {
        alloc::format!("-{digits}")
    } else {
        digits
    })
}

/// `sqlite3ColumnDefault`.
pub fn sqlite3_column_default(p: &mut Parse, tab: &Table, i: usize, i_reg: i32) -> Result<()> {
    let col = &tab.a_col[i];
    // sqlite3ColumnExpr: a generated column's expression stands in for the
    // DEFAULT (DML package 2).
    let d = match &col.generated {
        Some(g) => super::generated::gen_value_expr(g),
        None => col.default.as_ref(),
    };
    if let Some(d) = d {
        super::auth::sqlite3_func_auth(p, d)?;
    }
    let int_tok = match col.generated {
        Some(_) => None,
        None => col.default_text.as_deref().and_then(default_int_token),
    };
    if let Some(d) = d
        && let Some(mut m) = value_from_expr(d, col.affinity, int_tok.as_deref())?
    {
        // sqlite3ValueFromExpr: a REAL-affinity integer too large for 6
        // bytes is a true REAL already (an index key read straight from
        // the table gets no OP_RealAffinity).
        if col.affinity == SQLITE_AFF_REAL
            && m.flags & MEM_INT != 0
            && !(-140737488355328..=140737488355327).contains(&m.i)
        {
            m.realify();
        }
        p.v.append_p4(P4::Mem(Box::new(m)));
    }
    if col.affinity == SQLITE_AFF_REAL {
        p.v.add_op1(OP_RealAffinity, i_reg);
    }
    Ok(())
}

/// `sqlite3ExprCodeGetColumnOfTable`.
pub fn sqlite3_expr_code_get_column_of_table(
    p: &mut Parse,
    tab: &Table,
    i_tab_cur: i32,
    i_col: i32,
    reg_out: i32,
) -> Result<()> {
    if i_col < 0 || i_col == tab.i_pkey as i32 {
        p.v.add_op2(OP_Rowid, i_tab_cur, reg_out);
        p.v.comment(format!("{}.rowid", tab.name));
    } else if tab.is_virtual() {
        // Virtual-table area.
        p.v.add_op3(OP_VColumn, i_tab_cur, i_col, reg_out);
    } else {
        let x = if tab.a_col[i_col as usize].col_flags & COLFLAG_VIRTUAL != 0 {
            return super::generated::code_virtual_column_of_table(
                p,
                tab,
                i_tab_cur,
                i_col as usize,
                reg_out,
            );
        } else if !tab.has_rowid() {
            let pk = tab
                .pk_index()
                .expect("WITHOUT ROWID table has a PRIMARY KEY");
            pk.table_column_to_index(i_col as i16)
        } else {
            tab.column_to_storage(i_col as i16) as i32
        };
        p.v.add_op3(OP_Column, i_tab_cur, x, reg_out);
        sqlite3_column_default(p, tab, i_col as usize, reg_out)?;
    }
    Ok(())
}

/// `sqlite3ExprCodeGetColumn`.
pub fn sqlite3_expr_code_get_column(
    p: &mut Parse,
    tab: &Table,
    i_column: i32,
    i_table: i32,
    i_reg: i32,
    p5: u8,
) -> Result<i32> {
    sqlite3_expr_code_get_column_of_table(p, tab, i_table, i_column, i_reg)?;
    if p5 != 0 {
        let op = p.v.get_last_op();
        if op.opcode == OP_Column {
            op.p5 = p5 as u16;
        }
        if op.opcode == OP_VColumn {
            op.p5 = (p5 & 0x01) as u16;
        }
    }
    Ok(i_reg)
}

/// `sqlite3ExprToRegister`: turn `e` into a `TK_REGISTER` node.
pub fn sqlite3_expr_to_register(e: &mut Expr, i_reg: i32) {
    // sqlite3ExprSkipCollateAndLikely on a mutable node.
    let mut x = e;
    while x.has(EP_Skip) && x.op == TK_COLLATE {
        x = x.p_left.as_deref_mut().expect("collate operand");
    }
    if x.op != TK_REGISTER {
        x.op2 = x.op;
        x.op = TK_REGISTER;
        x.i_table = i_reg;
        x.flags &= !EP_Skip;
    }
}

/// `sqlite3ExprCodeTarget`: code `e`, preferably into `target`; returns the
/// register holding the result.
pub fn sqlite3_expr_code_target(p: &mut Parse, e: Option<&Expr>, target: i32) -> Result<i32> {
    super::tree::check_stack()?; // native-stack guard (see `check_stack`)
    let mut e = e;
    // expr_code_doover
    loop {
        let op = match e {
            None => TK_NULL,
            Some(x) => x.op,
        };
        let Some(x) = e else {
            p.v.add_op2(OP_Null, 0, target);
            return Ok(target);
        };
        // Planner package 2: an indexed expression read from its index.
        if !p.wh.p_idx_epr.is_empty()
            && !x.has(EP_Leaf)
            && let Some(r) = crate::vm::planner::sqlite3_indexed_expr_lookup(p, x, target)?
        {
            return Ok(r);
        }
        match op {
            TK_COLUMN => return code_target_column(p, x, target),
            TK_INTEGER => {
                code_integer(p, x, false, target);
                return Ok(target);
            }
            TK_TRUEFALSE => {
                p.v.add_op2(OP_Integer, i32::from(sqlite3_expr_truth_value(x)), target);
                return Ok(target);
            }
            TK_FLOAT => {
                hex_too_big(p, x);
                code_real(p, x.r_value, false, target);
                return Ok(target);
            }
            TK_STRING => return code_target_string(p, x, target),
            TK_NULLS => {
                p.v.add_op3(OP_Null, 0, target, target + x.y_n_reg - 1);
                return Ok(target);
            }
            TK_BLOB => return code_target_blob(p, x, target),
            TK_VARIABLE => {
                p.v.add_op2(OP_Variable, x.i_column as i32, target);
                return Ok(target);
            }
            TK_REGISTER => return Ok(x.i_table),
            TK_CAST => return code_target_cast(p, x, target),
            TK_IS | TK_ISNOT | TK_LT | TK_LE | TK_GT | TK_GE | TK_NE | TK_EQ => {
                return code_target_compare(p, x, target, op);
            }
            TK_AND | TK_OR => return code_target_and_or(p, x, target),
            TK_PLUS | TK_STAR | TK_MINUS | TK_REM | TK_BITAND | TK_BITOR | TK_SLASH | TK_LSHIFT
            | TK_RSHIFT | TK_CONCAT => return code_target_arith(p, x, target, op),
            TK_UMINUS => return code_target_uminus(p, x, target),
            TK_BITNOT | TK_NOT | TK_TRUTH | TK_ISNULL | TK_NOTNULL => {
                return code_target_unary(p, x, target, op);
            }
            TK_BETWEEN => return code_target_between(p, x, target),
            TK_COLLATE => {
                if !x.has(EP_Collate) {
                    sqlite3_expr_code(p, x.left(), target)?;
                    p.v.add_op1(OP_ClrSubtype, target);
                    return Ok(target);
                }
                e = x.p_left.as_deref();
                continue;
            }
            TK_SPAN | TK_UPLUS => {
                e = x.p_left.as_deref();
                continue;
            }
            TK_CASE => return code_target_case(p, x, target),
            TK_NULL => {
                p.v.add_op2(OP_Null, 0, target);
                return Ok(target);
            }
            TK_FUNCTION => return expr_code_function(p, x, target),
            TK_AGG_FUNCTION | TK_AGG_COLUMN => return code_target_agg(p, x, target),
            TK_IN => return code_target_in(p, x, target),
            TK_VECTOR => return code_target_vector(p, x, target),
            TK_SELECT | TK_EXISTS => return code_target_select(p, x, target, op),
            TK_SELECT_COLUMN => {
                if x.i_row_vector != 0 {
                    // `SET (a, b) = (SELECT …)` (update.c).
                    return super::update::code_select_column(p, x);
                }
                return super::subquery::code_select_column(p, x);
            }
            TK_IF_NULL_ROW => return code_target_if_null_row(p, x, target),
            TK_RAISE => return super::trigger::code_raise(p, x, target),
            super::trigger::TK_TRIGGER => {
                return Ok(super::trigger::code_trigger_column(p, x, target));
            }
            // C's `default:` is TK_CASE, coded above; every other operator
            // has its own arm.
            _ => return Err(super::internal_error("expression form not coded")),
        }
    }
}

// The arms of `sqlite3_expr_code_target` below each run in a frame of their
// own: the recursion through an operand holds only the dispatch frame and
// the arm's (native-stack budget).

/// `TK_CAST`.
#[inline(never)]
fn code_target_cast(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    sqlite3_expr_code(p, x.left(), target)?;
    let aff = sqlite3_affinity_type(x.u_token.as_deref().unwrap_or("")).0;
    p.v.add_op2(OP_Cast, target, aff as i32);
    Ok(target)
}

/// `TK_AND` / `TK_OR`.
#[inline(never)]
fn code_target_and_or(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    let mut reg_free1 = 0;
    let in_reg = expr_code_target_and_or(p, x, target, &mut reg_free1)?;
    p.release_temp_reg(reg_free1);
    Ok(in_reg)
}

/// The binary arithmetic, bitwise and concatenation operators.
#[inline(never)]
fn code_target_arith(p: &mut Parse, x: &Expr, target: i32, op: u8) -> Result<i32> {
    let mut reg_free1 = 0;
    let mut reg_free2 = 0;
    let (r1, r2, addr_is_null) = if x.has(EP_Subquery) {
        expr_compute_operands(p, x, &mut reg_free1, &mut reg_free2)?
    } else {
        let r1 = sqlite3_expr_code_temp(p, x.left(), &mut reg_free1)?;
        let r2 = sqlite3_expr_code_temp(p, x.right(), &mut reg_free2)?;
        (r1, r2, 0)
    };
    p.v.add_op3(op, r2, r1, target);
    if addr_is_null != 0 {
        let a = p.v.current_addr() + 2;
        p.v.add_op2(OP_Goto, 0, a);
        p.v.jump_here(addr_is_null);
        p.v.add_op2(OP_Null, 0, target);
        p.v.comment("short-circut value");
    }
    p.release_temp_reg(reg_free1);
    p.release_temp_reg(reg_free2);
    Ok(target)
}

/// `TK_BITNOT`, `TK_NOT`, `TK_TRUTH`, `TK_ISNULL` and `TK_NOTNULL`.
#[inline(never)]
fn code_target_unary(p: &mut Parse, x: &Expr, target: i32, op: u8) -> Result<i32> {
    let mut reg_free1 = 0;
    match op {
        TK_BITNOT | TK_NOT => {
            let r1 = sqlite3_expr_code_temp(p, x.left(), &mut reg_free1)?;
            p.v.add_op2(op, r1, target);
        }
        TK_TRUTH => {
            let r1 = sqlite3_expr_code_temp(p, x.left(), &mut reg_free1)?;
            let is_true = sqlite3_expr_truth_value(x.right());
            let b_normal = x.op2 == TK_IS;
            p.v.add_op4_int(
                OP_IsTrue,
                r1,
                target,
                i32::from(!is_true),
                i32::from(is_true ^ b_normal),
            );
        }
        _ => {
            p.v.add_op2(OP_Integer, 1, target);
            let r1 = sqlite3_expr_code_temp(p, x.left(), &mut reg_free1)?;
            let addr = p.v.add_op1(op, r1);
            p.v.add_op2(OP_Integer, 0, target);
            p.v.jump_here(addr);
        }
    }
    p.release_temp_reg(reg_free1);
    Ok(target)
}

/// `TK_BETWEEN`.
#[inline(never)]
fn code_target_between(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    expr_code_between(p, x, target, None, 0)?;
    Ok(target)
}

/// `TK_CASE`.
#[inline(never)]
fn code_target_case(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    expr_code_case(p, x, target)?;
    Ok(target)
}

/// The `TK_COLUMN` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_column(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    let i_tab = x.i_table;
    if x.has(EP_FixedCol) {
        // A constant fixed by the WHERE clause (coded by pLeft),
        // with the column's affinity applied.
        let i_reg = sqlite3_expr_code_target(p, x.p_left.as_deref(), target)?;
        let aff = x
            .y_tab
            .as_ref()
            .expect("column has table")
            .column_affinity(x.i_column as i32);
        if aff > crate::vm::schema::SQLITE_AFF_BLOB {
            p.v.add_op4(OP_Affinity, i_reg, 1, 0, P4::Dynamic(alloc::vec![aff]));
        }
        return Ok(i_reg);
    }
    if i_tab < 0 {
        // iSelfTab (DML package 2: generated columns).
        return super::generated::code_self_tab_column(p, x, target);
    }
    // Planner package 2: a column fixed by a partial index.
    if !p.wh.p_idx_part_expr.is_empty()
        && let Some(r) = crate::vm::planner::expr_partidx_expr_lookup(p, x, target)?
    {
        return Ok(r);
    }
    let tab = x.y_tab.clone().expect("column has table");
    sqlite3_expr_code_get_column(p, &tab, x.i_column as i32, i_tab, target, x.op2)
}

/// The `TK_STRING` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_string(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    let z = x.u_token.clone().unwrap_or_default();
    p.v.load_string(target, &z);
    Ok(target)
}

/// The `TK_BLOB` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_blob(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    let n = x.blob.len() as i32;
    p.v.add_op4(OP_Blob, n, target, 0, P4::Dynamic(x.blob.clone()));
    Ok(target)
}

/// The `TK_IS | TK_ISNOT | TK_LT | TK_LE | TK_GT | TK_GE | TK_NE | TK_EQ` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_compare(p: &mut Parse, x: &Expr, target: i32, op: u8) -> Result<i32> {
    let mut reg_free1 = 0;
    let mut reg_free2 = 0;
    let in_reg = target;
    let (op, p5) = match op {
        TK_IS => (TK_EQ, SQLITE_NULLEQ),
        TK_ISNOT => (TK_NE, SQLITE_NULLEQ),
        o => (o, 0),
    };
    let left = x.left();
    if sqlite3_expr_is_vector(left) {
        code_vector_compare(p, x, target, op, p5)?;
        return Ok(in_reg);
    }
    let (r1, r2, addr_is_null) = if x.has(EP_Subquery) && p5 != SQLITE_NULLEQ {
        expr_compute_operands(p, x, &mut reg_free1, &mut reg_free2)?
    } else {
        let r1 = sqlite3_expr_code_temp(p, left, &mut reg_free1)?;
        let r2 = sqlite3_expr_code_temp(p, x.right(), &mut reg_free2)?;
        (r1, r2, 0)
    };
    p.v.add_op2(OP_Integer, 1, in_reg);
    let dest = p.v.current_addr() + 2;
    code_compare(p, left, x.right(), op, r1, r2, dest, p5, x.has(EP_Commuted))?;
    if p5 == SQLITE_NULLEQ {
        p.v.add_op2(OP_Integer, 0, in_reg);
    } else {
        p.v.add_op3(OP_ZeroOrNull, r1, in_reg, r2);
        if addr_is_null != 0 {
            let a = p.v.current_addr() + 2;
            p.v.add_op2(OP_Goto, 0, a);
            p.v.jump_here(addr_is_null);
            p.v.add_op2(OP_Null, 0, in_reg);
        }
    }
    p.release_temp_reg(reg_free1);
    p.release_temp_reg(reg_free2);
    Ok(in_reg)
}

/// The `TK_UMINUS` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_uminus(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    let mut reg_free1 = 0;
    let mut reg_free2 = 0;
    let in_reg = target;
    let left = x.left();
    if left.op == TK_INTEGER {
        code_integer(p, left, true, target);
        return Ok(target);
    } else if left.op == TK_FLOAT {
        hex_too_big(p, left);
        code_real(p, left.r_value, true, target);
        return Ok(target);
    } else {
        let zero = Expr::int(0);
        let r1 = sqlite3_expr_code_temp(p, &zero, &mut reg_free1)?;
        let r2 = sqlite3_expr_code_temp(p, left, &mut reg_free2)?;
        p.v.add_op3(OP_Subtract, r2, r1, target);
    }
    p.release_temp_reg(reg_free1);
    p.release_temp_reg(reg_free2);
    Ok(in_reg)
}

/// The `TK_AGG_FUNCTION | TK_AGG_COLUMN` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_agg(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    if let Some(r) = super::aggregate::expr_code_agg(p, x, target)? {
        return Ok(r);
    }
    // A TK_AGG_COLUMN in direct mode: fall through into TK_COLUMN (whose
    // partial-index constant lookup applies too).
    code_target_column(p, x, target)
}

/// The `TK_IN` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_in(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    let dest_if_false = p.make_label();
    let dest_if_null = p.make_label();
    p.v.add_op2(OP_Null, 0, target);
    sqlite3_expr_code_in(p, x, dest_if_false, dest_if_null)?;
    p.v.add_op2(OP_Integer, 1, target);
    p.resolve_label(dest_if_false);
    p.v.add_op2(OP_AddImm, target, 0);
    p.resolve_label(dest_if_null);
    Ok(target)
}

/// The `TK_VECTOR` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_vector(p: &mut Parse, _x: &Expr, target: i32) -> Result<i32> {
    // sqlite3ErrorMsg and `break`: the coding goes on, so a later error
    // (a RAISE() outside a trigger) replaces the message.
    soft_error(p, alloc::string::String::from("row value misused"));
    Ok(target)
}

/// A code-generation error SQLite records with `sqlite3ErrorMsg` and then
/// goes on coding (the last message wins): the statement fails in
/// `finish_coding` unless a later error is returned first.
pub(crate) fn soft_error(p: &mut Parse, msg: alloc::string::String) {
    p.z_err_msg = Some(msg);
    p.err_offset = super::resolve::ErrOffset::Unknown;
    // (It replaces an earlier "hex literal too big".)
    p.hex_err = None;
}

/// The `TK_SELECT | TK_EXISTS` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_select(p: &mut Parse, x: &Expr, target: i32, op: u8) -> Result<i32> {
    // Subqueries area.
    if op == TK_SELECT {
        let n_col = x.x_select.as_ref().map_or(1, |s| s.p_e_list.n_expr());
        if n_col != 1 {
            // sqlite3SubselectError: only when no error is recorded yet;
            // coding goes on (a later error replaces it).
            if !p.has_error() {
                soft_error(p, super::subquery::subselect_error_msg(n_col, 1));
            }
            return Ok(target);
        }
    }
    super::subquery::sqlite3_code_subselect(p, x)
}

/// The `TK_IF_NULL_ROW` arm of [`sqlite3_expr_code_target`], in a frame of its own
/// (the recursion through an operand does not hold its locals).
#[inline(never)]
fn code_target_if_null_row(p: &mut Parse, x: &Expr, target: i32) -> Result<i32> {
    let ai = x.p_agg_info as usize;
    if ai != 0 {
        let info = &p.agg.agg_info[ai - 1];
        let i = x.i_agg as usize;
        if !info.direct_mode {
            return Ok(info.column_reg(i));
        }
        if info.use_sorting_idx {
            let (ptab, col) = (info.sorting_idx_p_tab, info.a_col[i].i_sorter_column);
            p.v.add_op3(OP_Column, ptab, col, target);
            return Ok(target);
        }
    }
    let addr_inr = p.v.add_op3(OP_IfNullRow, x.i_table, 0, target);
    // OP_IfNullRow may overwrite the result register with NULL:
    // no constant factoring, and the value really in `target`.
    let ok_const_factor = p.ok_const_factor;
    p.ok_const_factor = false;
    let r = sqlite3_expr_code(p, x.p_left.as_deref().expect("operand"), target);
    p.ok_const_factor = ok_const_factor;
    r?;
    p.v.jump_here(addr_inr);
    Ok(target)
}

/// `exprComputeOperands` (subqueries area): code the two operands of a
/// binary operator, the one holding a subquery second, with an `OP_IsNull`
/// jump around it when the other operand is NULL. Returns `(r1, r2,
/// addrIsNull)`.
fn expr_compute_operands(
    p: &mut Parse,
    e: &Expr,
    p_free1: &mut i32,
    p_free2: &mut i32,
) -> Result<(i32, i32, i32)> {
    let (mut r2, mut addr_is_null) = (0, 0);
    if expr_eval_rhs_first(e) && sqlite3_expr_can_be_null(e.right()) {
        r2 = sqlite3_expr_code_temp(p, e.right(), p_free2)?;
        addr_is_null = p.v.add_op1(OP_IsNull, r2);
        p.v.comment("skip left operand");
    }
    let r1 = sqlite3_expr_code_temp(p, e.left(), p_free1)?;
    if addr_is_null == 0 {
        if e.right().has(EP_Subquery) && sqlite3_expr_can_be_null(e.left()) {
            addr_is_null = p.v.add_op1(OP_IsNull, r1);
            p.v.comment("skip right operand");
        }
        r2 = sqlite3_expr_code_temp(p, e.right(), p_free2)?;
    }
    Ok((r1, r2, addr_is_null))
}

/// The `TK_CASE` arm of `sqlite3ExprCodeTarget`.
fn expr_code_case(p: &mut Parse, x: &Expr, target: i32) -> Result<()> {
    let list = x.x_list.as_ref().expect("CASE list");
    let n_expr = list.a.len();
    let end_label = p.make_label();
    let mut op_compare: Option<Expr> = None;
    if let Some(px) = &x.p_left {
        let mut del = (**px).clone();
        let mut reg_free1 = 0;
        let r = expr_code_vector(p, &del, &mut reg_free1)?;
        sqlite3_expr_to_register(&mut del, r);
        op_compare = Some(Expr {
            op: TK_EQ,
            p_left: Some(Box::new(del)),
            i_agg: -1,
            ..Expr::default()
        });
    }
    let mut i = 0;
    while i + 1 < n_expr {
        let next_case = p.make_label();
        match &mut op_compare {
            Some(c) => {
                c.p_right = Some(Box::new(list.a[i].p_expr.clone()));
                sqlite3_expr_if_false(p, c, next_case, SQLITE_JUMPIFNULL)?;
                // `opCompare.pRight` is the WHEN term itself in C: a
                // subquery coded through the copy is coded in the term
                // (`EP_Subrtn`), so a second coding reuses it.
                if let Some(r) = c.p_right.as_deref() {
                    copy_subrtn_state(r, &list.a[i].p_expr);
                }
            }
            None => sqlite3_expr_if_false(p, &list.a[i].p_expr, next_case, SQLITE_JUMPIFNULL)?,
        }
        sqlite3_expr_code(p, &list.a[i + 1].p_expr, target)?;
        p.v.goto(end_label);
        p.resolve_label(next_case);
        i += 2;
    }
    if n_expr & 1 != 0 {
        sqlite3_expr_code(p, &list.a[n_expr - 1].p_expr, target)?;
    } else {
        p.v.add_op2(OP_Null, 0, target);
    }
    // setDoNotMergeFlagOnCopy
    if p.v.get_last_op().opcode == OP_Copy {
        p.v.change_p5(1);
    }
    p.resolve_label(end_label);
    Ok(())
}

/// Whether `e` has a subquery node (whose coding state a copy would not
/// share).
fn expr_has_subquery_node(e: &Expr) -> bool {
    e.x_select.is_some()
        || e.p_left.as_deref().is_some_and(expr_has_subquery_node)
        || e.p_right.as_deref().is_some_and(expr_has_subquery_node)
        || e.x_list
            .as_ref()
            .is_some_and(|l| l.a.iter().any(|it| expr_has_subquery_node(&it.p_expr)))
}

/// Copy the subroutine state (`EP_Subrtn`, `y.sub`) of the subqueries of
/// `from`, a copy of `to` that was coded, back into `to`.
fn copy_subrtn_state(from: &Expr, to: &Expr) {
    let (f, t) = (&from.sub, &to.sub);
    t.done.set(f.done.get());
    t.reg_return.set(f.reg_return.get());
    t.i_addr.set(f.i_addr.get());
    t.i_table.set(f.i_table.get());
    if let (Some(a), Some(b)) = (from.p_left.as_deref(), to.p_left.as_deref()) {
        copy_subrtn_state(a, b);
    }
    if let (Some(a), Some(b)) = (from.p_right.as_deref(), to.p_right.as_deref()) {
        copy_subrtn_state(a, b);
    }
    if let (Some(a), Some(b)) = (from.x_list.as_ref(), to.x_list.as_ref()) {
        for (x, y) in a.a.iter().zip(b.a.iter()) {
            copy_subrtn_state(&x.p_expr, &y.p_expr);
        }
    }
}

/// `exprCodeVector`: code a scalar or vector; returns the first register.
fn expr_code_vector(p: &mut Parse, e: &Expr, pi_freeable: &mut i32) -> Result<i32> {
    let n_result = sqlite3_expr_vector_size(e);
    if n_result == 1 {
        return sqlite3_expr_code_temp(p, e, pi_freeable);
    }
    *pi_freeable = 0;
    if e.op == TK_SELECT {
        return super::subquery::sqlite3_code_subselect(p, e);
    }
    let i_result = p.n_mem + 1;
    p.n_mem += n_result;
    let list = e.x_list.as_ref().expect("vector list");
    for (i, it) in list.a.iter().enumerate() {
        sqlite3_expr_code_factorable(p, &it.p_expr, i as i32 + i_result)?;
    }
    Ok(i_result)
}

/// `exprVectorRegister`: the register holding field `i_field` of the vector
/// `v` (coding it if `v` is a `TK_VECTOR`; a subquery's result starts at
/// `reg_select`), and the field's expression. A subquery field is wrapped
/// in a temporary `TK_SELECT_COLUMN` node: the comparison uses its
/// affinity but not its collating sequence.
fn expr_vector_register<'e>(
    p: &mut Parse,
    v: &'e Expr,
    i_field: usize,
    mut reg_select: i32,
    p_reg_free: &mut i32,
) -> Result<(i32, alloc::borrow::Cow<'e, Expr>)> {
    let mut op = v.op;
    if op == TK_REGISTER {
        if v.op2 == TK_SELECT {
            op = TK_SELECT;
            reg_select = v.i_table;
        } else {
            return Ok((
                v.i_table + i_field as i32,
                alloc::borrow::Cow::Borrowed(sqlite3_vector_field_subexpr(v, i_field)),
            ));
        }
    }
    if op == TK_SELECT {
        let sel = v.x_select.as_deref().expect("subquery");
        let tmp = Expr {
            op: TK_SELECT_COLUMN,
            i_column: i_field as i16,
            i_table: sel.p_e_list.n_expr(),
            // sqlite3ExprAffinity(TK_SELECT_COLUMN): the field's affinity.
            aff_expr: sqlite3_expr_affinity(&sel.p_e_list.a[i_field].p_expr),
            ..Expr::default()
        };
        return Ok((reg_select + i_field as i32, alloc::borrow::Cow::Owned(tmp)));
    }
    if op == TK_VECTOR {
        let e = &v.x_list.as_ref().expect("vector list").a[i_field].p_expr;
        let r = sqlite3_expr_code_temp(p, e, p_reg_free)?;
        return Ok((r, alloc::borrow::Cow::Borrowed(e)));
    }
    // A vector is TK_VECTOR or TK_SELECT here (a TK_REGISTER one is
    // expanded by the caller; TK_ERROR never reaches code generation).
    Err(super::internal_error("vector operand"))
}

/// `codeVectorCompare`: compare two vectors, result (1, 0 or NULL) in
/// `dest`. `op`/`p5` as for the scalar comparison (`TK_IS` → `TK_EQ` +
/// `SQLITE_NULLEQ`).
fn code_vector_compare(p: &mut Parse, e: &Expr, dest: i32, op: u8, p5: u8) -> Result<()> {
    let left = e.left();
    let right = e.right();
    let n_left = sqlite3_expr_vector_size(left);
    let addr_done = p.make_label();
    let is_commuted = e.has(EP_Commuted);
    if n_left != sqlite3_expr_vector_size(right) {
        soft_error(p, alloc::string::String::from("row value misused"));
        return Ok(());
    }
    let mut opx = match op {
        TK_LE => TK_LT,
        TK_GE => TK_GT,
        TK_NE => TK_EQ,
        o => o,
    };
    // exprCodeSubselect
    let reg_left = if left.op == TK_SELECT {
        super::subquery::sqlite3_code_subselect(p, left)?
    } else {
        0
    };
    let reg_right = if right.op == TK_SELECT {
        super::subquery::sqlite3_code_subselect(p, right)?
    } else {
        0
    };
    p.v.add_op2(OP_Integer, 1, dest);
    let mut addr_cmp = 0;
    let mut i = 0usize;
    loop {
        let mut reg_free1 = 0;
        let mut reg_free2 = 0;
        if addr_cmp != 0 {
            p.v.jump_here(addr_cmp);
        }
        let (r1, pl) = expr_vector_register(p, left, i, reg_left, &mut reg_free1)?;
        let (r2, pr) = expr_vector_register(p, right, i, reg_right, &mut reg_free2)?;
        addr_cmp = p.v.current_addr();
        code_compare(p, &pl, &pr, opx, r1, r2, addr_done, p5, is_commuted)?;
        p.release_temp_reg(reg_free1);
        p.release_temp_reg(reg_free2);
        if (opx == TK_LT || opx == TK_GT) && (i as i32) < n_left - 1 {
            addr_cmp = p.v.add_op0(OP_ElseEq);
        }
        if p5 == SQLITE_NULLEQ {
            p.v.add_op2(OP_Integer, 0, dest);
        } else {
            p.v.add_op3(OP_ZeroOrNull, r1, dest, r2);
        }
        if i as i32 == n_left - 1 {
            break;
        }
        if opx == TK_EQ {
            p.v.add_op2(OP_NotNull, dest, addr_done);
        } else {
            p.v.add_op2(OP_Goto, 0, addr_done);
            if i as i32 == n_left - 2 {
                opx = op;
            }
        }
        i += 1;
    }
    p.v.jump_here(addr_cmp);
    p.resolve_label(addr_done);
    if op == TK_NE {
        p.v.add_op2(OP_Not, dest, dest);
    }
    Ok(())
}

/// `sqlite3ExprFunctionUsable`: a `SQLITE_DIRECTONLY` function, or one not
/// `SQLITE_INNOCUOUS` while the schema is not trusted, may not be called
/// from a view or trigger outside TEMP (`EP_FromDDL`, here
/// [`EP_FromSchema`]).
fn sqlite3_expr_function_usable(p: &mut Parse, e: &Expr, z_id: &str, flags: u32) -> Result<()> {
    use super::func::SQLITE_FUNC_DIRECT;
    use super::vtab::SQLITE_TRUSTED_SCHEMA;
    if (e.has(EP_FromSchema) || p.prep_from_ddl)
        && (flags & SQLITE_FUNC_DIRECT != 0 || p.trig.db_flags & SQLITE_TRUSTED_SCHEMA == 0)
    {
        let msg = format!("unsafe use of {z_id}()");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(())
}

/// The `TK_FUNCTION` case of `sqlite3ExprCodeTarget`.
fn expr_code_function(p: &mut Parse, e: &Expr, target: i32) -> Result<i32> {
    use super::func::*;
    if e.has(EP_WinFunc) {
        // The result of a window function, computed by the window code
        // (sqlite3WindowCodeStep) of the rewritten query.
        return match e.y_win.as_deref() {
            Some(w) if w.reg_result != 0 => Ok(w.reg_result),
            // sqlite3WindowRewrite gives every window function its result
            // register before the query is coded.
            _ => Err(super::internal_error(
                "window function outside a rewritten query",
            )),
        };
    }
    if p.ok_const_factor && sqlite3_expr_is_constant_not_join(e) {
        // SQL functions can be expensive: run constant calls just once.
        return sqlite3_expr_code_run_just_once(p, e, -1);
    }
    let n_farg = e.x_list.as_ref().map_or(0, |l| l.n_expr());
    let z_id = e.u_token.as_deref().unwrap_or("");
    // SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION: an EXPLAIN codes an unknown
    // function as a call of the no-op "unknown".
    let found = match sqlite3_find_function_db(p, z_id, n_farg) {
        None if p.explain != 0 => sqlite3_find_function("unknown", n_farg),
        d => d,
    };
    let def = match found {
        Some(d) if !d.x_finalize && (d.func_flags & SQLITE_FUNC_INTERNAL == 0 || p.nested > 0) => d,
        _ => {
            let msg = format!("unknown function: {z_id}()");
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
    };
    if def.func_flags & SQLITE_FUNC_INLINE != 0
        && let Some(list) = &e.x_list
    {
        return expr_code_inline_function(p, list, def.i_arg, target);
    } else if def.func_flags & (SQLITE_FUNC_DIRECT | SQLITE_FUNC_UNSAFE) != 0 {
        sqlite3_expr_function_usable(p, e, z_id, def.func_flags)?;
    }
    let mut const_mask: u32 = 0;
    let mut p_coll: Option<CollSeq> = None;
    if let Some(list) = &e.x_list {
        for (i, it) in list.a.iter().enumerate() {
            if i < 32 && sqlite3_expr_is_constant(&it.p_expr) {
                const_mask |= 1u32 << i;
            }
            if def.func_flags & SQLITE_FUNC_NEEDCOLL != 0 && p_coll.is_none() {
                p_coll = sqlite3_expr_coll_seq(p, &it.p_expr)?;
            }
        }
    }
    let r1 = if let Some(list) = &e.x_list {
        let r1 = if const_mask != 0 {
            let r = p.n_mem + 1;
            p.n_mem += n_farg;
            r
        } else {
            p.get_temp_range(n_farg)
        };
        // length() / typeof() / octet_length() of a column: tell OP_Column
        // (OPFLAG_LENGTHARG / OPFLAG_TYPEOFARG / OPFLAG_BYTELENARG).
        let arg0_op = list.a[0].p_expr.op;
        if def.func_flags & (SQLITE_FUNC_LENGTH | SQLITE_FUNC_TYPEOF) != 0
            && (arg0_op == TK_COLUMN || arg0_op == TK_AGG_COLUMN)
        {
            let mut l2 = list.clone();
            l2.a[0].p_expr.op2 = (def.func_flags & SQLITE_FUNC_BYTELEN) as u8;
            sqlite3_expr_code_expr_list(p, &l2, r1, 0, SQLITE_ECEL_FACTOR)?;
        } else {
            sqlite3_expr_code_expr_list(p, list, r1, 0, SQLITE_ECEL_FACTOR)?;
        }
        r1
    } else {
        0
    };
    // Possibly overload the function if the first argument is a virtual
    // table column (for the infix LIKE / GLOB / REGEXP / MATCH, the second
    // argument: the left operand of `A glob B`, which is `glob(B,A)`).
    let def = match &e.x_list {
        Some(list) if n_farg >= 2 && e.has(EP_InfixFunc) => {
            super::vtab::sqlite3_vtab_overload_function(def, n_farg, &list.a[1].p_expr)
        }
        Some(list) if n_farg > 0 => {
            super::vtab::sqlite3_vtab_overload_function(def, n_farg, &list.a[0].p_expr)
        }
        _ => def,
    };
    if def.func_flags & SQLITE_FUNC_NEEDCOLL != 0 {
        let coll = p_coll.unwrap_or_else(CollSeq::binary);
        p.v.add_op4(OP_CollSeq, 0, 0, 0, P4::CollSeq(coll));
    }
    sqlite3_vdbe_add_function_call(p, const_mask, r1, target, n_farg, def, e.op2);
    if n_farg != 0 && const_mask == 0 {
        p.release_temp_range(r1, n_farg);
    }
    Ok(target)
}

/// `sqlite3VdbeAddFunctionCall` (vdbeaux.c).
pub fn sqlite3_vdbe_add_function_call(
    p: &mut Parse,
    p1: u32,
    p2: i32,
    p3: i32,
    n_arg: i32,
    def: alloc::rc::Rc<FuncDef>,
    e_call_ctx: u8,
) -> i32 {
    let op = if e_call_ctx != 0 {
        OP_PureFunc
    } else {
        OP_Function
    };
    // The collation of a SQLITE_FUNC_NEEDCOLL function: the OP_CollSeq
    // just before the call.
    let coll = p.v.a_op.last().and_then(|o| match &o.p4 {
        P4::CollSeq(c) if o.opcode == OP_CollSeq => Some(&c.coll),
        _ => None,
    });
    let call = crate::vm::vdbe::exec_func::func_call(&def, n_arg, coll);
    let addr = p.v.add_op4(op, p1 as i32, p2, p3, P4::FuncCtx(def, call));
    p.v.change_p5(u16::from(e_call_ctx & super::resolve::NC_SelfRef as u8));
    p.may_abort();
    addr
}

/// `exprCodeInlineFunction`: functions that `expr.c` codes in line.
fn expr_code_inline_function(
    p: &mut Parse,
    farg: &ExprList,
    i_func_id: i32,
    mut target: i32,
) -> Result<i32> {
    use super::func::*;
    match i_func_id {
        INLINEFUNC_coalesce => {
            // Evaluate arguments only up to the first non-NULL one.
            let end_coalesce = p.make_label();
            sqlite3_expr_code(p, &farg.a[0].p_expr, target)?;
            for it in &farg.a[1..] {
                p.v.add_op2(OP_NotNull, target, end_coalesce);
                sqlite3_expr_code(p, &it.p_expr, target)?;
            }
            if p.v.get_last_op().opcode == OP_Copy {
                p.v.change_p5(1);
            }
            p.resolve_label(end_coalesce);
        }
        INLINEFUNC_iif => {
            let case_expr = Expr {
                op: TK_CASE,
                x_list: Some(farg.clone()),
                ..Expr::default()
            };
            let r = sqlite3_expr_code_target(p, Some(&case_expr), target)?;
            // `caseExpr.x.pList = pFarg`: the arguments are the call's own,
            // so a subquery coded in them is reused when coded again.
            if let Some(l) = case_expr.x_list.as_ref() {
                for (x, y) in l.a.iter().zip(farg.a.iter()) {
                    copy_subrtn_state(&x.p_expr, &y.p_expr);
                }
            }
            return Ok(r);
        }
        INLINEFUNC_sqlite_offset => {
            let arg = &farg.a[0].p_expr;
            if arg.op == TK_COLUMN && arg.i_table >= 0 {
                p.v.add_op3(OP_Offset, arg.i_table, arg.i_column as i32, target);
            } else {
                p.v.add_op2(OP_Null, 0, target);
            }
        }
        INLINEFUNC_expr_compare => {
            let r = sqlite3_expr_compare(Some(&farg.a[0].p_expr), Some(&farg.a[1].p_expr), -1);
            p.v.add_op2(OP_Integer, r, target);
        }
        // The SQLITE_TESTCTRL_INTERNAL_FUNCTIONS test functions (never
        // registered on a graphitesql connection; ported for completeness).
        INLINEFUNC_expr_implies_expr => {
            let r = crate::vm::planner::where_::sqlite3_expr_implies_expr(
                &farg.a[0].p_expr,
                &farg.a[1].p_expr,
                -1,
            );
            p.v.add_op2(OP_Integer, i32::from(r), target);
        }
        INLINEFUNC_implies_nonnull_row => {
            let a1 = &farg.a[1].p_expr;
            if a1.op == TK_COLUMN {
                let r = super::from::sqlite3_expr_implies_non_null_row(
                    Some(&farg.a[0].p_expr),
                    a1.i_table,
                    true,
                );
                p.v.add_op2(OP_Integer, i32::from(r), target);
            } else {
                p.v.add_op2(OP_Null, 0, target);
            }
        }
        INLINEFUNC_affinity => {
            const AZ_AFF: [&str; 6] = ["blob", "text", "numeric", "integer", "real", "flexnum"];
            let aff = sqlite3_expr_affinity(&farg.a[0].p_expr);
            let z = if aff <= SQLITE_AFF_NONE {
                "none"
            } else {
                AZ_AFF[(aff - SQLITE_AFF_BLOB) as usize]
            };
            p.v.load_string(target, z);
        }
        _ => {
            // unlikely() / likely() / likelihood(): the value of the first
            // argument.
            target = sqlite3_expr_code_target(p, Some(&farg.a[0].p_expr), target)?;
        }
    }
    Ok(target)
}

/// `IN_INDEX_ROWID`: search the rowid of the RHS table.
pub const IN_INDEX_ROWID: i32 = 1;
/// `IN_INDEX_EPH`: search an ephemeral b-tree.
pub const IN_INDEX_EPH: i32 = 2;
/// `IN_INDEX_INDEX_ASC`: an existing index, ascending.
pub const IN_INDEX_INDEX_ASC: i32 = 3;
/// `IN_INDEX_INDEX_DESC`: an existing index, descending.
pub const IN_INDEX_INDEX_DESC: i32 = 4;
/// `IN_INDEX_NOOP`: no table; use a sequence of comparisons.
pub const IN_INDEX_NOOP: i32 = 5;
/// `IN_INDEX_NOOP_OK`: OK to return `IN_INDEX_NOOP`.
pub const IN_INDEX_NOOP_OK: u32 = 0x0001;
/// `IN_INDEX_MEMBERSHIP`: the IN operator is a membership test.
pub const IN_INDEX_MEMBERSHIP: u32 = 0x0002;
/// `IN_INDEX_LOOP`: the IN operator drives a loop.
pub const IN_INDEX_LOOP: u32 = 0x0004;

/// `sqlite3SetHasNullFlag`.
fn sqlite3_set_has_null_flag(p: &mut Parse, i_cur: i32, reg_has_null: i32, e_sort_order: u8) {
    p.v.add_op2(OP_Integer, 0, reg_has_null);
    let op = if e_sort_order == 0 {
        OP_Rewind
    } else {
        OP_Last
    };
    let addr1 = p.v.add_op1(op, i_cur);
    p.v.add_op3(OP_Column, i_cur, 0, reg_has_null);
    p.v.change_p5(OPFLAG_TYPEOFARG);
    p.v.comment(if op == OP_Last {
        format!("last_entry_in({i_cur})")
    } else {
        format!("first_entry_in({i_cur})")
    });
    p.v.jump_here(addr1);
}

/// `sqlite3InRhsIsConstant`: whether every item of the RHS list is
/// constant.
fn sqlite3_in_rhs_is_constant(e: &Expr) -> bool {
    e.x_list
        .as_ref()
        .is_none_or(|l| l.a.iter().all(|it| sqlite3_expr_is_constant(&it.p_expr)))
}

/// `exprINAffinity`: the comparison affinity string of an IN operator.
fn expr_in_affinity(e: &Expr) -> alloc::vec::Vec<u8> {
    let left = e.left();
    let n_val = sqlite3_expr_vector_size(left) as usize;
    let mut z = alloc::vec::Vec::with_capacity(n_val);
    for i in 0..n_val {
        let a = sqlite3_expr_affinity(sqlite3_vector_field_subexpr(left, i));
        let mut c = match e.x_select.as_ref().and_then(|sel| sel.p_e_list.a.get(i)) {
            Some(it) => sqlite3_compare_affinity(&it.p_expr, a),
            None => a,
        };
        if c == SQLITE_AFF_REAL {
            c = SQLITE_AFF_NUMERIC;
        }
        z.push(c);
    }
    z
}

/// `sqlite3FindInIndex`: find or create the b-tree holding the RHS of the
/// IN operator `x`. Returns the `IN_INDEX_*` type and the cursor (`-1` for
/// `IN_INDEX_NOOP`). An existing table or index serves a simple
/// `IN (SELECT col FROM tab)` (subqueries area: `isCandidateForInOpt`).
pub fn sqlite3_find_in_index(
    p: &mut Parse,
    x: &Expr,
    in_flags: u32,
    mut pr_rhs_has_null: Option<&mut i32>,
    mut ai_map: Option<&mut [i32]>,
) -> Result<(i32, i32)> {
    let must_be_unique = in_flags & IN_INDEX_LOOP != 0;
    let mut i_tab = p.n_tab;
    p.n_tab += 1;
    let mut e_type = 0;
    // A SELECT RHS that cannot hold NULLs needs no NULL test.
    if pr_rhs_has_null.is_some()
        && let Some(sel) = &x.x_select
        && !sel
            .p_e_list
            .a
            .iter()
            .any(|it| sqlite3_expr_can_be_null(&it.p_expr))
    {
        pr_rhs_has_null = None;
    }
    // Check to see if an existing table or index can be used.
    if let Some(sel) = super::subquery::is_candidate_for_in_opt(x) {
        let tab = sel.p_src.a[0].p_tab.clone().expect("FROM table");
        let e_list = &sel.p_e_list;
        let n_expr = e_list.a.len();
        let i_db = tab.i_db;
        p.code_verify_schema(i_db);
        super::build::sqlite3_table_lock(p, i_db, tab.tnum, false, &tab.name);
        if n_expr == 1 && e_list.a[0].p_expr.i_column < 0 {
            // The "x IN (SELECT rowid FROM table)" case.
            let i_addr = p.v.add_op0(OP_Once);
            super::build::sqlite3_open_table(p, i_tab, i_db, &tab, OP_OpenRead);
            e_type = IN_INDEX_ROWID;
            crate::vm::planner::where_::sqlite3_vdbe_explain(
                p,
                0,
                alloc::format!("USING ROWID SEARCH ON TABLE {} FOR IN-OPERATOR", tab.name),
            );
            p.v.jump_here(i_addr);
        } else {
            // The affinity of each comparison must be that of the column.
            let mut affinity_ok = true;
            for (i, it) in e_list.a.iter().enumerate() {
                if !affinity_ok {
                    break;
                }
                let lhs = sqlite3_vector_field_subexpr(x.left(), i);
                let i_col = it.p_expr.i_column as i32;
                let idxaff = tab.column_affinity(i_col);
                let cmpaff = sqlite3_compare_affinity(lhs, idxaff);
                match cmpaff {
                    SQLITE_AFF_BLOB | SQLITE_AFF_TEXT => {}
                    _ => affinity_ok = is_numeric_affinity(idxaff),
                }
            }
            if affinity_ok {
                for idx in &tab.p_index {
                    if e_type != 0 {
                        break;
                    }
                    let n_column = idx.n_column as usize;
                    if n_column < n_expr || idx.p_part_idx_where.is_some() || n_column >= 63 {
                        continue;
                    }
                    if must_be_unique
                        && ((idx.n_key_col as usize) > n_expr
                            || (n_column > n_expr && !idx.is_unique()))
                    {
                        continue;
                    }
                    let mut col_used: u64 = 0;
                    let mut map = alloc::vec![0i32; n_expr];
                    let mut i = 0;
                    while i < n_expr {
                        let lhs = sqlite3_vector_field_coll_expr(x.left(), i);
                        let rhs = &e_list.a[i].p_expr;
                        let req = sqlite3_binary_compare_coll_seq(p, lhs, Some(rhs))?;
                        let mut j = 0;
                        while j < n_expr {
                            if idx.ai_column[j] != rhs.i_column {
                                j += 1;
                                continue;
                            }
                            if let Some(r) = &req
                                && !r.name.eq_ignore_ascii_case(idx.coll_name(j))
                            {
                                j += 1;
                                continue;
                            }
                            break;
                        }
                        if j == n_expr {
                            break;
                        }
                        let m_col = 1u64 << j;
                        if m_col & col_used != 0 {
                            break;
                        }
                        col_used |= m_col;
                        map[i] = j as i32;
                        i += 1;
                    }
                    if col_used == (1u64 << n_expr) - 1 {
                        // The index is usable.
                        if let Some(m) = ai_map.as_deref_mut() {
                            m[..n_expr].copy_from_slice(&map);
                        }
                        let i_addr = p.v.add_op0(OP_Once);
                        crate::vm::planner::where_::sqlite3_vdbe_explain(
                            p,
                            0,
                            alloc::format!("USING INDEX {} FOR IN-OPERATOR", idx.name),
                        );
                        p.v.add_op3(OP_OpenRead, i_tab, idx.tnum as i32, i_db);
                        super::build::sqlite3_vdbe_set_p4_key_info(p, idx)?;
                        p.v.comment(idx.name.clone());
                        e_type = IN_INDEX_INDEX_ASC + i32::from(idx.a_sort_order[0]);
                        if let Some(r) = pr_rhs_has_null.as_deref_mut() {
                            p.n_mem += 1;
                            *r = p.n_mem;
                            if n_expr == 1 {
                                sqlite3_set_has_null_flag(p, i_tab, *r, idx.a_sort_order[0]);
                            }
                        }
                        p.v.jump_here(i_addr);
                    }
                }
            }
        }
    }
    // An IN list not worth an ephemeral table: a sequence of comparisons.
    if e_type == 0
        && in_flags & IN_INDEX_NOOP_OK != 0
        && x.x_select.is_none()
        && (!sqlite3_in_rhs_is_constant(x) || x.x_list.as_ref().map_or(0, |l| l.n_expr()) <= 2)
    {
        p.n_tab -= 1;
        i_tab = -1;
        e_type = IN_INDEX_NOOP;
    }
    if e_type == 0 {
        // Generate an ephemeral table.
        let saved_n_query_loop = p.n_query_loop;
        let mut r_may_have_null = 0;
        let mut bloom_ok = in_flags & IN_INDEX_MEMBERSHIP != 0;
        e_type = IN_INDEX_EPH;
        if in_flags & IN_INDEX_LOOP != 0 {
            p.n_query_loop = 0;
        } else if let Some(r) = pr_rhs_has_null {
            p.n_mem += 1;
            r_may_have_null = p.n_mem;
            *r = r_may_have_null;
        }
        if !bloom_ok
            && x.x_select
                .as_ref()
                .is_some_and(|s| s.sel_flags & SF_ClonedRhsIn != 0)
        {
            bloom_ok = true;
        }
        sqlite3_code_rhs_of_in(p, x, i_tab, bloom_ok)?;
        if r_may_have_null != 0 {
            sqlite3_set_has_null_flag(p, i_tab, r_may_have_null, 0);
        }
        p.n_query_loop = saved_n_query_loop;
    }
    if e_type != IN_INDEX_INDEX_ASC
        && e_type != IN_INDEX_INDEX_DESC
        && let Some(m) = ai_map
    {
        for (i, v) in m.iter_mut().enumerate() {
            *v = i as i32;
        }
    }
    Ok((e_type, i_tab))
}

/// `sqlite3CodeRhsOfIN`: fill the ephemeral index `i_tab` with the RHS of
/// the IN operator `e` — the rows of a subquery (subqueries area) or the
/// values of a list — once, in a subroutine, unless the RHS is correlated
/// or not constant.
pub fn sqlite3_code_rhs_of_in(
    p: &mut Parse,
    e: &Expr,
    i_tab: i32,
    allow_bloom: bool,
) -> Result<()> {
    let mut allow_bloom = allow_bloom;
    let mut addr_once = 0;
    let mut sig: Option<super::subquery::SubrtnSig> = None;
    if !e.has(EP_VarSelect) && p.i_self_tab == 0 {
        // Reuse of the RHS is allowed: compute a signature to find and
        // reuse prior instances of the same IN operator.
        if let Some(sel) = &e.x_select
            && sel.sel_flags & SF_All == 0
        {
            sig = Some(super::subquery::SubrtnSig {
                sel_id: sel.sel_id,
                z_aff: expr_in_affinity(e),
                ..Default::default()
            });
        }
        if e.sub.done.get() || super::subquery::find_compatible_in_rhs_subrtn(p, e, sig.as_ref()) {
            addr_once = p.v.add_op0(OP_Once);
            if let Some(sel) = &e.x_select {
                crate::vm::planner::where_::sqlite3_vdbe_explain(
                    p,
                    0,
                    alloc::format!("REUSE LIST SUBQUERY {}", sel.sel_id),
                );
            }
            p.v.add_op2(OP_Gosub, e.sub.reg_return.get(), e.sub.i_addr.get());
            p.v.add_op2(OP_OpenDup, i_tab, e.sub.i_table.get());
            p.v.jump_here(addr_once);
            return Ok(());
        }
        // Begin coding the subroutine.
        e.sub.done.set(true);
        let reg_return = p.alloc_mem();
        e.sub.reg_return.set(reg_return);
        let i_addr = p.v.add_op2(OP_BeginSubrtn, 0, reg_return) + 1;
        e.sub.i_addr.set(i_addr);
        if let Some(s) = sig.as_mut() {
            s.b_complete = false;
            s.i_addr = i_addr;
            s.reg_return = reg_return;
            s.i_table = i_tab;
            p.sq.m_subrtn_sig = 1 << (s.sel_id & 7);
            let z = alloc::format!(
                "subrtnsig:{},{}",
                s.sel_id,
                alloc::string::String::from_utf8_lossy(&s.z_aff)
            );
            p.v.append_p4(P4::Dynamic(z.into_bytes()));
        }
        addr_once = p.v.add_op0(OP_Once);
    }
    let left = e.left();
    let n_val = sqlite3_expr_vector_size(left);
    e.sub.i_table.set(i_tab);
    let addr = p.v.add_op2(OP_OpenEphemeral, i_tab, n_val);
    // Subqueries area: this ephemeral table has its plan line (EQP).
    p.sq.eqp_ephemeral.push(addr);
    let mut key_info = KeyInfo::alloc(n_val as usize, 1);
    let mut key_info_set = false;
    if let Some(sel) = &e.x_select {
        // Case 1: expr IN (SELECT ...)
        p.v.comment(alloc::format!("Result of SELECT {}", sel.sel_id));
        crate::vm::planner::where_::sqlite3_vdbe_explain(
            p,
            1,
            alloc::format!(
                "{}LIST SUBQUERY {}",
                if addr_once != 0 { "" } else { "CORRELATED " },
                sel.sel_id
            ),
        );
        if sel.p_e_list.n_expr() == n_val {
            let mut dest = super::select::sqlite3_select_dest_init(super::select::SRT_Set, i_tab);
            dest.z_aff_sdst = Some(expr_in_affinity(e));
            for i in 0..n_val as usize {
                let pe = sqlite3_vector_field_coll_expr(left, i);
                let coll = sqlite3_binary_compare_coll_seq(p, pe, Some(&sel.p_e_list.a[i].p_expr))?;
                if coll
                    .as_ref()
                    .is_some_and(|c| !super::subquery::coll_is_binary(c))
                {
                    allow_bloom = false;
                }
                key_info.a_coll[i] = coll;
            }
            let mut addr_bloom = 0;
            if addr_once != 0 && allow_bloom {
                let reg_bloom = p.alloc_mem();
                addr_bloom = p.v.add_op2(OP_Blob, 10000, reg_bloom);
                p.v.comment("Bloom filter");
                dest.i_sd_parm2 = reg_bloom;
                p.v.change_p4(addr, P4::KeyInfo(alloc::rc::Rc::new(key_info.clone())));
                key_info_set = true;
            }
            let mut copy = (**sel).clone();
            copy.i_limit = 0;
            let r = super::select::sqlite3_select(p, &mut copy, &mut dest);
            if !p.subquery_select_result(r)? {
                return Ok(());
            }
            if addr_bloom != 0 {
                // The Bloom filter's register in P3 of the OP_Once.
                p.v.get_op(addr_once).p3 = dest.i_sd_parm2;
                if dest.i_sd_parm2 == 0 {
                    // Keep an unused Bloom filter small.
                    p.v.get_op(addr_bloom).p1 = 10;
                }
            }
        }
    } else {
        // Case 2: expr IN (exprlist)
        p.v.comment("RHS of IN operator");
        let list = e.x_list.as_ref().expect("IN list");
        let mut affinity = sqlite3_expr_affinity(left);
        if affinity <= SQLITE_AFF_NONE {
            affinity = SQLITE_AFF_BLOB;
        } else if affinity == SQLITE_AFF_REAL {
            affinity = SQLITE_AFF_NUMERIC;
        }
        key_info.a_coll[0] = sqlite3_expr_coll_seq(p, left)?;
        let r1 = p.get_temp_reg();
        let r2 = p.get_temp_reg();
        let aff_str = alloc::string::String::from(affinity as char);
        for it in &list.a {
            let e2 = &it.p_expr;
            // A non-constant item: the RHS must be recomputed every time.
            if addr_once != 0 && !sqlite3_expr_is_constant(e2) {
                p.v.change_to_noop(addr_once - 1);
                p.v.change_to_noop(addr_once);
                e.sub.done.set(false);
                addr_once = 0;
            }
            sqlite3_expr_code(p, e2, r1)?;
            p.v.add_op4_str(OP_MakeRecord, r1, 1, r2, &aff_str);
            p.v.add_op4_int(OP_IdxInsert, i_tab, r2, r1, 1);
        }
        p.release_temp_reg(r1);
        p.release_temp_reg(r2);
    }
    if let Some(s) = sig {
        super::subquery::subrtn_sig_complete(p, s);
    }
    if !key_info_set {
        p.v.change_p4(addr, P4::KeyInfo(alloc::rc::Rc::new(key_info)));
    }
    if addr_once != 0 {
        p.v.add_op1(OP_NullRow, i_tab);
        p.v.jump_here(addr_once);
        p.v.add_op3(OP_Return, e.sub.reg_return.get(), e.sub.i_addr.get(), 1);
        p.clear_temp_reg_cache();
    }
    Ok(())
}

/// `sqlite3ExprCheckIN`.
pub(crate) fn sqlite3_expr_check_in(p: &mut Parse, e: &Expr) -> Result<()> {
    let n_vector = sqlite3_expr_vector_size(e.left());
    let subselect_err = match &e.x_select {
        Some(s) => s.p_e_list.n_expr() != n_vector,
        None => n_vector != 1 && e.left().op == TK_SELECT && e.left().x_select.is_some(),
    };
    if subselect_err && let Some(m) = &p.z_err_msg {
        // sqlite3SubselectError / sqlite3VectorErrorMsg after an error
        // recorded while coding: the earlier error stands.
        return Err(Error::Error(m.clone()));
    }
    if let Some(sel) = &e.x_select {
        if n_vector != sel.p_e_list.n_expr() {
            let msg = format!(
                "sub-select returns {} columns - expected {}",
                sel.p_e_list.n_expr(),
                n_vector
            );
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
    } else if n_vector != 1 {
        // sqlite3VectorErrorMsg
        let msg = match &e.left().x_select {
            Some(sub) if e.left().op == TK_SELECT => format!(
                "sub-select returns {} columns - expected 1",
                sub.p_e_list.n_expr()
            ),
            _ => alloc::string::String::from("row value misused"),
        };
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(())
}

/// `sqlite3ExprCodeIN`: jump to `dest_if_false` if the LHS is not in the
/// RHS, to `dest_if_null` if that cannot be determined, else fall through.
pub fn sqlite3_expr_code_in(
    p: &mut Parse,
    e: &Expr,
    dest_if_false: i32,
    dest_if_null: i32,
) -> Result<()> {
    let left = e.left();
    // `if( sqlite3ExprCheckIN(pParse, pExpr) ) return;`
    match sqlite3_expr_check_in(p, e) {
        Ok(()) => {}
        Err(Error::Error(m)) => {
            // An earlier error stands, its position too.
            if p.z_err_msg.as_ref() != Some(&m) {
                soft_error(p, m);
            }
            return Ok(());
        }
        Err(e) => return Err(e),
    }
    let z_aff = expr_in_affinity(e);
    let n_vector = sqlite3_expr_vector_size(left) as usize;
    let mut ai_map = alloc::vec![0i32; n_vector];
    let ok_const_factor = p.ok_const_factor;
    p.v.noop_comment("begin IN expr");
    let mut r_rhs_has_null = 0;
    let (e_type, i_tab) = sqlite3_find_in_index(
        p,
        e,
        IN_INDEX_MEMBERSHIP | IN_INDEX_NOOP_OK,
        if dest_if_false == dest_if_null {
            None
        } else {
            Some(&mut r_rhs_has_null)
        },
        Some(&mut ai_map),
    )?;
    // Code the LHS, never factored out (OP_Affinity may change it).
    p.ok_const_factor = false;
    let mut i_dummy = 0;
    let r = expr_code_vector(p, left, &mut i_dummy);
    p.ok_const_factor = ok_const_factor;
    let mut r_lhs = r?;

    if e_type == IN_INDEX_NOOP {
        // Step 1: a sequence of comparisons.
        let list = e.x_list.as_ref().expect("IN list");
        let p_coll = sqlite3_expr_coll_seq(p, left)?;
        let label_ok = p.make_label();
        let mut reg_ck_null = 0;
        if dest_if_null != dest_if_false {
            reg_ck_null = p.get_temp_reg();
            p.v.add_op3(OP_BitAnd, r_lhs, r_lhs, reg_ck_null);
        }
        let n = list.a.len();
        for (ii, it) in list.a.iter().enumerate() {
            let mut reg_to_free = 0;
            let r2 = sqlite3_expr_code_temp(p, &it.p_expr, &mut reg_to_free)?;
            if reg_ck_null != 0 && sqlite3_expr_can_be_null(&it.p_expr) {
                p.v.add_op3(OP_BitAnd, reg_ck_null, r2, reg_ck_null);
            }
            p.release_temp_reg(reg_to_free);
            let p4 = p_coll.clone().map_or(P4::NotUsed, P4::CollSeq);
            if ii < n - 1 || dest_if_null != dest_if_false {
                let op = if r_lhs != r2 { OP_Eq } else { OP_NotNull };
                p.v.add_op4(op, r_lhs, label_ok, r2, p4);
                p.v.change_p5(u16::from(z_aff[0]));
            } else {
                let op = if r_lhs != r2 { OP_Ne } else { OP_IsNull };
                p.v.add_op4(op, r_lhs, dest_if_false, r2, p4);
                p.v.change_p5(u16::from(z_aff[0] | SQLITE_JUMPIFNULL));
            }
        }
        if reg_ck_null != 0 {
            p.v.add_op2(OP_IsNull, reg_ck_null, dest_if_null);
            p.v.goto(dest_if_false);
        }
        p.resolve_label(label_ok);
        p.release_temp_reg(reg_ck_null);
        p.v.comment("end IN expr");
        return Ok(());
    }

    if e_type != IN_INDEX_ROWID {
        if n_vector == 1 {
            let aff = z_aff[0];
            if aff >= SQLITE_AFF_TEXT && aff != sqlite3_expr_affinity(left) {
                let r_tmp = p.get_temp_reg();
                p.v.add_op3(OP_Copy, r_lhs, r_tmp, 0);
                r_lhs = r_tmp;
                let z = alloc::string::String::from(aff as char);
                p.v.add_op4_str(OP_Affinity, r_lhs, 1, 0, &z);
            }
        } else {
            let z: alloc::string::String = z_aff.iter().map(|&c| c as char).collect();
            p.v.add_op4_str(OP_Affinity, r_lhs, n_vector as i32, 0, &z);
        }
        if ai_map.iter().enumerate().any(|(i, &m)| m != i as i32) {
            let r_lhs_orig = r_lhs;
            r_lhs = p.get_temp_range(n_vector as i32);
            for (i, &m) in ai_map.iter().enumerate() {
                p.v.add_op3(OP_Copy, r_lhs_orig + i as i32, r_lhs + m, 0);
            }
        }
    }

    // Step 2: a NULL in the LHS means FALSE or NULL.
    let mut dest_step6 = 0;
    let dest_step2 = if dest_if_null == dest_if_false {
        dest_if_false
    } else {
        dest_step6 = p.make_label();
        dest_step6
    };
    for (i, &m) in ai_map.iter().enumerate() {
        if sqlite3_expr_can_be_null(sqlite3_vector_field_subexpr(left, i)) {
            p.v.add_op2(OP_IsNull, r_lhs + m, dest_step2);
        }
    }

    // Step 3: the binary search of the RHS.
    let addr_truth_op = if e_type == IN_INDEX_ROWID {
        p.v.add_op3(OP_SeekRowid, i_tab, dest_if_false, r_lhs);
        p.v.add_op0(OP_Goto)
    } else {
        if dest_if_false == dest_if_null {
            // Combine steps 3 and 5.
            if e.sub.done.get() {
                let p3 = p.v.get_op(e.sub.i_addr.get()).p3;
                if p3 > 0 {
                    // The Bloom filter of the RHS (tag-202407032019).
                    p.v.add_op4_int(OP_Filter, p3, dest_if_false, r_lhs, n_vector as i32);
                }
            }
            p.v.add_op4_int(OP_NotFound, i_tab, dest_if_false, r_lhs, n_vector as i32);
            p.v.comment("end IN expr");
            return Ok(());
        }
        p.v.add_op4_int(OP_Found, i_tab, 0, r_lhs, n_vector as i32)
    };

    // Step 4: a non-NULL RHS without a match means FALSE.
    if r_rhs_has_null != 0 && n_vector == 1 {
        p.v.add_op2(OP_NotNull, r_rhs_has_null, dest_if_false);
    }
    // Step 5.
    if dest_if_false == dest_if_null {
        p.v.goto(dest_if_false);
    }
    // Step 6: compare each RHS row with the LHS.
    if dest_step6 != 0 {
        p.resolve_label(dest_step6);
    }
    let addr_top = if e_type == IN_INDEX_INDEX_DESC && n_vector == 1 {
        p.v.add_op2(OP_Last, i_tab, dest_if_false)
    } else {
        p.v.add_op2(OP_Rewind, i_tab, dest_if_false)
    };
    let dest_not_null = if n_vector > 1 {
        p.make_label()
    } else {
        dest_if_false
    };
    for (i, &m) in ai_map.iter().enumerate() {
        let r3 = p.get_temp_reg();
        let pe = sqlite3_vector_field_coll_expr(left, i);
        let p_coll = match &e.x_select {
            Some(sel) => sqlite3_binary_compare_coll_seq(p, pe, Some(&sel.p_e_list.a[i].p_expr))?,
            // "The collating sequence used for expressions of the form
            // x IN (y, z, ...) is the collating sequence of x."
            None => sqlite3_expr_coll_seq(p, pe)?,
        };
        p.v.add_op3(OP_Column, i_tab, m, r3);
        p.v.add_op4(
            OP_Ne,
            r_lhs + m,
            dest_not_null,
            r3,
            p_coll.map_or(P4::NotUsed, P4::CollSeq),
        );
        p.release_temp_reg(r3);
    }
    p.v.add_op2(OP_Goto, 0, dest_if_null);
    if n_vector > 1 {
        p.resolve_label(dest_not_null);
        p.v.add_op2(OP_Next, i_tab, addr_top + 1);
        p.v.add_op2(OP_Goto, 0, dest_if_false);
    }
    // Jumps here in order to return true.
    p.v.jump_here(addr_truth_op);
    p.v.comment("end IN expr");
    Ok(())
}

/// `exprCodeTargetAndOr`.
fn expr_code_target_and_or(p: &mut Parse, e: &Expr, target: i32, tmp_reg: &mut i32) -> Result<i32> {
    let op = e.op;
    let alt = sqlite3_expr_simplified_and_or(e);
    if !core::ptr::eq(alt, e) {
        let r1 = sqlite3_expr_code_target(p, Some(alt), target)?;
        p.v.add_op3(OP_And, r1, r1, target);
        return Ok(target);
    }
    let skip_op = if op == TK_AND { OP_IfNot } else { OP_If };
    let (r1, r2, addr_skip, reg_ss);
    if expr_eval_rhs_first(e) {
        let rr = sqlite3_expr_code_target(p, e.p_right.as_deref(), target)?;
        r2 = rr;
        reg_ss = rr;
        addr_skip = p.v.add_op1(skip_op, r2);
        p.v.comment("skip left operand");
        r1 = sqlite3_expr_code_temp(p, e.left(), tmp_reg)?;
    } else {
        r1 = sqlite3_expr_code_target(p, e.p_left.as_deref(), target)?;
        if e.right().has(EP_Subquery) {
            reg_ss = r1;
            addr_skip = p.v.add_op1(skip_op, r1);
            p.v.comment("skip right operand");
        } else {
            addr_skip = 0;
            reg_ss = 0;
        }
        r2 = sqlite3_expr_code_temp(p, e.right(), tmp_reg)?;
    }
    p.v.add_op3(op, r2, r1, target);
    if addr_skip != 0 {
        let a = p.v.current_addr() + 2;
        p.v.add_op2(OP_Goto, 0, a);
        p.v.jump_here(addr_skip);
        p.v.add_op3(OP_Or, reg_ss, reg_ss, target);
        p.v.comment("short-circut value");
    }
    Ok(target)
}

/// `sqlite3ExprCodeRunJustOnce`.
pub fn sqlite3_expr_code_run_just_once(p: &mut Parse, e: &Expr, mut reg_dest: i32) -> Result<i32> {
    if reg_dest < 0
        && let Some(list) = &p.p_const_expr
    {
        for it in &list.a {
            if it.reusable && sqlite3_expr_compare(Some(&it.p_expr), Some(e), -1) == 0 {
                return Ok(it.i_const_expr_reg);
            }
        }
    }
    if e.has(EP_HasFunc) {
        let addr = p.v.add_op0(OP_Once);
        p.ok_const_factor = false;
        if reg_dest < 0 {
            reg_dest = p.alloc_mem();
        }
        sqlite3_expr_code(p, e, reg_dest)?;
        p.ok_const_factor = true;
        p.v.jump_here(addr);
    } else {
        let reusable = reg_dest < 0;
        if reg_dest < 0 {
            reg_dest = p.alloc_mem();
        }
        let list = p.p_const_expr.get_or_insert_with(ExprList::default);
        list.a.push(ExprListItem {
            p_expr: e.clone(),
            reusable,
            i_const_expr_reg: reg_dest,
            ..ExprListItem::default()
        });
    }
    Ok(reg_dest)
}

/// `sqlite3ExprNullRegisterRange`.
pub fn sqlite3_expr_null_register_range(p: &mut Parse, i_reg: i32, n_reg: i32) -> Result<()> {
    let ok = p.ok_const_factor;
    let t = Expr {
        op: TK_NULLS,
        y_n_reg: n_reg,
        ..Default::default()
    };
    p.ok_const_factor = true;
    sqlite3_expr_code_run_just_once(p, &t, i_reg)?;
    p.ok_const_factor = ok;
    Ok(())
}

/// `sqlite3ExprCodeTemp`.
pub fn sqlite3_expr_code_temp(p: &mut Parse, e: &Expr, p_reg: &mut i32) -> Result<i32> {
    let e = sqlite3_expr_skip_collate_and_likely(e);
    if p.ok_const_factor && e.op != TK_REGISTER && sqlite3_expr_is_constant_not_join(e) {
        *p_reg = 0;
        code_temp_run_just_once(p, e)
    } else {
        let r1 = p.get_temp_reg();
        let r2 = sqlite3_expr_code_target(p, Some(e), r1)?;
        if r2 == r1 {
            *p_reg = r1;
        } else {
            p.release_temp_reg(r1);
            *p_reg = 0;
        }
        Ok(r2)
    }
}

/// The constant branch of [`sqlite3_expr_code_temp`], in a frame of its
/// own.
#[inline(never)]
fn code_temp_run_just_once(p: &mut Parse, e: &Expr) -> Result<i32> {
    sqlite3_expr_code_run_just_once(p, e, -1)
}

/// `sqlite3ExprCode`: code `e` into exactly `target`.
pub fn sqlite3_expr_code(p: &mut Parse, e: &Expr, target: i32) -> Result<()> {
    let in_reg = sqlite3_expr_code_target(p, Some(e), target)?;
    if in_reg != target {
        let x = sqlite3_expr_skip_collate_and_likely(e);
        let op = if x.has(EP_Subquery) || x.op == TK_REGISTER {
            OP_Copy
        } else {
            OP_SCopy
        };
        p.v.add_op2(op, in_reg, target);
    }
    Ok(())
}

/// `sqlite3ExprCodeCopy`.
pub fn sqlite3_expr_code_copy(p: &mut Parse, e: &Expr, target: i32) -> Result<()> {
    sqlite3_expr_code(p, e, target)
}

/// `sqlite3ExprCodeFactorable`.
pub fn sqlite3_expr_code_factorable(p: &mut Parse, e: &Expr, target: i32) -> Result<()> {
    if p.ok_const_factor && sqlite3_expr_is_constant_not_join(e) {
        sqlite3_expr_code_run_just_once(p, e, target)?;
        Ok(())
    } else {
        sqlite3_expr_code_copy(p, e, target)
    }
}

/// `sqlite3ExprCodeExprList`.
pub fn sqlite3_expr_code_expr_list(
    p: &mut Parse,
    list: &ExprList,
    target: i32,
    src_reg: i32,
    mut flags: u8,
) -> Result<i32> {
    let copy_op = if flags & SQLITE_ECEL_DUP != 0 {
        OP_Copy
    } else {
        OP_SCopy
    };
    let mut n = list.a.len() as i32;
    if !p.ok_const_factor {
        flags &= !SQLITE_ECEL_FACTOR;
    }
    let mut i = 0i32;
    for item in &list.a {
        let e = &item.p_expr;
        let j = item.i_order_by_col as i32;
        if flags & SQLITE_ECEL_REF != 0 && j > 0 {
            if flags & SQLITE_ECEL_OMITREF != 0 {
                n -= 1;
                continue;
            }
            p.v.add_op2(copy_op, j + src_reg - 1, target + i);
        } else if flags & SQLITE_ECEL_FACTOR != 0 && sqlite3_expr_is_constant_not_join(e) {
            sqlite3_expr_code_run_just_once(p, e, target + i)?;
        } else {
            let in_reg = sqlite3_expr_code_target(p, Some(e), target + i)?;
            if in_reg != target + i {
                let last = p.v.get_last_op();
                if copy_op == OP_Copy
                    && last.opcode == OP_Copy
                    && last.p1 + last.p3 + 1 == in_reg
                    && last.p2 + last.p3 + 1 == target + i
                    && last.p5 == 0
                {
                    last.p3 += 1;
                } else {
                    p.v.add_op2(copy_op, in_reg, target + i);
                }
            }
        }
        i += 1;
    }
    Ok(n)
}

type JumpFn = fn(&mut Parse, &Expr, i32, u8) -> Result<()>;

/// `exprCodeBetween`.
fn expr_code_between(
    p: &mut Parse,
    e: &Expr,
    dest: i32,
    x_jump: Option<JumpFn>,
    jump_if_null: u8,
) -> Result<()> {
    let mut reg_free1 = 0;
    // exprX = *pExpr->pLeft, coded once, then a TK_REGISTER (the copy only
    // carries what the comparisons read of it: see register_copy).
    // `pDel = sqlite3ExprDup(db, pExpr->pLeft, 0)`: the operand coded is a
    // copy, so a subquery in it is coded afresh each time the BETWEEN is.
    let left = e.left();
    let r = if expr_has_subquery_node(left) {
        expr_code_vector(p, &left.clone(), &mut reg_free1)?
    } else {
        expr_code_vector(p, left, &mut reg_free1)?
    };
    expr_code_between_rest(p, e, dest, x_jump, jump_if_null, r)?;
    p.release_temp_reg(reg_free1);
    Ok(())
}

/// The comparisons of [`expr_code_between`] once its operand is in
/// register `r` (a frame of its own: a chain of BETWEENs recurses through
/// the operand only).
#[inline(never)]
fn expr_code_between_rest(
    p: &mut Parse,
    e: &Expr,
    dest: i32,
    x_jump: Option<JumpFn>,
    jump_if_null: u8,
    r: i32,
) -> Result<()> {
    let list = e.x_list.as_ref().expect("BETWEEN list");
    let mut del = register_copy(e.left());
    sqlite3_expr_to_register(&mut del, r);
    if x_jump.is_none() {
        del.flags |= EP_OuterON;
    }
    // (Heap nodes: a chain of BETWEENs recurses through this frame.)
    let comp_left = Box::new(Expr {
        op: TK_GE,
        p_left: Some(Box::new(del.clone())),
        p_right: Some(Box::new(list.a[0].p_expr.clone())),
        i_agg: -1,
        ..Expr::default()
    });
    let comp_right = Box::new(Expr {
        op: TK_LE,
        p_left: Some(Box::new(del)),
        p_right: Some(Box::new(list.a[1].p_expr.clone())),
        i_agg: -1,
        ..Expr::default()
    });
    let expr_and = Box::new(Expr {
        op: TK_AND,
        p_left: Some(comp_left),
        p_right: Some(comp_right),
        i_agg: -1,
        ..Expr::default()
    });
    match x_jump {
        Some(f) => f(p, &expr_and, dest, jump_if_null)?,
        None => {
            sqlite3_expr_code_target(p, Some(&expr_and), dest)?;
        }
    }
    // The bounds are the list's own terms in C (`compLeft.pRight =
    // pList->a[0].pExpr`): a subquery coded in them is reused when the
    // BETWEEN is coded again.
    for (k, side) in [expr_and.p_left.as_deref(), expr_and.p_right.as_deref()]
        .into_iter()
        .enumerate()
    {
        if let Some(c) = side.and_then(|s| s.p_right.as_deref()) {
            copy_subrtn_state(c, &list.a[k].p_expr);
        }
    }
    Ok(())
}

/// The copy of `e` that becomes a `TK_REGISTER` once coded (the struct
/// copy `exprX = *pExpr->pLeft` of exprCodeBetween, which shares the
/// children): the node itself, with the children only where the
/// comparisons look through it (affinity, collating sequence and vector
/// size: COLLATE and `EP_Collate` chains, subqueries, vectors). A plain
/// node's subtree is not copied (a chain of BETWEENs would copy it at
/// every level).
fn register_copy(e: &Expr) -> Expr {
    // A FULL JOIN … USING coalesce() (`SQLITE_AFF_DEFER`) takes its
    // affinity from its first argument: keep the argument list.
    // likely()/unlikely() (`EP_Unlikely`) are looked through for the
    // affinity and collating sequence, so they keep their argument too.
    let deep = e.flags & (EP_Collate | EP_Unlikely) != 0
        || ((e.op == TK_FUNCTION || e.op2 == TK_FUNCTION)
            && e.aff_expr == super::resolve::SQLITE_AFF_DEFER)
        || [e.op, e.op2].iter().any(|&op| {
            matches!(
                op,
                TK_COLLATE
                    | TK_SELECT
                    | TK_SELECT_COLUMN
                    | TK_VECTOR
                    | TK_IF_NULL_ROW
                    | TK_REGISTER
            )
        });
    if deep {
        return e.clone();
    }
    e.shallow_clone()
}

/// `sqlite3VdbeTypeofColumn`.
fn vdbe_typeof_column(p: &mut Parse, i_dest: i32) {
    let op = p.v.get_last_op();
    if op.p3 == i_dest && op.opcode == OP_Column {
        op.p5 |= OPFLAG_TYPEOFARG;
    }
}

/// `sqlite3ExprIfTrue`: jump to `dest` if `e` is true.
pub fn sqlite3_expr_if_true(
    p: &mut Parse,
    e: &Expr,
    dest: i32,
    mut jump_if_null: u8,
) -> Result<()> {
    super::tree::check_stack()?; // native-stack guard (see `check_stack`)
    let mut reg_free1 = 0;
    let mut reg_free2 = 0;
    let mut op = e.op;
    match op {
        TK_AND | TK_OR => {
            let alt = sqlite3_expr_simplified_and_or(e);
            if !core::ptr::eq(alt, e) {
                return sqlite3_expr_if_true(p, alt, dest, jump_if_null);
            }
            let (first, second) = if expr_eval_rhs_first(e) {
                (e.right(), e.left())
            } else {
                (e.left(), e.right())
            };
            if op == TK_AND {
                let d2 = p.make_label();
                sqlite3_expr_if_false(p, first, d2, jump_if_null ^ SQLITE_JUMPIFNULL)?;
                sqlite3_expr_if_true(p, second, dest, jump_if_null)?;
                p.resolve_label(d2);
            } else {
                sqlite3_expr_if_true(p, first, dest, jump_if_null)?;
                sqlite3_expr_if_true(p, second, dest, jump_if_null)?;
            }
        }
        TK_NOT => sqlite3_expr_if_false(p, e.left(), dest, jump_if_null)?,
        TK_TRUTH => {
            let is_not = e.op2 == TK_ISNOT;
            let is_true = sqlite3_expr_truth_value(e.right());
            let jn = if is_not { SQLITE_JUMPIFNULL } else { 0 };
            if is_true ^ is_not {
                sqlite3_expr_if_true(p, e.left(), dest, jn)?;
            } else {
                sqlite3_expr_if_false(p, e.left(), dest, jn)?;
            }
        }
        TK_IS | TK_ISNOT | TK_LT | TK_LE | TK_GT | TK_GE | TK_NE | TK_EQ
            if !sqlite3_expr_is_vector(e.left()) =>
        {
            if op == TK_IS || op == TK_ISNOT {
                op = if op == TK_IS { TK_EQ } else { TK_NE };
                jump_if_null = SQLITE_NULLEQ;
            }
            let (r1, r2, addr_is_null) = if e.has(EP_Subquery) && jump_if_null != SQLITE_NULLEQ {
                expr_compute_operands(p, e, &mut reg_free1, &mut reg_free2)?
            } else {
                let r1 = sqlite3_expr_code_temp(p, e.left(), &mut reg_free1)?;
                let r2 = sqlite3_expr_code_temp(p, e.right(), &mut reg_free2)?;
                (r1, r2, 0)
            };
            code_compare(
                p,
                e.left(),
                e.right(),
                op,
                r1,
                r2,
                dest,
                jump_if_null,
                e.has(EP_Commuted),
            )?;
            if addr_is_null != 0 {
                if jump_if_null != 0 {
                    p.v.change_p2(addr_is_null, dest);
                } else {
                    p.v.jump_here(addr_is_null);
                }
            }
        }
        TK_ISNULL | TK_NOTNULL => {
            let r1 = sqlite3_expr_code_temp(p, e.left(), &mut reg_free1)?;
            if reg_free1 != 0 {
                vdbe_typeof_column(p, r1);
            }
            p.v.add_op2(op, r1, dest);
        }
        TK_BETWEEN => expr_code_between(p, e, dest, Some(sqlite3_expr_if_true), jump_if_null)?,
        TK_IN => {
            let dest_if_false = p.make_label();
            let dest_if_null = if jump_if_null != 0 {
                dest
            } else {
                dest_if_false
            };
            sqlite3_expr_code_in(p, e, dest_if_false, dest_if_null)?;
            p.v.goto(dest);
            p.resolve_label(dest_if_false);
        }
        _ => {
            if expr_always_true(e) {
                p.v.goto(dest);
            } else if expr_always_false(e) {
                // no-op
            } else {
                let r1 = sqlite3_expr_code_temp(p, e, &mut reg_free1)?;
                p.v.add_op3(OP_If, r1, dest, i32::from(jump_if_null != 0));
            }
        }
    }
    p.release_temp_reg(reg_free1);
    p.release_temp_reg(reg_free2);
    Ok(())
}

/// `sqlite3ExprIfFalse`: jump to `dest` if `e` is false.
pub fn sqlite3_expr_if_false(
    p: &mut Parse,
    e: &Expr,
    dest: i32,
    mut jump_if_null: u8,
) -> Result<()> {
    super::tree::check_stack()?; // native-stack guard (see `check_stack`)
    let mut reg_free1 = 0;
    let mut reg_free2 = 0;
    // op = ((pExpr->op+(TK_ISNULL&1))^1)-(TK_ISNULL&1)
    let mut op = ((e.op + (TK_ISNULL & 1)) ^ 1) - (TK_ISNULL & 1);
    match e.op {
        TK_AND | TK_OR => {
            let alt = sqlite3_expr_simplified_and_or(e);
            if !core::ptr::eq(alt, e) {
                return sqlite3_expr_if_false(p, alt, dest, jump_if_null);
            }
            let (first, second) = if expr_eval_rhs_first(e) {
                (e.right(), e.left())
            } else {
                (e.left(), e.right())
            };
            if e.op == TK_AND {
                sqlite3_expr_if_false(p, first, dest, jump_if_null)?;
                sqlite3_expr_if_false(p, second, dest, jump_if_null)?;
            } else {
                let d2 = p.make_label();
                sqlite3_expr_if_true(p, first, d2, jump_if_null ^ SQLITE_JUMPIFNULL)?;
                sqlite3_expr_if_false(p, second, dest, jump_if_null)?;
                p.resolve_label(d2);
            }
        }
        TK_NOT => sqlite3_expr_if_true(p, e.left(), dest, jump_if_null)?,
        TK_TRUTH => {
            let is_not = e.op2 == TK_ISNOT;
            let is_true = sqlite3_expr_truth_value(e.right());
            let jn = if is_not { 0 } else { SQLITE_JUMPIFNULL };
            if is_true ^ is_not {
                sqlite3_expr_if_false(p, e.left(), dest, jn)?;
            } else {
                sqlite3_expr_if_true(p, e.left(), dest, jn)?;
            }
        }
        TK_IS | TK_ISNOT | TK_LT | TK_LE | TK_GT | TK_GE | TK_NE | TK_EQ
            if !sqlite3_expr_is_vector(e.left()) =>
        {
            if e.op == TK_IS || e.op == TK_ISNOT {
                op = if e.op == TK_IS { TK_NE } else { TK_EQ };
                jump_if_null = SQLITE_NULLEQ;
            }
            let (r1, r2, addr_is_null) = if e.has(EP_Subquery) && jump_if_null != SQLITE_NULLEQ {
                expr_compute_operands(p, e, &mut reg_free1, &mut reg_free2)?
            } else {
                let r1 = sqlite3_expr_code_temp(p, e.left(), &mut reg_free1)?;
                let r2 = sqlite3_expr_code_temp(p, e.right(), &mut reg_free2)?;
                (r1, r2, 0)
            };
            code_compare(
                p,
                e.left(),
                e.right(),
                op,
                r1,
                r2,
                dest,
                jump_if_null,
                e.has(EP_Commuted),
            )?;
            if addr_is_null != 0 {
                if jump_if_null != 0 {
                    p.v.change_p2(addr_is_null, dest);
                } else {
                    p.v.jump_here(addr_is_null);
                }
            }
        }
        TK_ISNULL | TK_NOTNULL => {
            let r1 = sqlite3_expr_code_temp(p, e.left(), &mut reg_free1)?;
            if reg_free1 != 0 {
                vdbe_typeof_column(p, r1);
            }
            p.v.add_op2(op, r1, dest);
        }
        TK_BETWEEN => expr_code_between(p, e, dest, Some(sqlite3_expr_if_false), jump_if_null)?,
        TK_IN => {
            if jump_if_null != 0 {
                sqlite3_expr_code_in(p, e, dest, dest)?;
            } else {
                let dest_if_null = p.make_label();
                sqlite3_expr_code_in(p, e, dest, dest_if_null)?;
                p.resolve_label(dest_if_null);
            }
        }
        _ => {
            if expr_always_false(e) {
                p.v.goto(dest);
            } else if expr_always_true(e) {
                // no-op
            } else {
                let r1 = sqlite3_expr_code_temp(p, e, &mut reg_free1)?;
                p.v.add_op3(OP_IfNot, r1, dest, i32::from(jump_if_null != 0));
            }
        }
    }
    p.release_temp_reg(reg_free1);
    p.release_temp_reg(reg_free2);
    Ok(())
}
