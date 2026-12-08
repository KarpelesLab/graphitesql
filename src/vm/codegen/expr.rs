//! Expression code generation (expr.c).
//!
//! Ports `sqlite3ExprCodeTarget` and its helpers. Each function names its C
//! counterpart; an expression form not ported yet returns `Unsupported`.

use super::Parse;
use super::tree::*;
use crate::error::{Error, Result};
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::mem::{MEM_INT, MEM_NULL, MEM_REAL, MEM_STR, Mem};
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

/// `sqlite3ExprSkipCollateAndLikely` (no `likely()` yet: functions are not
/// ported).
pub fn sqlite3_expr_skip_collate_and_likely(mut e: &Expr) -> &Expr {
    while e.has(EP_Skip | EP_Unlikely) {
        if e.op == TK_COLLATE {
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
        if op == TK_CAST {
            return sqlite3_affinity_type(e.u_token.as_deref().unwrap_or("")).0;
        }
        if op == TK_VECTOR {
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
pub fn sqlite3_expr_coll_seq(_p: &Parse, e: &Expr) -> Result<Option<CollSeq>> {
    let mut cur = Some(e);
    let mut coll: Option<CollSeq> = None;
    while let Some(p) = cur {
        let mut op = p.op;
        if op == TK_REGISTER {
            op = p.op2;
        }
        if (op == TK_AGG_COLUMN && p.y_tab.is_some()) || op == TK_COLUMN {
            if p.i_column >= 0
                && let Some(t) = &p.y_tab
            {
                let z = t.a_col[p.i_column as usize].z_coll.as_deref();
                coll = Some(match z {
                    Some(z) => sqlite3_locate_coll_seq(z)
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
        if op == TK_VECTOR {
            cur = p.x_list.as_ref().map(|l| &l.a[0].p_expr);
            continue;
        }
        if op == TK_COLLATE {
            let z = p.u_token.as_deref().unwrap_or("");
            coll = Some(
                sqlite3_locate_coll_seq(z)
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
    let p4 = if is_commuted {
        sqlite3_binary_compare_coll_seq(p, right, Some(left))?
    } else {
        sqlite3_binary_compare_coll_seq(p, left, Some(right))?
    };
    let p5 = binary_compare_p5(left, right, jump_if_null);
    let addr =
        p.v.add_op4(opcode, in2, dest, in1, p4.map_or(P4::NotUsed, P4::CollSeq));
    p.v.change_p5(p5 as u16);
    Ok(addr)
}

/// `sqlite3ExprIsVector` (vectors are not ported: always false).
pub fn sqlite3_expr_is_vector(e: &Expr) -> bool {
    e.op == TK_VECTOR
}

/// `exprNodeIsConstant` walk for `eCode` 1 (`sqlite3ExprIsConstant`) and 2
/// (`sqlite3ExprIsConstantNotJoin`).
fn expr_is_const(e: &Expr, e_code: u8) -> bool {
    if e_code == 2 && e.has(EP_OuterON) {
        return false;
    }
    match e.op {
        TK_FUNCTION => return false,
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
        return 2;
    }
    if a.op == TK_NULL {
        return 0;
    }
    match a.op {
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

/// `sqlite3ValueFromExpr` for a column `DEFAULT` (literals only), with the
/// column affinity applied. `Ok(None)` when no value can be computed.
fn value_from_expr(e: &crate::sql::ast::Expr, aff: u8) -> Result<Option<Mem>> {
    use crate::sql::ast::{Expr as A, Literal as L, UnaryOp as U};
    let (lit, neg) = match e {
        A::Literal(l) => (l, false),
        A::Paren(inner) => return value_from_expr(inner, aff),
        A::Unary {
            op: U::Negate,
            expr,
        } => match &**expr {
            A::Literal(l @ (L::Integer(_) | L::Real(_))) => (l, true),
            _ => return Err(Error::Unsupported("vm: non-literal column DEFAULT")),
        },
        _ => return Err(Error::Unsupported("vm: non-literal column DEFAULT")),
    };
    let mut m = Mem::default();
    match lit {
        L::Null => m.flags = MEM_NULL,
        L::Integer(i) => {
            if aff == SQLITE_AFF_TEXT || aff == SQLITE_AFF_REAL {
                return Err(Error::Unsupported("vm: DEFAULT affinity conversion"));
            }
            m.flags = MEM_INT;
            m.i = if neg { i.wrapping_neg() } else { *i };
        }
        L::Real(r) => {
            if aff == SQLITE_AFF_TEXT || aff == SQLITE_AFF_INTEGER || aff == SQLITE_AFF_NUMERIC {
                return Err(Error::Unsupported("vm: DEFAULT affinity conversion"));
            }
            m.flags = MEM_REAL;
            m.r = if neg { -r } else { *r };
        }
        L::Str(s) => {
            if aff >= SQLITE_AFF_NUMERIC {
                return Err(Error::Unsupported("vm: DEFAULT affinity conversion"));
            }
            m.flags = MEM_STR;
            m.z = s.as_bytes().to_vec();
        }
        L::Blob(_) | L::Boolean(_) => {
            return Err(Error::Unsupported("vm: DEFAULT blob/boolean"));
        }
    }
    Ok(Some(m))
}

/// `sqlite3ColumnDefault`.
pub fn sqlite3_column_default(p: &mut Parse, tab: &Table, i: usize, i_reg: i32) -> Result<()> {
    let col = &tab.a_col[i];
    if let Some(d) = &col.default
        && let Some(m) = value_from_expr(d, col.affinity)?
    {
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
    } else {
        if tab.a_col[i_col as usize].col_flags & COLFLAG_VIRTUAL != 0 || !tab.has_rowid() {
            return Err(Error::Unsupported("vm: generated / WITHOUT ROWID columns"));
        }
        p.v.add_op3(OP_Column, i_tab_cur, i_col, reg_out);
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
        let mut reg_free1 = 0;
        let mut reg_free2 = 0;
        let mut in_reg = target;
        match op {
            TK_COLUMN => {
                let i_tab = x.i_table;
                if x.has(EP_FixedCol) {
                    return Err(Error::Unsupported("vm: EP_FixedCol"));
                }
                if i_tab < 0 {
                    if p.i_self_tab < 0 {
                        let tab = x.y_tab.clone().expect("column has table");
                        let i_col = x.i_column as i32;
                        if i_col < 0 {
                            return Ok(-1 - p.i_self_tab);
                        }
                        let col = &tab.a_col[i_col as usize];
                        if col.col_flags & COLFLAG_GENERATED != 0 {
                            return Err(Error::Unsupported("vm: generated columns"));
                        }
                        let i_src = i_col - p.i_self_tab;
                        if col.affinity == SQLITE_AFF_REAL {
                            p.v.add_op2(OP_SCopy, i_src, target);
                            p.v.add_op1(OP_RealAffinity, target);
                            return Ok(target);
                        }
                        return Ok(i_src);
                    }
                    return Err(Error::Unsupported("vm: index-expression self reference"));
                }
                let tab = x.y_tab.clone().expect("column has table");
                return sqlite3_expr_code_get_column(
                    p,
                    &tab,
                    x.i_column as i32,
                    i_tab,
                    target,
                    x.op2,
                );
            }
            TK_INTEGER => {
                code_integer(p, x, false, target);
                return Ok(target);
            }
            TK_TRUEFALSE => {
                p.v.add_op2(OP_Integer, i32::from(sqlite3_expr_truth_value(x)), target);
                return Ok(target);
            }
            TK_FLOAT => {
                code_real(p, x.r_value, false, target);
                return Ok(target);
            }
            TK_STRING => {
                let z = x.u_token.clone().unwrap_or_default();
                p.v.load_string(target, &z);
                return Ok(target);
            }
            TK_NULLS => {
                p.v.add_op3(OP_Null, 0, target, target + x.y_n_reg - 1);
                return Ok(target);
            }
            TK_BLOB => {
                let n = x.blob.len() as i32;
                p.v.add_op4(OP_Blob, n, target, 0, P4::Dynamic(x.blob.clone()));
                return Ok(target);
            }
            TK_VARIABLE => {
                p.v.add_op2(OP_Variable, x.i_column as i32, target);
                return Ok(target);
            }
            TK_REGISTER => return Ok(x.i_table),
            TK_CAST => {
                sqlite3_expr_code(p, x.left(), target)?;
                let aff = sqlite3_affinity_type(x.u_token.as_deref().unwrap_or("")).0;
                p.v.add_op2(OP_Cast, target, aff as i32);
                return Ok(in_reg);
            }
            TK_IS | TK_ISNOT | TK_LT | TK_LE | TK_GT | TK_GE | TK_NE | TK_EQ => {
                let (op, p5) = match op {
                    TK_IS => (TK_EQ, SQLITE_NULLEQ),
                    TK_ISNOT => (TK_NE, SQLITE_NULLEQ),
                    o => (o, 0),
                };
                let left = x.left();
                if sqlite3_expr_is_vector(left) {
                    return Err(Error::Unsupported("vm: vector comparison"));
                }
                if x.has(EP_Subquery) && p5 != SQLITE_NULLEQ {
                    return Err(Error::Unsupported("vm: subquery operands"));
                }
                let r1 = sqlite3_expr_code_temp(p, left, &mut reg_free1)?;
                let r2 = sqlite3_expr_code_temp(p, x.right(), &mut reg_free2)?;
                p.v.add_op2(OP_Integer, 1, in_reg);
                let dest = p.v.current_addr() + 2;
                code_compare(p, left, x.right(), op, r1, r2, dest, p5, x.has(EP_Commuted))?;
                if p5 == SQLITE_NULLEQ {
                    p.v.add_op2(OP_Integer, 0, in_reg);
                } else {
                    p.v.add_op3(OP_ZeroOrNull, r1, in_reg, r2);
                }
            }
            TK_AND | TK_OR => {
                in_reg = expr_code_target_and_or(p, x, target, &mut reg_free1)?;
            }
            TK_PLUS | TK_STAR | TK_MINUS | TK_REM | TK_BITAND | TK_BITOR | TK_SLASH | TK_LSHIFT
            | TK_RSHIFT | TK_CONCAT => {
                if x.has(EP_Subquery) {
                    return Err(Error::Unsupported("vm: subquery operands"));
                }
                let r1 = sqlite3_expr_code_temp(p, x.left(), &mut reg_free1)?;
                let r2 = sqlite3_expr_code_temp(p, x.right(), &mut reg_free2)?;
                p.v.add_op3(op, r2, r1, target);
            }
            TK_UMINUS => {
                let left = x.left();
                if left.op == TK_INTEGER {
                    code_integer(p, left, true, target);
                    return Ok(target);
                } else if left.op == TK_FLOAT {
                    code_real(p, left.r_value, true, target);
                    return Ok(target);
                } else {
                    let zero = Expr::int(0);
                    let r1 = sqlite3_expr_code_temp(p, &zero, &mut reg_free1)?;
                    let r2 = sqlite3_expr_code_temp(p, left, &mut reg_free2)?;
                    p.v.add_op3(OP_Subtract, r2, r1, target);
                }
            }
            TK_BITNOT | TK_NOT => {
                let r1 = sqlite3_expr_code_temp(p, x.left(), &mut reg_free1)?;
                p.v.add_op2(op, r1, in_reg);
            }
            TK_TRUTH => {
                let r1 = sqlite3_expr_code_temp(p, x.left(), &mut reg_free1)?;
                let is_true = sqlite3_expr_truth_value(x.right());
                let b_normal = x.op2 == TK_IS;
                p.v.add_op4_int(
                    OP_IsTrue,
                    r1,
                    in_reg,
                    i32::from(!is_true),
                    i32::from(is_true ^ b_normal),
                );
            }
            TK_ISNULL | TK_NOTNULL => {
                p.v.add_op2(OP_Integer, 1, target);
                let r1 = sqlite3_expr_code_temp(p, x.left(), &mut reg_free1)?;
                let addr = p.v.add_op1(op, r1);
                p.v.add_op2(OP_Integer, 0, target);
                p.v.jump_here(addr);
            }
            TK_BETWEEN => {
                expr_code_between(p, x, target, None, 0)?;
                return Ok(target);
            }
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
            TK_CASE => {
                expr_code_case(p, x, target)?;
            }
            TK_NULL => {
                p.v.add_op2(OP_Null, 0, target);
                return Ok(target);
            }
            _ => return Err(Error::Unsupported("vm: expression form not ported")),
        }
        p.release_temp_reg(reg_free1);
        p.release_temp_reg(reg_free2);
        return Ok(in_reg);
    }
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
        let test = match &mut op_compare {
            Some(c) => {
                c.p_right = Some(Box::new(list.a[i].p_expr.clone()));
                c.clone()
            }
            None => list.a[i].p_expr.clone(),
        };
        let next_case = p.make_label();
        sqlite3_expr_if_false(p, &test, next_case, SQLITE_JUMPIFNULL)?;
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

/// `exprCodeVector` (scalars only).
fn expr_code_vector(p: &mut Parse, e: &Expr, pi_freeable: &mut i32) -> Result<i32> {
    if sqlite3_expr_is_vector(e) {
        return Err(Error::Unsupported("vm: vectors"));
    }
    sqlite3_expr_code_temp(p, e, pi_freeable)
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
        sqlite3_expr_code_run_just_once(p, e, -1)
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
    let list = e.x_list.as_ref().expect("BETWEEN list");
    let mut del = e.left().clone();
    let mut reg_free1 = 0;
    let r = expr_code_vector(p, &del, &mut reg_free1)?;
    sqlite3_expr_to_register(&mut del, r);
    if x_jump.is_none() {
        del.flags |= EP_OuterON;
    }
    let comp_left = Expr {
        op: TK_GE,
        p_left: Some(Box::new(del.clone())),
        p_right: Some(Box::new(list.a[0].p_expr.clone())),
        i_agg: -1,
        ..Expr::default()
    };
    let comp_right = Expr {
        op: TK_LE,
        p_left: Some(Box::new(del)),
        p_right: Some(Box::new(list.a[1].p_expr.clone())),
        i_agg: -1,
        ..Expr::default()
    };
    let expr_and = Expr {
        op: TK_AND,
        p_left: Some(Box::new(comp_left)),
        p_right: Some(Box::new(comp_right)),
        i_agg: -1,
        ..Expr::default()
    };
    match x_jump {
        Some(f) => f(p, &expr_and, dest, jump_if_null)?,
        None => {
            sqlite3_expr_code_target(p, Some(&expr_and), dest)?;
        }
    }
    p.release_temp_reg(reg_free1);
    Ok(())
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
            if e.has(EP_Subquery) && jump_if_null != SQLITE_NULLEQ {
                return Err(Error::Unsupported("vm: subquery operands"));
            }
            let r1 = sqlite3_expr_code_temp(p, e.left(), &mut reg_free1)?;
            let r2 = sqlite3_expr_code_temp(p, e.right(), &mut reg_free2)?;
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
        }
        TK_ISNULL | TK_NOTNULL => {
            let r1 = sqlite3_expr_code_temp(p, e.left(), &mut reg_free1)?;
            if reg_free1 != 0 {
                vdbe_typeof_column(p, r1);
            }
            p.v.add_op2(op, r1, dest);
        }
        TK_BETWEEN => expr_code_between(p, e, dest, Some(sqlite3_expr_if_true), jump_if_null)?,
        TK_IN => return Err(Error::Unsupported("vm: IN")),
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
            if e.has(EP_Subquery) && jump_if_null != SQLITE_NULLEQ {
                return Err(Error::Unsupported("vm: subquery operands"));
            }
            let r1 = sqlite3_expr_code_temp(p, e.left(), &mut reg_free1)?;
            let r2 = sqlite3_expr_code_temp(p, e.right(), &mut reg_free2)?;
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
        }
        TK_ISNULL | TK_NOTNULL => {
            let r1 = sqlite3_expr_code_temp(p, e.left(), &mut reg_free1)?;
            if reg_free1 != 0 {
                vdbe_typeof_column(p, r1);
            }
            p.v.add_op2(op, r1, dest);
        }
        TK_BETWEEN => expr_code_between(p, e, dest, Some(sqlite3_expr_if_false), jump_if_null)?,
        TK_IN => return Err(Error::Unsupported("vm: IN")),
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
