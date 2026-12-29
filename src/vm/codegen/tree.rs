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
/// `EP_FromDDL`: originates from `sqlite_schema` (a view, trigger or other
/// schema expression): an error found in it carries no source offset.
pub const EP_FromDDL: u32 = 0x40000000;
/// graphitesql's `EP_FromDDL` as `sqlite3FixExpr` sets it: a function call
/// in the body of a view or trigger outside TEMP (which
/// `sqlite3ExprFunctionUsable` checks). The bit is C's `EP_Static`, which
/// has no use here.
pub const EP_FromSchema: u32 = 0x08000000;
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
    // --- subqueries area (expr.c sqlite3CodeSubselect / sqlite3CodeRhsOfIN) ---
    /// `EP_Subrtn` + `y.sub` and the code-generation-time `iTable` of a
    /// `TK_SELECT`/`TK_EXISTS`/`TK_IN` subquery node. The code generator
    /// sees expressions through shared references, so this state lives in
    /// cells (a clone copies it, as `sqlite3ExprDup` copies `y.sub`).
    pub sub: SubrtnState,
    // --- error offsets (resolve.c / printf.c sqlite3RecordErrorOffsetOfExpr) ---
    /// `w.iOfst`: the byte offset of the node's token in the statement text,
    /// set by the parse actions for identifiers and function calls (0 for
    /// nodes SQLite builds without a token, like operators). -1 when this
    /// port does not know the position (graphite's AST carries no span for
    /// the token), which makes an error at this node position-less *and
    /// unknown*, so the connection locates it in the statement text.
    pub w_i_ofst: i32,
    // --- UPDATE row assignments (update.c / sqlite3ExprListAppendVector) ---
    /// A `TK_SELECT_COLUMN` of `SET (a, b) = (SELECT …)`: 1 + the index in
    /// `Parse::upd.row_vectors` of the subquery it reads (C shares the
    /// subquery as the `pLeft` of every column); 0 otherwise.
    pub i_row_vector: u32,
    /// `TK_SELECT_COLUMN` (subqueries area): the key of the `pLeft`
    /// subquery shared by the fields of one vector (C points them all at
    /// one node; see `SubqueryParse::select_cols`); 0 = none.
    pub sel_col_key: u32,
    // like-registration (appended field):
    /// `TK_FUNCTION`: the call resolved to a definition of the connection
    /// (`db->aFunc`, no `SQLITE_FUNC_BUILTIN`), so the walkers that run
    /// without the `Parse` (`exprNodeIsConstantFunction`) must not look its
    /// name up among the built-ins (PRAGMA case_sensitive_like's `like`).
    pub conn_func: bool,
    /// The token form of a `TK_INTEGER` outside the int32 range, a
    /// `TK_FLOAT` or a `TK_BLOB` (`ast::Span::form`): SQLite compares these
    /// by their token text (`u.zToken`); 0 = none.
    pub tok_form: u32,
}

/// `EP_Subrtn` and `Expr.y.sub` (subqueries area).
#[derive(Debug, Clone, Default)]
pub struct SubrtnState {
    /// `EP_Subrtn`: the node has been coded as a subroutine.
    pub done: core::cell::Cell<bool>,
    /// `y.sub.regReturn`.
    pub reg_return: core::cell::Cell<i32>,
    /// `y.sub.iAddr`.
    pub i_addr: core::cell::Cell<i32>,
    /// `iTable` as set by code generation: the result register of a
    /// scalar subquery, or the RHS cursor of an `IN`.
    pub i_table: core::cell::Cell<i32>,
}

impl Expr {
    /// `ExprHasProperty(p, mask)`.
    pub fn has(&self, mask: u32) -> bool {
        self.flags & mask != 0
    }
    /// A copy of this node alone: its children (`pLeft`, `pRight`,
    /// `x.pList`, `x.pSelect`, `y.pWin`) are not copied.
    pub fn shallow_clone(&self) -> Expr {
        Expr {
            op: self.op,
            aff_expr: self.aff_expr,
            op2: self.op2,
            flags: self.flags,
            u_token: self.u_token.clone(),
            i_value: self.i_value,
            r_value: self.r_value,
            blob: self.blob.clone(),
            p_left: None,
            p_right: None,
            x_list: None,
            x_select: None,
            i_table: self.i_table,
            i_column: self.i_column,
            i_agg: self.i_agg,
            y_tab: self.y_tab.clone(),
            y_n_reg: self.y_n_reg,
            w_i_join: self.w_i_join,
            p_agg_info: self.p_agg_info,
            y_win: None,
            sub: self.sub.clone(),
            w_i_ofst: self.w_i_ofst,
            i_row_vector: self.i_row_vector,
            sel_col_key: self.sel_col_key,
            conn_func: self.conn_func,
            tok_form: self.tok_form,
        }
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
    /// `sqlite3ExprAddCollateToken` / `sqlite3ExprAddCollateString`: a
    /// `TK_COLLATE` node over `e`. Like C (which links `pLeft` without
    /// `exprSetHeight`), the node does not take the `EP_HasFunc` of its
    /// operand: a function under a COLLATE leaves the tree above it
    /// without it (so a constant is factored into the initialization code,
    /// not an `OP_Once`), nor its `EP_Subquery` (so a binary operator
    /// whose operand is `(SELECT …) COLLATE x` codes it like a plain value).
    pub fn add_collate(e: Expr, z: &str) -> Expr {
        Expr {
            op: TK_COLLATE,
            i_agg: -1,
            u_token: Some(z.into()),
            flags: EP_Collate | EP_Skip,
            p_left: Some(Box::new(e)),
            ..Expr::default()
        }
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
    // --- nested FROM (codegen::from) ---
    /// `fg.bUsed`: a result column of an SF_NestedFrom subquery that is
    /// referenced.
    pub b_used: bool,
    /// `fg.bUsingTerm`: a `..NAME` term for a USING column of an
    /// SF_NestedFrom subquery.
    pub b_using_term: bool,
    /// `fg.bNoExpand`: an auxiliary term of an SF_NestedFrom subquery that
    /// an outer `*` does not expand.
    pub b_no_expand: bool,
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
    // --- subqueries area (select.c FROM-clause subqueries, views, CTEs) ---
    /// `u4.pSubq->pSelect` (`fg.isSubquery`): the subquery, expanded view or
    /// CTE body this term reads from.
    pub p_select: Option<Box<Select>>,
    /// `u4.pSubq->regReturn`: the co-routine / materialization subroutine
    /// return register.
    pub subq_reg_return: i32,
    /// `u4.pSubq->addrFillSub`: address of the subroutine (0 = not coded).
    pub subq_addr_fill_sub: i32,
    /// `u4.pSubq->regResult`: first register of a co-routine's result row.
    pub subq_reg_result: i32,
    /// `fg.viaCoroutine`.
    pub via_coroutine: bool,
    /// `fg.isMaterialized`.
    pub is_materialized: bool,
    /// `fg.isCorrelated`.
    pub is_correlated: bool,
    /// `fg.isCte` + `u2.pCteUse`.
    pub cte_use: Option<alloc::rc::Rc<core::cell::RefCell<CteUse>>>,
    /// `fg.isRecursive`: the recursive self-reference of a recursive CTE.
    pub is_recursive: bool,
    /// `fg.fromExists`: comes from a `WHERE EXISTS(...)` (existsToJoin).
    pub from_exists: bool,
    /// `fg.notCte`: this item may not match a CTE.
    pub not_cte: bool,
    /// Subqueries area (multi-row VALUES): `u1.nRow`, the number of rows
    /// of the VALUES co-routine this term reads (`N-ROW VALUES CLAUSE`).
    pub values_n_row: u32,
    // -- virtual-table area --
    /// `fg.isTabFunc` + `u1.pFuncArg`: the arguments of a table-valued
    /// function (`FROM json_each(x)`), turned into `hidden_col = arg`
    /// constraints by `sqlite3WhereTabFuncArgs`.
    pub func_args: Option<ExprList>,
    // -- VM-auth (appended field) --
    /// `fg.fixedSchema` + `u4.pSchema`: the database a view or trigger body
    /// fixed this term to (`sqlite3FixSrcList`), reported as the database
    /// of an unreferenced table's `SQLITE_READ`.
    pub fixed_schema: Option<i32>,
}

/// `M10d_Yes`: AS MATERIALIZED.
pub const M10d_Yes: u8 = 0;
/// `M10d_Any`: no hint.
pub const M10d_Any: u8 = 1;
/// `M10d_No`: AS NOT MATERIALIZED.
pub const M10d_No: u8 = 2;

/// `struct CteUse`: information shared by all uses of one CTE.
#[derive(Debug, Clone, Default)]
pub struct CteUse {
    /// `nUse`: number of uses of this CTE.
    pub n_use: i32,
    /// `addrM9e`: start of the subroutine to compute the materialization.
    pub addr_m9e: i32,
    /// `regRtn`: return address register for the subroutine.
    pub reg_rtn: i32,
    /// `iCur`: ephemeral table holding the materialization.
    pub i_cur: i32,
    /// `nRowEst`: estimated number of rows in the table.
    pub n_row_est: i16,
    /// `eM10d`: the `M10d_*` hint.
    pub e_m10d: u8,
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
    // --- subqueries area ---
    /// `pWith`: the WITH clause attached to this select.
    pub p_with: Option<alloc::rc::Rc<With>>,
    // --- window functions area (codegen::window) ---
    /// `pWinDefn`: the WINDOW clause, in source order.
    pub p_win_defn: Vec<super::window::Window>,
    /// `pWin`: identities (`Window::i_win`) of the window functions to
    /// process for this SELECT, head first (`sqlite3WindowLink` prepends).
    pub p_win: Vec<u32>,
    /// The windows of `p_win`, set up by `sqlite3WindowRewrite` (head
    /// first): what `sqlite3WindowCodeInit` / `sqlite3WindowCodeStep` read.
    pub p_win_obj: Vec<super::window::Window>,
}

/// One common table expression (`struct Cte`).
#[derive(Debug, Clone)]
pub struct Cte {
    /// `zName`.
    pub z_name: String,
    /// `pCols`: explicit column names.
    pub p_cols: Option<Vec<String>>,
    /// `pSelect`: the (parsed, unexpanded) body.
    pub p_select: Select,
    /// `eM10d`.
    pub e_m10d: u8,
    /// `pUse`: usage information, shared by every reference.
    pub p_use: core::cell::RefCell<Option<alloc::rc::Rc<core::cell::RefCell<CteUse>>>>,
    /// `zCteErr`: error message for circular references (in use).
    pub z_cte_err: core::cell::Cell<Option<&'static str>>,
}

/// A WITH clause (`struct With`).
#[derive(Debug, Clone, Default)]
pub struct With {
    /// `a[]`.
    pub a: Vec<Cte>,
    /// `bView`: belongs to the outermost SELECT of a view.
    pub b_view: bool,
}

/// `SF_All`: includes the ALL keyword.
pub const SF_All: u32 = 0x0000002;
/// `SF_Resolved`.
pub const SF_Resolved: u32 = 0x0000004;
/// `SF_Expanded`.
pub const SF_Expanded: u32 = 0x0000040;
/// `SF_HasTypeInfo`.
pub const SF_HasTypeInfo: u32 = 0x0000080;
/// `SF_NestedFrom`.
pub const SF_NestedFrom: u32 = 0x0000800;
/// `SF_MinMaxAgg`.
pub const SF_MinMaxAgg: u32 = 0x0001000;
/// `SF_Recursive`: the recursive part of a recursive CTE.
pub const SF_Recursive: u32 = 0x0002000;
/// `SF_ComplexResult`: result contains subquery or function.
pub const SF_ComplexResult: u32 = 0x0040000;
/// `SF_View`: SELECT statement is a view.
pub const SF_View: u32 = 0x0200000;
/// `SF_PushDown`: modified by WHERE-clause push-down.
pub const SF_PushDown: u32 = 0x1000000;
/// `SF_CopyCte`: SELECT statement is a copy of a CTE.
pub const SF_CopyCte: u32 = 0x4000000;
/// `SF_OrderByReqd`: the ORDER BY clause may not be omitted.
pub const SF_OrderByReqd: u32 = 0x8000000;
/// `SF_WinRewrite`: the window-function rewrite has been done.
pub const SF_WinRewrite: u32 = 0x0100000;
/// `SF_MultiPart`: has multiple incompatible PARTITIONs.
pub const SF_MultiPart: u32 = 0x2000000;
/// `SF_UpdateFrom`.
pub const SF_UpdateFrom: u32 = 0x10000000;
/// `SF_Correlated`: references the outer context.
pub const SF_Correlated: u32 = 0x20000000;
/// `SF_ClonedRhsIn`: cloned RHS of an IN operator.
pub const SF_ClonedRhsIn: u32 = 0x0000020;

/// `SF_Distinct`.
pub const SF_Distinct: u32 = 0x0000001;
/// `SF_Aggregate`.
pub const SF_Aggregate: u32 = 0x0000008;
/// `SF_Values`.
pub const SF_Values: u32 = 0x0000200;
/// `SF_MultiValue`.
pub const SF_MultiValue: u32 = 0x0000400;

/// Native-stack guard for the code generator's recursive walks over an
/// expression tree (tree building, name resolution, expression codegen).
/// SQLite bounds these recursions only by `SQLITE_MAX_EXPR_DEPTH`, which the
/// parser already enforces; our frames (especially unoptimized) can still
/// exhaust a small host stack first. Past the budget (see
/// `crate::util::stack`) the statement fails cleanly with
/// `Expression tree is too large (native stack limit reached)` instead of
/// overflowing the native stack.
#[inline]
pub fn check_stack() -> Result<()> {
    crate::util::stack::check()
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
    // --- subqueries area: parser state needed to build subqueries while
    // converting expressions ---
    /// `Parse.nSelect`: `selId` counter.
    pub n_select: u32,
    /// The schema (to parse a subquery's FROM clause).
    pub schema: Option<Rc<crate::vm::schema::VmSchema>>,
    /// Names of the CTEs in scope of the select being parsed (a FROM name
    /// matching one is resolved by `selectExpander`).
    pub cte_names: Vec<String>,
    /// Subqueries area (multi-row VALUES): `pParse->bHasWith`, a CTE name
    /// was parsed earlier in the statement.
    pub b_has_with: bool,
    /// Subqueries area (multi-row VALUES): how `sqlite3MultiValues` may code
    /// a VALUES clause here (`select::MV_*`).
    pub mv_mode: u8,
    /// Subqueries area (multi-row VALUES): the statement's program while
    /// it is parsed, which VALUES co-routines are coded into (the scratch
    /// parses of expression subqueries reach it through here).
    pub main_code: Option<alloc::boxed::Box<super::select::ParseCode>>,
    // --- error offsets ---
    /// The expressions being built come from the schema (a view's SELECT, a
    /// trigger body, a CHECK / DEFAULT / generated / index expression), whose
    /// token positions are not offsets into the statement: nodes are marked
    /// `EP_FromDDL` (as `sqlite3FixExpr` does) instead of taking an offset.
    pub from_ddl: bool,
    // --- schema-shapes area (attached / TEMP databases) ---
    /// `db->aDb[1..]` (TEMP, then the attached databases): `None` is an
    /// empty TEMP only. Kept with the parser state so that sub-parses see
    /// it (see `Parse::db_schema`).
    pub a_db: Option<Rc<Vec<super::VmDb>>>,
    /// While a view or trigger program of database `i` (not TEMP) is coded:
    /// its unqualified table names resolve in that database only
    /// (`sqlite3FixSrcList` fixed them to its schema).
    pub fixed_db: Option<i32>,
    /// Functions area: the application-defined scalar functions registered
    /// on the connection (`db->aFunc`, lowercased names, any arity), which
    /// the VM calls through `FuncHost::call_udf`.
    pub app_funcs: Option<Rc<Vec<String>>>,
    /// The connection's settings for the misc modules (appended): the shell
    /// modules switch, `carray`'s registration.
    pub conn_ext: Option<Rc<crate::vtab::vm_stmt::VmConnExt>>,
    // like-registration (appended field):
    /// `Some(case_sensitive)` once `PRAGMA case_sensitive_like` re-registered
    /// `like` on the connection (`sqlite3RegisterLikeFunctions`), which
    /// `sqlite3_find_function_db` then finds before the built-in.
    pub like_case: Option<bool>,
    /// The connection's registered virtual-table modules (`db->aModule`
    /// beside the VM's own), for `CREATE VIRTUAL TABLE`.
    pub app_modules: Option<Rc<crate::vtab::vm_app::AppModules>>,
    /// The aggregate functions registered on the connection (lowercased
    /// names), which [`super::func::sqlite3_find_function_db`] finds after
    /// the built-ins.
    pub app_aggs: Option<Rc<Vec<String>>>,
    // collation registry (appended field):
    /// The connection's collating sequences (`db->aCollSeq`), which
    /// [`super::Parse::locate_coll_seq`] resolves `COLLATE` names in.
    pub colls: Option<Rc<crate::collation::Collations>>,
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

/// [`expr_from_ast`] for an expression stored in the schema (`EP_FromDDL`:
/// a CHECK / DEFAULT / generated / index expression).
pub fn expr_from_ddl_ast(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    let saved = core::mem::replace(&mut vars.from_ddl, true);
    let r = expr_from_ast(e, vars);
    vars.from_ddl = saved;
    r
}

/// `w.iOfst` of a node built from a token (`tokenExpr`,
/// `sqlite3ExprFunction`): the token's byte offset, or -1 when the AST node
/// has no source span. Schema expressions get `EP_FromDDL` instead.
fn set_token_offset(e: &mut Expr, span: ast::Span, vars: &VarList) {
    if vars.from_ddl {
        e.flags |= EP_FromDDL;
        if vars.fixed_db.is_some() {
            e.flags |= EP_FromSchema;
        }
        return;
    }
    e.w_i_ofst = match span.0 {
        Some((start, _)) => i32::try_from(start).unwrap_or(-1),
        None => -1,
    };
}

/// `expr ::= LP select RP`: a `TK_SELECT` node over the subquery `s`.
pub fn expr_subquery_from_ast(vars: &mut VarList, s: &ast::Select) -> Result<Expr> {
    let sel = crate::vm::codegen::subquery::parse_subselect(vars, s)?;
    Ok(expr_add_select(Expr::pexpr(TK_SELECT, None, None), sel))
}

/// `sqlite3PExprAddSelect`: attach `sel` to `e` (subqueries area).
/// `sqlite3ExprListToValues`: the RHS list of `(a, b) IN ((1, 2), ...)` as
/// a compound of single-row VALUES selects, each item a vector of `n_elem`
/// terms.
fn sqlite3_expr_list_to_values(vars: &mut VarList, n_elem: i32, list: ExprList) -> Result<Select> {
    let mut ret: Option<Select> = None;
    for it in list.a {
        let x = it.p_expr;
        let n_expr_elem = if x.op == TK_VECTOR {
            x.x_list.as_ref().map_or(0, |l| l.n_expr())
        } else {
            1
        };
        if n_expr_elem != n_elem {
            return Err(Error::Error(alloc::format!(
                "IN(...) element has {n_expr_elem} term{} - expected {n_elem}",
                if n_expr_elem > 1 { "s" } else { "" }
            )));
        }
        vars.n_select += 1;
        let mut sel = Select {
            op: TK_SELECT,
            sel_flags: SF_Values,
            p_e_list: x.x_list.unwrap_or_default(),
            sel_id: vars.n_select,
            ..Select::default()
        };
        if let Some(prior) = ret.take() {
            sel.op = crate::vm::codegen::select::TK_ALL;
            sel.p_prior = Some(Box::new(prior));
        }
        ret = Some(sel);
    }
    let mut ret = ret.expect("a non-empty list");
    if ret.p_prior.is_some() {
        ret.sel_flags |= SF_MultiValue;
    }
    Ok(ret)
}

fn expr_add_select(mut e: Expr, sel: Box<Select>) -> Expr {
    e.x_select = Some(sel);
    e.flags |= EP_xIsSelect | EP_Subquery;
    e.set_height_and_flags();
    e
}

/// The offset argument of `lag()` / `lead()` as written: graphite's parser
/// wraps it in a `CASE WHEN CAST(x AS INTEGER) = CAST(x AS REAL) THEN x
/// ELSE 1e15 END` guard, which the code generator removes.
fn unwrap_lag_lead_offset_guard(a: &ast::Expr) -> &ast::Expr {
    match a {
        ast::Expr::Case {
            operand: None,
            when_then,
            else_result: Some(els),
        } if when_then.len() == 1
            && matches!(
                **els,
                ast::Expr::Literal(ast::Literal::Integer(1_000_000_000_000_000), _)
            ) =>
        {
            &when_then[0].1
        }
        _ => a,
    }
}

/// Build an [`Expr`] from an AST expression (the parse.y actions).
///
/// Native-stack note: SQLite builds the tree in its LALR parser, without
/// recursion. Here the single-operand spine of `e` — parentheses, unary
/// operators, `COLLATE`, `CAST`, `ISNULL`/`NOTNULL`, and the *left* operand
/// of binary operators and of BETWEEN (`a+a+…+a` is left-deep) — is walked
/// iteratively and built bottom-up by `expr_wrap_from_ast`, so only right
/// operands, argument lists and other children recurse. The per-node work lives in
/// separate non-inlined functions so this recursive frame stays small.
pub fn expr_from_ast(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    Ok(*expr_from_ast_boxed(e, vars)?)
}

/// The recursive core of [`expr_from_ast`]: the nodes are built on the heap
/// by non-inlined helpers, so that a frame of this recursion holds only
/// pointers (native-stack budget).
fn expr_from_ast_boxed(e: &ast::Expr, vars: &mut VarList) -> Result<Box<Expr>> {
    use ast::Expr as A;
    check_stack()?; // native-stack guard (see `check_stack`)
    let mut spine: Vec<&ast::Expr> = Vec::new();
    let mut cur = e;
    loop {
        match cur {
            A::Paren(inner) => cur = inner,
            // A too-big hex literal (a leaf).
            A::Cast { .. } if crate::sql::parser::hex_carrier(cur).is_some() => break,
            A::Unary { expr, .. }
            | A::IsNull { expr, .. }
            | A::Cast { expr, .. }
            | A::Collate { expr, .. } => {
                spine.push(cur);
                cur = expr;
            }
            A::Binary { left, .. } | A::Between { expr: left, .. } => {
                spine.push(cur);
                cur = left;
            }
            _ => break,
        }
    }
    let mut x = expr_node_boxed(cur, vars)?;
    while let Some(node) = spine.pop() {
        x = match node {
            A::Binary { right, .. } => {
                let r = expr_from_ast_boxed(right, vars)?;
                expr_binary_boxed(node, x, r, vars)?
            }
            _ => expr_wrap_boxed(node, x, vars)?,
        };
    }
    Ok(x)
}

/// [`expr_node_from_ast`] onto the heap.
#[inline(never)]
fn expr_node_boxed(e: &ast::Expr, vars: &mut VarList) -> Result<Box<Expr>> {
    Ok(Box::new(expr_node_from_ast(e, vars)?))
}

/// [`expr_binary_from_ast`] onto the heap.
// The operands stay on the heap between the recursion's frames.
#[allow(clippy::boxed_local)]
#[inline(never)]
fn expr_binary_boxed(
    e: &ast::Expr,
    l: Box<Expr>,
    r: Box<Expr>,
    vars: &VarList,
) -> Result<Box<Expr>> {
    Ok(Box::new(expr_binary_from_ast(e, *l, *r, vars)?))
}

/// [`expr_wrap_from_ast`] onto the heap.
// The operands stay on the heap between the recursion's frames.
#[allow(clippy::boxed_local)]
#[inline(never)]
fn expr_wrap_boxed(e: &ast::Expr, x: Box<Expr>, vars: &mut VarList) -> Result<Box<Expr>> {
    Ok(Box::new(expr_wrap_from_ast(e, *x, vars)?))
}

/// One spine level of [`expr_from_ast`]: build the node `e` over its
/// already-built operand `x` (the left operand of a binary operator).
#[inline(never)]
fn expr_wrap_from_ast(e: &ast::Expr, x: Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::{Expr as A, UnaryOp as U};
    Ok(match e {
        A::Unary { op, .. } => match op {
            U::Negate => Expr::pexpr(TK_UMINUS, Some(x), None),
            U::Identity => Expr::pexpr(TK_UPLUS, Some(x), None),
            U::Not => Expr::pexpr(TK_NOT, Some(x), None),
            U::BitNot => Expr::pexpr(TK_BITNOT, Some(x), None),
        },
        // (A binary operator's right operand is built by the caller.)
        A::Between {
            low, high, negated, ..
        } => {
            let mut list = ExprList::default();
            list.append(expr_from_ast(low, vars)?);
            list.append(expr_from_ast(high, vars)?);
            return Ok(ast_between_finish(Box::new(x), list, *negated));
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
            Expr::add_collate(x, collation)
        }
        _ => unreachable!("not a spine node"),
    })
}

/// The binary-operator node `e` over its built operands `l` and `r`.
#[inline(never)]
fn expr_binary_from_ast(e: &ast::Expr, l: Expr, r: Expr, vars: &VarList) -> Result<Expr> {
    use ast::{BinaryOp as B, Expr as A};
    let A::Binary { op, span, .. } = e else {
        unreachable!("binary")
    };
    Ok({
        {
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
                    // `sqlite3ExprFunction(pParse, pList, &OP, 0)`: at the
                    // operator token.
                    set_token_offset(&mut f, *span, vars);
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
                    let mut f = expr_function(Some(list), name, false)?;
                    set_token_offset(&mut f, *span, vars);
                    return Ok(f);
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
                let mut z = Expr::int(0);
                z.op2 = 1;
                return Ok(z);
            }
            Expr::pexpr(tk, Some(l), Some(r))
        }
    })
}

/// [`expr_from_ast`] for a node that is not on an operand spine.
#[inline(never)]
fn expr_node_from_ast(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    if let Some((msg, ofs)) = crate::sql::parser::hex_carrier(e) {
        // A hex literal too big for 64 bits: TK_INTEGER whose `codeInteger`
        // raises "hex literal too big" (kept as a non-integer constant, so
        // that it never names an ORDER BY column).
        let mut x = Expr::leaf(TK_FLOAT);
        x.r_value = 18446744073709551616.0;
        x.u_token = Some(String::from(msg));
        if vars.from_ddl {
            x.flags |= EP_FromDDL;
        } else {
            x.w_i_ofst = i32::try_from(ofs).unwrap_or(-1);
        }
        return Ok(x);
    }
    if let A::Literal(_, span) | A::Parameter(_, span) = e {
        // A literal or variable token's offset (`tokenExpr`).
        let mut x = expr_literal_from_ast(e, vars)?;
        if x.op == TK_UMINUS {
            // `-9223372036854775808`: the offset is the integer's.
            if let Some(l) = x.p_left.as_deref_mut() {
                set_token_offset(l, *span, vars);
            }
            if vars.from_ddl {
                x.flags |= EP_FromDDL;
            }
        } else {
            set_token_offset(&mut x, *span, vars);
            if matches!(x.op, TK_INTEGER | TK_FLOAT | TK_BLOB) {
                x.tok_form = span.form();
            }
            if x.op == TK_INTEGER && span.0.is_some() && !vars.from_ddl {
                // A token with its offset (sqlite3ExprAlloc: EP_Leaf).
                x.flags = (x.flags & !EP_TokenOnly) | EP_Leaf;
            }
        }
        return Ok(x);
    }
    expr_nonliteral_from_ast(e, vars)
}

/// The literal / parameter half of [`expr_node_from_ast`].
#[inline(never)]
fn expr_literal_from_ast(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::{Expr as A, Literal as L};
    Ok(match e {
        A::Literal(l, _) => match l {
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
        // `#N` of a nested parse (parse.y `expr ::= VARIABLE`): a register.
        A::Parameter(crate::sql::token::Param::Named(z), _)
            if z.starts_with('#') && z.as_bytes().get(1).is_some_and(u8::is_ascii_digit) =>
        {
            let mut r = Expr::leaf(TK_REGISTER);
            r.i_table = z[1..].parse().unwrap_or(0);
            r
        }
        A::Parameter(p, _) => {
            let mut v = Expr::leaf(TK_VARIABLE);
            v.i_column = vars.assign(p) as i16;
            v.u_token = Some("?".into());
            v
        }
        _ => unreachable!("not a literal"),
    })
}

/// [`expr_node_from_ast`] for everything but literals and parameters.
#[inline(never)]
fn expr_nonliteral_from_ast(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    // Each arm is a function of its own, so that the recursion through an
    // operand holds only that arm's locals (native-stack budget).
    match e {
        A::Column { .. } => ast_column_expr(e, vars),
        A::Case { .. } => ast_case_expr(e, vars),
        A::Function { .. } => ast_function_expr(e, vars),
        A::InList { .. } => ast_in_list_expr(e, vars),
        A::RowValue { .. } => ast_row_value_expr(e, vars),
        A::Subquery { .. } => ast_subquery_expr(e, vars),
        A::Exists { .. } => ast_exists_expr(e, vars),
        A::InSelect { .. } => ast_in_select_expr(e, vars),
        A::FalseAnd { .. } => ast_false_and_expr(e, vars),
        A::Literal(_, _) | A::Parameter(_, _) => unreachable!("literal"),
        // Spine nodes are built by `expr_wrap_from_ast`.
        A::Paren(_)
        | A::Unary { .. }
        | A::Binary { .. }
        | A::Between { .. }
        | A::IsNull { .. }
        | A::Cast { .. }
        | A::Collate { .. } => unreachable!("spine node"),
    }
}

/// The `FalseAnd` arm of [`expr_nonliteral_from_ast`]: `sqlite3ExprAnd`
/// deletes both operands once they are parsed, so their parse actions
/// (the `selId`s of their subqueries, the numbers of their parameters)
/// still happen; the node is the integer `0` (`sqlite3ExprAnd`'s
/// `TK_INTEGER "0"`, which is no ORDER BY term number).
#[inline(never)]
fn ast_false_and_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    let ast::Expr::FalseAnd { left, right } = e else {
        unreachable!("FalseAnd")
    };
    drop(expr_from_ast(left, vars)?);
    drop(expr_from_ast(right, vars)?);
    let mut z = Expr::int(0);
    z.op2 = 1;
    Ok(z)
}

/// The `Column` arm of [`expr_nonliteral_from_ast`], in a frame of its own.
#[inline(never)]
fn ast_column_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    let A::Column {
        schema,
        table,
        column,
        quoted,
        span,
    } = e
    else {
        unreachable!("Column")
    };
    Ok({
        // TK_ID / TK_DOT: resolved later by resolve.c.
        let mut c = Expr::leaf(TK_ID);
        c.u_token = Some(column.clone());
        if *quoted {
            c.flags |= EP_DblQuoted;
        }
        // `w.iOfst` (tokenExpr). The span is the column-name token; for
        // `tbl.col` SQLite's TK_DOT has no offset and the error lands on
        // the qualifier token, which the connection finds by stepping back
        // over the `tbl .` tokens (the AST keeps no qualifier span).
        set_token_offset(&mut c, *span, vars);
        if let Some(t) = table {
            // Store the qualifier on the left (TK_DOT shape).
            let mut q = Expr::leaf(TK_ID);
            q.u_token = Some(t.clone());
            q.w_i_ofst = -1;
            if vars.from_ddl {
                q.flags |= EP_FromDDL;
            }
            if let Some(z_db) = schema {
                // `DB.TBL.COL` (TK_DOT over TK_DOT): the database name
                // hangs off the table qualifier.
                let mut d = Expr::leaf(TK_ID);
                d.u_token = Some(z_db.clone());
                d.w_i_ofst = -1;
                if vars.from_ddl {
                    d.flags |= EP_FromDDL;
                }
                q.p_left = Some(Box::new(d));
            }
            c.p_left = Some(Box::new(q));
        }
        c
    })
}

/// The `TK_BETWEEN` node over its built operands.
#[inline(never)]
fn ast_between_finish(x: Box<Expr>, list: ExprList, negated: bool) -> Expr {
    let mut b = Expr {
        op: TK_BETWEEN,
        i_agg: -1,
        p_left: Some(x),
        x_list: Some(list),
        ..Expr::default()
    };
    b.set_height_and_flags();
    if negated {
        Expr::pexpr(TK_NOT, Some(b), None)
    } else {
        b
    }
}

/// The `Case` arm of [`expr_nonliteral_from_ast`], in a frame of its own.
#[inline(never)]
fn ast_case_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    let A::Case {
        operand,
        when_then,
        else_result,
    } = e
    else {
        unreachable!("Case")
    };
    // In source order, as the parser builds them: the operand's subqueries
    // and parameters are numbered before the branches'.
    let p_left = match operand {
        Some(o) => Some(ast_boxed_expr(o, vars)?),
        None => None,
    };
    let mut list = ExprList::default();
    for (w, t) in when_then {
        list.append(expr_from_ast(w, vars)?);
        list.append(expr_from_ast(t, vars)?);
    }
    if let Some(e) = else_result {
        list.append(expr_from_ast(e, vars)?);
    }
    Ok(ast_case_finish(p_left, list))
}

/// [`expr_from_ast`] onto the heap.
#[inline(never)]
fn ast_boxed_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Box<Expr>> {
    Ok(Box::new(expr_from_ast(e, vars)?))
}

/// The `TK_CASE` node of [`ast_case_expr`].
#[inline(never)]
fn ast_case_finish(p_left: Option<Box<Expr>>, list: ExprList) -> Expr {
    let mut c = Expr {
        op: TK_CASE,
        i_agg: -1,
        p_left,
        x_list: Some(list),
        ..Expr::default()
    };
    c.set_height_and_flags();
    c
}

/// The `Function` arm of [`expr_nonliteral_from_ast`], in a frame of its own.
#[inline(never)]
fn ast_function_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    let A::Function {
        name,
        distinct,
        args,
        star,
        filter,
        order_by,
        over,
        span,
    } = e
    else {
        unreachable!("Function")
    };
    if name == "raise" {
        // Triggers area: the parser's canonical form of RAISE(...).
        return super::trigger::raise_from_ast(args, vars);
    }
    // `idj LP STAR RP` and `idj LP RP` both have no argument list.
    let list = if *star || args.is_empty() {
        None
    } else {
        let lag_lead = over.is_some()
            && (name.eq_ignore_ascii_case("lag") || name.eq_ignore_ascii_case("lead"));
        Some(ast_args_expr_list(args, lag_lead, vars)?)
    };
    ast_function_finish(name, *distinct, list, *span, filter, order_by, over, vars)
}

/// The argument list of a function call (`lag` / `lead`: the offset
/// guard of graphite's parser removed from the second argument).
#[inline(never)]
fn ast_args_expr_list(args: &[ast::Expr], lag_lead: bool, vars: &mut VarList) -> Result<ExprList> {
    let mut list = ExprList::default();
    for (i, a) in args.iter().enumerate() {
        let a = if lag_lead && i == 1 {
            unwrap_lag_lead_offset_guard(a)
        } else {
            a
        };
        list.append(expr_from_ast(a, vars)?);
    }
    Ok(list)
}

/// The rest of [`ast_function_expr`], once the arguments are built.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn ast_function_finish(
    name: &str,
    distinct: bool,
    list: Option<ExprList>,
    span: ast::Span,
    filter: &Option<Box<ast::Expr>>,
    order_by: &[ast::OrderTerm],
    over: &Option<ast::WindowSpec>,
    vars: &mut VarList,
) -> Result<Expr> {
    Ok({
        let mut f = expr_function(list, name, distinct)?;
        // `pNew->w.iOfst = pToken->z - pParse->zTail` (sqlite3ExprFunction).
        set_token_offset(&mut f, span, vars);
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
            let win = super::window::filter_over_from_ast(filter.as_deref(), over.as_ref(), vars)?;
            super::window::sqlite3_window_attach(&mut f, win)?;
        }
        if let Some(ob) = ob {
            expr_add_function_order_by(&mut f, ob)?;
        }
        f
    })
}

/// The `InList` arm of [`expr_nonliteral_from_ast`], in a frame of its own.
#[inline(never)]
fn ast_in_list_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    let A::InList {
        expr,
        list,
        negated,
        candidate_affinity,
    } = e
    else {
        unreachable!("InList")
    };
    if candidate_affinity.is_some() {
        // The parser never sets it (it was the deleted tree-walking
        // executor's IN folding).
        return Err(super::internal_error("pre-folded IN (SELECT)"));
    }
    let a = expr_from_ast(expr, vars)?;
    let y = ast_items_expr_list(list, vars)?;
    ast_in_list_finish(a, y, *negated, vars)
}

/// A list of expressions, each built by [`expr_from_ast`].
#[inline(never)]
fn ast_items_expr_list(items: &[ast::Expr], vars: &mut VarList) -> Result<ExprList> {
    let mut y = ExprList::default();
    for it in items {
        y.append(expr_from_ast(it, vars)?);
    }
    Ok(y)
}

/// The rest of [`ast_in_list_expr`], once its operands are built.
#[inline(never)]
fn ast_in_list_finish(a: Expr, mut y: ExprList, negated: bool, vars: &mut VarList) -> Result<Expr> {
    let negated = &negated;
    Ok({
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
        } else if y.a.len() == 1 && y.a[0].p_expr.op == TK_SELECT {
            // `x IN ((SELECT ...))`: the subquery is the RHS.
            let rhs = y.a.pop().expect("one item").p_expr;
            let sel = rhs.x_select.expect("TK_SELECT has a select");
            expr_add_select(Expr::pexpr(TK_IN, Some(a), None), sel)
        } else if a.op == TK_VECTOR {
            // A row-value LHS: the list becomes a VALUES subquery.
            let n_elem = a.x_list.as_ref().map_or(0, |l| l.n_expr());
            let mut sel = sqlite3_expr_list_to_values(vars, n_elem, y)?;
            // parserDoubleLinkSelect
            if sel.p_prior.is_some() {
                let mut cur = Some(&mut sel);
                while let Some(s) = cur {
                    s.sel_flags |= crate::vm::codegen::select::SF_Compound;
                    cur = s.p_prior.as_deref_mut();
                }
            }
            expr_add_select(Expr::pexpr(TK_IN, Some(a), None), Box::new(sel))
        } else {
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
    })
}

/// The `RowValue` arm of [`expr_nonliteral_from_ast`], in a frame of its own.
#[inline(never)]
fn ast_row_value_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    let A::RowValue(items) = e else {
        unreachable!("RowValue")
    };
    Ok({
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
    })
}

/// The `Subquery` arm of [`expr_nonliteral_from_ast`], in a frame of its own.
#[inline(never)]
fn ast_subquery_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    let A::Subquery(sub) = e else {
        unreachable!("Subquery")
    };
    Ok({
        // `expr ::= LP select RP`
        let sel = crate::vm::codegen::subquery::parse_subselect(vars, sub)?;
        expr_add_select(Expr::pexpr(TK_SELECT, None, None), sel)
    })
}

/// The `Exists` arm of [`expr_nonliteral_from_ast`], in a frame of its own.
#[inline(never)]
fn ast_exists_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    let A::Exists { select, negated } = e else {
        unreachable!("Exists")
    };
    Ok({
        // `expr ::= EXISTS LP select RP` (NOT EXISTS is a TK_NOT).
        let sel = crate::vm::codegen::subquery::parse_subselect(vars, select)?;
        let e = expr_add_select(Expr::pexpr(TK_EXISTS, None, None), sel);
        if *negated {
            Expr::pexpr(TK_NOT, Some(e), None)
        } else {
            e
        }
    })
}

/// The `InSelect` arm of [`expr_nonliteral_from_ast`], in a frame of its own.
#[inline(never)]
fn ast_in_select_expr(e: &ast::Expr, vars: &mut VarList) -> Result<Expr> {
    use ast::Expr as A;
    let A::InSelect {
        expr,
        select,
        negated,
    } = e
    else {
        unreachable!("InSelect")
    };
    Ok({
        // `expr ::= expr in_op LP select RP`
        let a = expr_from_ast(expr, vars)?;
        let sel = crate::vm::codegen::subquery::parse_subselect(vars, select)?;
        let e = expr_add_select(Expr::pexpr(TK_IN, Some(a), None), sel);
        if *negated {
            Expr::pexpr(TK_NOT, Some(e), None)
        } else {
            e
        }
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
