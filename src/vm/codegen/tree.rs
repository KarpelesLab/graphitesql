//! SQLite's parse-tree objects — `Expr`, `ExprList`, `SrcList`, `Select`
//! (sqliteInt.h) — and their construction from graphitesql's AST, which plays
//! the role of parse.y's grammar actions (`sqlite3PExpr`, `sqlite3ExprAlloc`,
//! `sqlite3ExprListAppend`, `sqlite3SrcListAppendFromTerm`, `sqlite3SelectNew`,
//! `binaryToUnaryIfNull`, …).
//!
//! The code generator works only on these structures, exactly as SQLite's
//! does, so ports of expr.c/select.c/where.c read like the C.

use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::schema::Table;
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

// Token codes (parse.h). The values matter: comparison and arithmetic
// opcodes are numerically equal to their token (`OP_Eq == TK_EQ`).
pub const TK_NOT: u8 = 19;
pub const TK_OR: u8 = 43;
pub const TK_AND: u8 = 44;
pub const TK_IS: u8 = 45;
pub const TK_ISNOT: u8 = 46;
pub const TK_BETWEEN: u8 = 49;
pub const TK_IN: u8 = 50;
pub const TK_ISNULL: u8 = 51;
pub const TK_NOTNULL: u8 = 52;
pub const TK_NE: u8 = 53;
pub const TK_EQ: u8 = 54;
pub const TK_GT: u8 = 55;
pub const TK_LE: u8 = 56;
pub const TK_LT: u8 = 57;
pub const TK_GE: u8 = 58;
pub const TK_ID: u8 = 60;
pub const TK_BITAND: u8 = 103;
pub const TK_BITOR: u8 = 104;
pub const TK_LSHIFT: u8 = 105;
pub const TK_RSHIFT: u8 = 106;
pub const TK_PLUS: u8 = 107;
pub const TK_MINUS: u8 = 108;
pub const TK_STAR: u8 = 109;
pub const TK_SLASH: u8 = 110;
pub const TK_REM: u8 = 111;
pub const TK_CONCAT: u8 = 112;
pub const TK_COLLATE: u8 = 114;
pub const TK_BITNOT: u8 = 115;
pub const TK_STRING: u8 = 118;
pub const TK_NULL: u8 = 122;
pub const TK_SELECT: u8 = 139;
pub const TK_FLOAT: u8 = 154;
pub const TK_BLOB: u8 = 155;
pub const TK_INTEGER: u8 = 156;
pub const TK_VARIABLE: u8 = 157;
pub const TK_CASE: u8 = 158;
pub const TK_COLUMN: u8 = 168;
pub const TK_AGG_FUNCTION: u8 = 169;
pub const TK_AGG_COLUMN: u8 = 170;
pub const TK_TRUEFALSE: u8 = 171;
pub const TK_FUNCTION: u8 = 172;
pub const TK_UPLUS: u8 = 173;
pub const TK_UMINUS: u8 = 174;
pub const TK_TRUTH: u8 = 175;
pub const TK_REGISTER: u8 = 176;
pub const TK_VECTOR: u8 = 177;
pub const TK_SELECT_COLUMN: u8 = 178;
pub const TK_IF_NULL_ROW: u8 = 179;
pub const TK_ASTERISK: u8 = 180;
pub const TK_SPAN: u8 = 181;
pub const TK_NULLS: u8 = 83;
pub const TK_CAST: u8 = 36;
pub const TK_EXISTS: u8 = 20;
pub const TK_RAISE: u8 = 72;
pub const TK_ORDER: u8 = 146;
pub const TK_FILTER: u8 = 167;

// Expr.flags (EP_*).
pub const EP_OuterON: u32 = 0x000001;
pub const EP_InnerON: u32 = 0x000002;
pub const EP_Distinct: u32 = 0x000004;
pub const EP_HasFunc: u32 = 0x000008;
pub const EP_Agg: u32 = 0x000010;
pub const EP_FixedCol: u32 = 0x000020;
pub const EP_VarSelect: u32 = 0x000040;
pub const EP_DblQuoted: u32 = 0x000080;
pub const EP_InfixFunc: u32 = 0x000100;
pub const EP_Collate: u32 = 0x000200;
pub const EP_Commuted: u32 = 0x000400;
pub const EP_IntValue: u32 = 0x000800;
pub const EP_xIsSelect: u32 = 0x001000;
pub const EP_Skip: u32 = 0x002000;
pub const EP_Reduced: u32 = 0x004000;
pub const EP_Win: u32 = 0x008000;
pub const EP_TokenOnly: u32 = 0x010000;
pub const EP_IfNullRow: u32 = 0x040000;
pub const EP_Unlikely: u32 = 0x080000;
pub const EP_ConstFunc: u32 = 0x100000;
pub const EP_CanBeNull: u32 = 0x200000;
pub const EP_Subquery: u32 = 0x400000;
pub const EP_Leaf: u32 = 0x800000;
pub const EP_WinFunc: u32 = 0x1000000;
pub const EP_Quoted: u32 = 0x4000000;
pub const EP_IsTrue: u32 = 0x10000000;
pub const EP_IsFalse: u32 = 0x20000000;
/// `EP_Propagate`: properties that propagate from children to parents.
pub const EP_Propagate: u32 = EP_Collate | EP_Subquery | EP_HasFunc;

/// One node of an expression tree (`struct Expr`).
#[derive(Debug, Clone, Default)]
pub struct Expr {
    /// `op`: a `TK_*` code.
    pub op: u8,
    /// `affExpr`: affinity, or `OE_*` for `TK_RAISE`.
    pub aff_expr: u8,
    /// `op2`: secondary operator (`TK_REGISTER`'s original op, `TK_TRUTH`'s
    /// `TK_IS`/`TK_ISNOT`, `OP_Column` p5 flags for `TK_COLUMN`).
    pub op2: u8,
    /// `flags` (`EP_*`).
    pub flags: u32,
    /// `u.zToken`.
    pub u_token: Option<String>,
    /// `u.iValue` when `EP_IntValue`; also the i64 value of a non-EP_IntValue
    /// `TK_INTEGER` (the C code re-parses the token; graphite's parser
    /// already did).
    pub i_value: i64,
    /// Parsed value of a `TK_FLOAT` token (`sqlite3AtoF(zToken)`).
    pub r_value: f64,
    /// Decoded bytes of a `TK_BLOB` literal.
    pub blob: Vec<u8>,
    /// `pLeft`.
    pub p_left: Option<Box<Expr>>,
    /// `pRight`.
    pub p_right: Option<Box<Expr>>,
    /// `x.pList`.
    pub x_list: Option<ExprList>,
    /// `x.pSelect`.
    pub x_select: Option<Box<Select>>,
    /// `iTable`: cursor number (`TK_COLUMN`), register (`TK_REGISTER`), …
    pub i_table: i32,
    /// `iColumn`: column number (-1 = rowid), or variable number.
    pub i_column: i16,
    /// `iAgg`.
    pub i_agg: i16,
    /// `y.pTab` for `TK_COLUMN`.
    pub y_tab: Option<Rc<Table>>,
    /// `y.nReg` for `TK_NULLS`.
    pub y_n_reg: i32,
    /// `w.iJoin` (joins/planner): the right-hand cursor of the join whose
    /// ON/USING clause this node came from (`EP_OuterON`/`EP_InnerON`).
    pub w_i_join: i32,
    // --- aggregates/window functions area (codegen::aggregate, window) ---
    /// `pAggInfo`: 1 + the index of the `AggInfo` (in `Parse::agg`) this
    /// `TK_AGG_COLUMN`/`TK_AGG_FUNCTION` node belongs to; 0 = none.
    pub p_agg_info: u32,
    /// `y.pWin` when `EP_WinFunc`: the window (or FILTER-only window) of a
    /// function call.
    pub y_win: Option<Box<super::window::Window>>,
}

impl Expr {
    /// `ExprHasProperty(p, mask)`.
    pub fn has(&self, mask: u32) -> bool {
        self.flags & mask != 0
    }
    /// `sqlite3ExprAlloc` for a leaf.
    pub fn leaf(op: u8) -> Expr {
        Expr {
            op,
            flags: EP_Leaf,
            i_agg: -1,
            ..Expr::default()
        }
    }
    /// `sqlite3ExprInt32` / an `EP_IntValue` integer.
    pub fn int(v: i32) -> Expr {
        let mut e = Expr::leaf(TK_INTEGER);
        e.flags |= EP_IntValue | EP_TokenOnly | if v != 0 { EP_IsTrue } else { EP_IsFalse };
        e.i_value = v as i64;
        e
    }
    /// `sqlite3PExpr`: an operator node; propagates `EP_Propagate` flags.
    pub fn pexpr(op: u8, l: Option<Expr>, r: Option<Expr>) -> Expr {
        let mut e = Expr {
            op,
            i_agg: -1,
            ..Expr::default()
        };
        e.p_left = l.map(Box::new);
        e.p_right = r.map(Box::new);
        e.set_height_and_flags();
        e
    }
    /// `exprSetHeight` / `sqlite3ExprSetHeightAndFlags`: propagate flags.
    pub fn set_height_and_flags(&mut self) {
        let mut f = 0;
        if let Some(l) = &self.p_left {
            f |= l.flags & EP_Propagate;
        }
        if let Some(r) = &self.p_right {
            f |= r.flags & EP_Propagate;
        }
        if let Some(list) = &self.x_list {
            for it in &list.a {
                f |= it.p_expr.flags & EP_Propagate;
            }
        }
        self.flags |= f;
    }
    /// `pLeft` (panics if absent: callers check the operator first).
    pub fn left(&self) -> &Expr {
        self.p_left
            .as_deref()
            .expect("expression has a left operand")
    }
    /// `pRight`.
    pub fn right(&self) -> &Expr {
        self.p_right
            .as_deref()
            .expect("expression has a right operand")
    }
}

/// `ENAME_NAME`: `zEName` is an AS-name.
pub const ENAME_NAME: u8 = 0;
/// `ENAME_SPAN`: `zEName` is the original expression text.
pub const ENAME_SPAN: u8 = 1;
/// `ENAME_TAB`: `zEName` is `DB.TABLE.NAME` (expanded `*`).
pub const ENAME_TAB: u8 = 2;

/// One item of an `ExprList` (`struct ExprList_item`).
#[derive(Debug, Clone, Default)]
pub struct ExprListItem {
    /// `pExpr`.
    pub p_expr: Expr,
    /// `zEName`.
    pub z_e_name: Option<String>,
    /// `fg.eEName`.
    pub e_e_name: u8,
    /// `fg.sortFlags`.
    pub sort_flags: u8,
    /// `fg.bNulls`: NULLS FIRST/LAST was given.
    pub b_nulls: bool,
    /// `u.x.iOrderByCol`.
    pub i_order_by_col: u16,
    /// `fg.done`.
    pub done: bool,
    /// `fg.reusable` / `u.iConstExprReg` for `Parse.pConstExpr`.
    pub reusable: bool,
    /// `u.iConstExprReg`.
    pub i_const_expr_reg: i32,
}

/// A list of expressions (`struct ExprList`).
#[derive(Debug, Clone, Default)]
pub struct ExprList {
    /// `a[]` (`nExpr` is `a.len()`).
    pub a: Vec<ExprListItem>,
}

impl ExprList {
    /// `sqlite3ExprListAppend`.
    pub fn append(&mut self, e: Expr) {
        self.a.push(ExprListItem {
            p_expr: e,
            ..ExprListItem::default()
        });
    }
    /// `nExpr`.
    pub fn n_expr(&self) -> i32 {
        self.a.len() as i32
    }
}

/// One `FROM` term (`struct SrcItem`).
#[derive(Debug, Clone, Default)]
pub struct SrcItem {
    /// `zName`.
    pub z_name: String,
    /// `zAlias`.
    pub z_alias: Option<String>,
    /// `pSTab`: the resolved table.
    pub p_tab: Option<Rc<Table>>,
    /// `iCursor`.
    pub i_cursor: i32,
    /// `colUsed`: bitmask of columns used (bit 63 = any column >= 63).
    pub col_used: u64,
    /// `fg.notIndexed`.
    pub not_indexed: bool,
    /// `u1.zIndexedBy`.
    pub z_indexed_by: Option<String>,
    /// `fg.jointype` (`JT_*`).
    pub jointype: u8,
    /// `u4.zDatabase`: an explicit schema qualifier (`FROM main.t`).
    pub z_database: Option<String>,
    /// `fg.isUsing` + `u3.pUsing`: the `USING` column names.
    pub using: Option<Vec<String>>,
    /// `fg.isSynthUsing`: `using` was synthesized from `NATURAL`.
    pub is_synth_using: bool,
    /// `u3.pOn`: the `ON` expression (moved into the WHERE clause by
    /// `sqlite3ProcessJoin`).
    pub p_on: Option<Expr>,
    /// `fg.isOn`.
    pub is_on: bool,
}

/// `JT_INNER`: any kind of inner or cross join.
pub const JT_INNER: u8 = 0x01;
/// `JT_CROSS`: explicit use of the CROSS keyword.
pub const JT_CROSS: u8 = 0x02;
/// `JT_NATURAL`.
pub const JT_NATURAL: u8 = 0x04;
/// `JT_LEFT`: left outer join.
pub const JT_LEFT: u8 = 0x08;
/// `JT_RIGHT`: right outer join.
pub const JT_RIGHT: u8 = 0x10;
/// `JT_OUTER`: the OUTER keyword is present.
pub const JT_OUTER: u8 = 0x20;
/// `JT_LTORJ`: one of the LEFT operands of a RIGHT JOIN.
pub const JT_LTORJ: u8 = 0x40;
/// `JT_ERROR`.
pub const JT_ERROR: u8 = 0x80;

/// The `FROM` clause (`struct SrcList`).
#[derive(Debug, Clone, Default)]
pub struct SrcList {
    /// `a[]`.
    pub a: Vec<SrcItem>,
}

/// A `SELECT` (`struct Select`), the parts this port handles.
#[derive(Debug, Clone, Default)]
pub struct Select {
    /// `pEList`: result columns.
    pub p_e_list: ExprList,
    /// `pSrc`.
    pub p_src: SrcList,
    /// `pWhere`.
    pub p_where: Option<Expr>,
    /// `pGroupBy`.
    pub p_group_by: Option<ExprList>,
    /// `pHaving`.
    pub p_having: Option<Expr>,
    /// `pOrderBy`.
    pub p_order_by: Option<ExprList>,
    /// `pLimit` (`TK_LIMIT`: left = limit, right = offset).
    pub p_limit: Option<(Expr, Option<Expr>)>,
    /// `selFlags` (`SF_*`).
    pub sel_flags: u32,
    /// `iLimit` / `iOffset` registers.
    pub i_limit: i32,
    /// `iOffset`.
    pub i_offset: i32,
    // --- SELECT processing (select.c) ---
    /// `op`: `TK_SELECT`, or the compound operator joining this SELECT to
    /// `p_prior` (`TK_UNION`, `TK_ALL`, `TK_EXCEPT`, `TK_INTERSECT`).
    pub op: u8,
    /// `pPrior`: the SELECT to the left of a compound operator.
    pub p_prior: Option<Box<Select>>,
    /// `nSelectRow`: estimated number of result rows (LogEst).
    pub n_select_row: i16,
    // --- aggregates area ---
    /// `selId`: unique identifier number (`++pParse->nSelect`).
    pub sel_id: u32,
}

/// `SF_Distinct`.
pub const SF_Distinct: u32 = 0x0000001;
/// `SF_Aggregate`.
pub const SF_Aggregate: u32 = 0x0000008;
/// `SF_Values`.
pub const SF_Values: u32 = 0x0000200;
/// `SF_MultiValue`.
pub const SF_MultiValue: u32 = 0x0000400;

fn unsupported(what: &'static str) -> Error {
    Error::Unsupported(what)
}

/// Native-stack guard for the code generator's recursive walks over an
/// expression tree (tree building, name resolution, expression codegen).
/// SQLite bounds these recursions only by `SQLITE_MAX_EXPR_DEPTH`, which the
/// parser already enforces; our frames (especially unoptimized) can still
/// exhaust a small host stack first. Past the budget (see
/// `crate::util::stack`) the statement is reported `Unsupported`, so the
/// router hands it to the legacy engine, which applies its own budget —
/// failing cleanly instead of overflowing the native stack.
#[inline]
pub fn check_stack() -> Result<()> {
    crate::util::stack::check().map_err(|_| unsupported("vm: expression nested too deeply"))
}

/// `sqlite3PExprIsNull` (parse.y): `ISNULL`/`NOTNULL` of a literal folds
/// to the integer 0/1.
fn pexpr_is_null(op: u8, left: Expr) -> Expr {
    let mut p = &left;
    while p.op == TK_UPLUS || p.op == TK_UMINUS {
        p = p.left();
    }
    match p.op {
        TK_INTEGER | TK_STRING | TK_FLOAT | TK_BLOB => {
            let mut e = Expr::int(i32::from(op == TK_NOTNULL));
            e.op2 = 1;
            e
        }
        _ => Expr::pexpr(op, Some(left), None),
    }
}

/// Variable-number state for `sqlite3ExprAssignVarNumber` (`Parse.nVar` +
/// `Parse.pVList`).
#[derive(Debug, Clone, Default)]
pub struct VarList {
    /// `nVar`.
    pub n_var: i32,
    /// Names by variable number - 1 (`None` for `?`/`?NNN`).
    pub names: Vec<Option<String>>,
}

impl VarList {
    /// `sqlite3ExprAssignVarNumber`: the number of a parameter.
    pub fn assign(&mut self, p: &crate::sql::token::Param) -> i32 {
        let x = match p {
            crate::sql::token::Param::Anonymous => {
                self.n_var += 1;
                self.n_var
            }
            crate::sql::token::Param::Numbered(n) => {
                let x = *n as i32;
                if x > self.n_var {
                    self.n_var = x;
                }
                x
            }
            crate::sql::token::Param::Named(name) => {
                if let Some(i) = self.names.iter().position(|n| n.as_deref() == Some(name)) {
                    i as i32 + 1
                } else {
                    self.n_var += 1;
                    let x = self.n_var;
                    self.set_name(x, name);
                    x
                }
            }
        };
        if self.names.len() < self.n_var as usize {
            self.names.resize(self.n_var as usize, None);
        }
        x
    }
    fn set_name(&mut self, x: i32, name: &str) {
        if self.names.len() < x as usize {
            self.names.resize(x as usize, None);
        }
        self.names[x as usize - 1] = Some(name.to_string());
    }
}

/// `SQLITE_MAX_FUNCTION_ARG` (`db->aLimit[SQLITE_LIMIT_FUNCTION_ARG]`).
const SQLITE_MAX_FUNCTION_ARG: i32 = 1000;

/// `sqlite3ExprFunction`: a `TK_FUNCTION` node named `name` (as written).
pub fn expr_function(list: Option<ExprList>, name: &str, distinct: bool) -> Result<Expr> {
    if list
        .as_ref()
        .is_some_and(|l| l.n_expr() > SQLITE_MAX_FUNCTION_ARG)
    {
        return Err(Error::Error(alloc::format!(
            "too many arguments on function {name}"
        )));
    }
    let mut e = Expr {
        op: TK_FUNCTION,
        i_agg: -1,
        u_token: Some(name.to_string()),
        x_list: list,
        flags: EP_HasFunc,
        ..Expr::default()
    };
    e.set_height_and_flags();
    if distinct {
        e.flags |= EP_Distinct;
    }
    Ok(e)
}

/// Build an [`Expr`] from an AST expression (the parse.y actions).
///
/// Native-stack note: SQLite builds the tree in its LALR parser, without
/// recursion. Here the single-operand spine of `e` — parentheses, unary
/// operators, `COLLATE`, `CAST`, `ISNULL`/`NOTNULL`, and the *left* operand
/// of binary operators (`a+a+…+a` is left-deep) — is walked iteratively and
/// built bottom-up by `expr_wrap_from_ast`, so only right operands,
/// argument lists and other children recurse. The per-node work lives in
/// separate non-inlined functions so this recursive frame stays small.
pub fn expr_from_ast(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    check_stack()?; // native-stack guard (see `check_stack`)
    let mut spine: Vec<&ast::Expr> = Vec::new();
    let mut cur = e;
    loop {
        match cur {
            A::Paren(inner) => cur = inner,
            A::Unary { expr, .. }
            | A::IsNull { expr, .. }
            | A::Cast { expr, .. }
            | A::Collate { expr, .. } => {
                spine.push(cur);
                cur = expr;
            }
            A::Binary { left, .. } => {
                spine.push(cur);
                cur = left;
            }
            _ => break,
        }
    }
    let mut x = expr_node_from_ast(cur, vars)?;
    while let Some(node) = spine.pop() {
        x = expr_wrap_from_ast(node, x, vars)?;
    }
    Ok(x)
}

/// One spine level of [`expr_from_ast`]: build the node `e` over its
/// already-built operand `x` (the left operand of a binary operator).
#[inline(never)]
fn expr_wrap_from_ast(e: &ast::Expr, x: Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::{BinaryOp as B, Expr as A, UnaryOp as U};
    Ok(match e {
        A::Unary { op, .. } => match op {
            U::Negate => Expr::pexpr(TK_UMINUS, Some(x), None),
            U::Identity => Expr::pexpr(TK_UPLUS, Some(x), None),
            U::Not => Expr::pexpr(TK_NOT, Some(x), None),
            U::BitNot => Expr::pexpr(TK_BITNOT, Some(x), None),
        },
        A::Binary { op, right, .. } => {
            let l = x;
            let r = expr_from_ast(right, vars)?;
            let tk = match op {
                B::Or => TK_OR,
                B::And => TK_AND,
                B::Eq => TK_EQ,
                B::NotEq => TK_NE,
                B::Lt => TK_LT,
                B::LtEq => TK_LE,
                B::Gt => TK_GT,
                B::GtEq => TK_GE,
                B::Is => TK_IS,
                B::IsNot => TK_ISNOT,
                B::Add => TK_PLUS,
                B::Sub => TK_MINUS,
                B::Mul => TK_STAR,
                B::Div => TK_SLASH,
                B::Mod => TK_REM,
                B::Concat => TK_CONCAT,
                B::BitAnd => TK_BITAND,
                B::BitOr => TK_BITOR,
                B::LShift => TK_LSHIFT,
                B::RShift => TK_RSHIFT,
                B::Like | B::Glob => {
                    // `A LIKE B` (likeop): `like(B, A)` with EP_InfixFunc.
                    let name = if matches!(op, B::Like) {
                        "like"
                    } else {
                        "glob"
                    };
                    let mut list = ExprList::default();
                    list.append(r);
                    list.append(l);
                    let mut f = expr_function(Some(list), name, false)?;
                    f.flags |= EP_InfixFunc;
                    return Ok(f);
                }
                B::JsonExtract | B::JsonExtractText => {
                    // `A -> B` (PTR): the function `->`(A, B).
                    let name = if matches!(op, B::JsonExtract) {
                        "->"
                    } else {
                        "->>"
                    };
                    let mut list = ExprList::default();
                    list.append(l);
                    list.append(r);
                    return expr_function(Some(list), name, false);
                }
            };
            // binaryToUnaryIfNull: `x IS NULL` → TK_ISNULL, `x IS NOT NULL`
            // → TK_NOTNULL.
            if (tk == TK_IS || tk == TK_ISNOT) && r.op == TK_NULL {
                let u = if tk == TK_IS { TK_ISNULL } else { TK_NOTNULL };
                return Ok(pexpr_is_null(u, l));
            }
            // sqlite3ExprAnd: an AND with a literal-false operand folds to 0.
            if tk == TK_AND
                && (l.flags | r.flags) & (EP_OuterON | EP_InnerON | EP_IsFalse | EP_HasFunc)
                    == EP_IsFalse
            {
                return Ok(Expr::int(0));
            }
            Expr::pexpr(tk, Some(l), Some(r))
        }
        A::IsNull { negated, .. } => {
            pexpr_is_null(if *negated { TK_NOTNULL } else { TK_ISNULL }, x)
        }
        A::Cast { type_name, .. } => {
            let mut c = Expr::pexpr(TK_CAST, Some(x), None);
            c.u_token = Some(type_name.clone());
            c
        }
        A::Collate { collation, .. } => {
            // sqlite3ExprAddCollateToken
            let mut c = Expr::pexpr(TK_COLLATE, Some(x), None);
            c.u_token = Some(collation.clone());
            c.flags |= EP_Collate | EP_Skip;
            c
        }
        _ => unreachable!("not a spine node"),
    })
}

/// [`expr_from_ast`] for a node that is not on an operand spine.
#[inline(never)]
fn expr_node_from_ast(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::{Expr as A, Literal as L};
    Ok(match e {
        A::Literal(l) => match l {
            L::Null => Expr::leaf(TK_NULL),
            L::Integer(v) => {
                if *v == i64::MIN {
                    // `-9223372036854775808` folded by graphite's parser:
                    // SQLite sees TK_UMINUS over the token 9223372036854775808.
                    let mut i = Expr::leaf(TK_INTEGER);
                    i.i_value = i64::MIN;
                    i.u_token = Some("9223372036854775808".into());
                    Expr::pexpr(TK_UMINUS, Some(i), None)
                } else {
                    let mut i = Expr::leaf(TK_INTEGER);
                    i.i_value = *v;
                    if (0..=i32::MAX as i64).contains(v) {
                        i.flags |= EP_IntValue
                            | EP_TokenOnly
                            | if *v != 0 { EP_IsTrue } else { EP_IsFalse };
                    } else {
                        i.u_token = Some(v.to_string());
                    }
                    i
                }
            }
            L::Real(r) => {
                let mut f = Expr::leaf(TK_FLOAT);
                f.r_value = *r;
                f
            }
            L::Str(s) => {
                let mut f = Expr::leaf(TK_STRING);
                f.u_token = Some(s.clone());
                f
            }
            L::Blob(b) => {
                let mut f = Expr::leaf(TK_BLOB);
                f.blob = b.clone();
                f
            }
            L::Boolean(b) => {
                // `TRUE`/`FALSE` identifiers become TK_TRUEFALSE.
                let mut f = Expr::leaf(TK_TRUEFALSE);
                f.flags |= if *b { EP_IsTrue } else { EP_IsFalse };
                f.u_token = Some(if *b { "true".into() } else { "false".into() });
                f
            }
        },
        A::Parameter(p) => {
            let mut v = Expr::leaf(TK_VARIABLE);
            v.i_column = vars.assign(p) as i16;
            v.u_token = Some("?".into());
            v
        }
        A::Column {
            schema,
            table,
            column,
            quoted,
            ..
        } => {
            // TK_ID / TK_DOT: resolved later by resolve.c.
            let mut c = Expr::leaf(TK_ID);
            c.u_token = Some(column.clone());
            if *quoted {
                c.flags |= EP_DblQuoted;
            }
            if schema.is_some() {
                return Err(unsupported("vm: schema-qualified column"));
            }
            if let Some(t) = table {
                // Store the qualifier on the left (TK_DOT shape).
                let mut q = Expr::leaf(TK_ID);
                q.u_token = Some(t.clone());
                c.p_left = Some(Box::new(q));
            }
            c
        }
        A::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let x = expr_from_ast(expr, vars)?;
            let mut list = ExprList::default();
            list.append(expr_from_ast(low, vars)?);
            list.append(expr_from_ast(high, vars)?);
            let mut b = Expr {
                op: TK_BETWEEN,
                i_agg: -1,
                p_left: Some(Box::new(x)),
                x_list: Some(list),
                ..Expr::default()
            };
            b.set_height_and_flags();
            if *negated {
                Expr::pexpr(TK_NOT, Some(b), None)
            } else {
                b
            }
        }
        A::Case {
            operand,
            when_then,
            else_result,
        } => {
            let mut list = ExprList::default();
            for (w, t) in when_then {
                list.append(expr_from_ast(w, vars)?);
                list.append(expr_from_ast(t, vars)?);
            }
            if let Some(e) = else_result {
                list.append(expr_from_ast(e, vars)?);
            }
            let mut c = Expr {
                op: TK_CASE,
                i_agg: -1,
                p_left: match operand {
                    Some(o) => Some(Box::new(expr_from_ast(o, vars)?)),
                    None => None,
                },
                x_list: Some(list),
                ..Expr::default()
            };
            c.set_height_and_flags();
            c
        }
        A::Function {
            name,
            distinct,
            args,
            star,
            filter,
            order_by,
            over,
            ..
        } => {
            // `idj LP STAR RP` and `idj LP RP` both have no argument list.
            let list = if *star || args.is_empty() {
                None
            } else {
                let mut list = ExprList::default();
                for a in args {
                    list.append(expr_from_ast(a, vars)?);
                }
                Some(list)
            };
            let mut f = expr_function(list, name, *distinct)?;
            // `ORDER BY sortlist` is parsed before `filter_over`.
            let ob = if order_by.is_empty() {
                None
            } else {
                let mut ob = ExprList::default();
                for t in order_by {
                    ob.a.push(sort_item_from_ast(t, vars)?);
                }
                Some(ob)
            };
            if filter.is_some() || over.is_some() {
                let win =
                    super::window::filter_over_from_ast(filter.as_deref(), over.as_ref(), vars)?;
                super::window::sqlite3_window_attach(&mut f, win)?;
            }
            if let Some(ob) = ob {
                expr_add_function_order_by(&mut f, ob)?;
            }
            f
        }
        A::InList {
            expr,
            list,
            negated,
            candidate_affinity,
        } => {
            if candidate_affinity.is_some() {
                return Err(unsupported("vm: router-folded IN (SELECT)"));
            }
            let a = expr_from_ast(expr, vars)?;
            let mut y = ExprList::default();
            for it in list {
                y.append(expr_from_ast(it, vars)?);
            }
            let r = if y.a.is_empty() {
                // `expr1 IN ()` / `expr1 NOT IN ()` simplify to 0 / 1, unless
                // expr1 contains a function (it might be an aggregate).
                let mut pb = Expr::int(i32::from(*negated));
                if !a.has(EP_HasFunc) {
                    pb.op2 = 1;
                    return Ok(pb);
                }
                return Ok(Expr::pexpr(
                    if *negated { TK_OR } else { TK_AND },
                    Some(pb),
                    Some(a),
                ));
            } else if y.a.len() == 1
                && crate::vm::codegen::expr::sqlite3_expr_is_constant(&y.a[0].p_expr)
                && !y.a[0].p_expr.has(EP_Collate)
                && a.op != TK_VECTOR
            {
                let rhs = y.a.pop().expect("one item").p_expr;
                let rhs = Expr::pexpr(TK_UPLUS, Some(rhs), None);
                Expr::pexpr(TK_EQ, Some(a), Some(rhs))
            } else {
                if a.op == TK_VECTOR {
                    // sqlite3ExprListToValues: a VALUES subquery.
                    return Err(unsupported("vm: row-value IN (list)"));
                }
                let mut e = Expr::pexpr(TK_IN, Some(a), None);
                e.x_list = Some(y);
                e.set_height_and_flags();
                e
            };
            if *negated {
                Expr::pexpr(TK_NOT, Some(r), None)
            } else {
                r
            }
        }
        A::RowValue(items) => {
            // `LP nexprlist COMMA expr RP`
            let mut list = ExprList::default();
            for it in items {
                list.append(expr_from_ast(it, vars)?);
            }
            let mut v = Expr::pexpr(TK_VECTOR, None, None);
            for it in &list.a {
                v.flags |= it.p_expr.flags & EP_Propagate;
            }
            v.x_list = Some(list);
            v
        }
        A::Subquery(_) | A::Exists { .. } | A::InSelect { .. } => {
            return Err(unsupported("vm: subqueries"));
        }
        // Spine nodes are built by `expr_wrap_from_ast`.
        A::Paren(_)
        | A::Unary { .. }
        | A::Binary { .. }
        | A::IsNull { .. }
        | A::Cast { .. }
        | A::Collate { .. } => unreachable!("spine node"),
    })
}

/// One `sortlist` item (`sqlite3ExprListSetSortOrder`).
pub fn sort_item_from_ast(t: &ast::OrderTerm, vars: &mut VarList) -> Result<ExprListItem> {
    let e = expr_from_ast(&t.expr, vars)?;
    let i_sort_order: u8 = u8::from(t.descending);
    let mut sort_flags = i_sort_order;
    let mut b_nulls = false;
    if let Some(first) = t.nulls_first {
        b_nulls = true;
        let e_nulls: u8 = if first { 0 } else { 1 };
        if i_sort_order != e_nulls {
            // KEYINFO_ORDER_BIGNULL
            sort_flags |= 0x02;
        }
    }
    Ok(ExprListItem {
        p_expr: e,
        sort_flags,
        b_nulls,
        ..ExprListItem::default()
    })
}

/// `sqlite3ExprAddFunctionOrderBy`: attach `ORDER BY` to an aggregate call
/// as a `TK_ORDER` node in `pLeft`.
fn expr_add_function_order_by(e: &mut Expr, ob: ExprList) -> Result<()> {
    if e.x_list.as_ref().is_none_or(|l| l.a.is_empty()) {
        // Ignore ORDER BY on zero-argument aggregates.
        return Ok(());
    }
    if e.has(EP_WinFunc) && e.y_win.as_ref().is_some_and(|w| w.e_frm_type != TK_FILTER) {
        // sqlite3ExprOrderByAggregateError
        let name = e.u_token.clone().unwrap_or_default();
        return Err(Error::Error(alloc::format!(
            "ORDER BY may not be used with non-aggregate {name}()"
        )));
    }
    if ob.a.len() > 2000 {
        return Err(Error::Error("too many terms in ORDER BY clause".into()));
    }
    let mut o = Expr::leaf(TK_ORDER);
    o.flags = 0;
    o.x_list = Some(ob);
    e.p_left = Some(Box::new(o));
    Ok(())
}
