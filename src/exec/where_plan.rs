//! SQLite's join planner, ported for inner joins of plain rowid tables.
//!
//! The tree-walker historically materialized every joined table and folded the
//! joins in declaration order (with a few seek special cases), so a join whose
//! selective constraint sits on a later table (`… FROM a, b, c WHERE c.x
//! BETWEEN ?1 AND ?2 AND …`) read every row of `a` first. SQLite instead builds a
//! set of candidate access paths per table (`whereLoopAddBtree` /
//! `whereLoopAddBtreeIndex` in `where.c`) and picks the cheapest nesting order
//! (`wherePathSolver`), then streams the nested loops with per-row seeks
//! (`wherecode.c`).
//!
//! This module is a faithful port of that cost model for the subset of queries
//! it accepts (see [`Connection::plan_inner_join`]): the same WHERE-term analysis
//! (`exprAnalyze`, including commuted copies, `BETWEEN` virtual terms,
//! transitive equivalence classes and constant propagation), the same LogEst
//! default statistics (`sqlite3DefaultRowEst`, row-width estimates), the same
//! loop pruning (`whereLoopInsert`) and the same N-best path search. Choosing the
//! *same* plan as SQLite matters beyond speed: an unordered join emits its rows
//! in nested-loop order, so only SQLite's plan reproduces SQLite's row order.
//! Whenever a query uses a feature the port does not model (OR terms, `IN`,
//! `IS`, subqueries, `sqlite_stat1` data, partial/expression indexes, …) the
//! planner declines and the caller keeps the historical path.
//!
//! [`super::nested_join`] executes the chosen plan.

use super::{Connection, DbRef, IndexMeta, TableMeta, est_log, logest, logest_add};
use crate::exec::eval::{self, Affinity, ColumnInfo, EvalCtx, Params};
use crate::sql::ast::{BinaryOp, Expr, JoinKind, Literal, ResultColumn, Select, UnaryOp};
use crate::value::{Collation, Value};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// SQLite's `LogEst`: `10*log2(x)`.
pub(super) type LogEst = i16;

// WhereTerm.eOperator bits (`WO_*`).
const WO_EQ: u16 = 0x0002;
const WO_LT: u16 = 0x0004;
const WO_LE: u16 = 0x0008;
const WO_GT: u16 = 0x0010;
const WO_GE: u16 = 0x0020;
const WO_EQUIV: u16 = 0x0800;
const WO_ALL: u16 = 0x3fff;
const WO_RANGE: u16 = WO_LT | WO_LE | WO_GT | WO_GE;

// WhereLoop.wsFlags bits (`WHERE_*`).
const WHERE_COLUMN_EQ: u32 = 0x0000_0001;
const WHERE_COLUMN_RANGE: u32 = 0x0000_0002;
const WHERE_TOP_LIMIT: u32 = 0x0000_0010;
const WHERE_BTM_LIMIT: u32 = 0x0000_0020;
const WHERE_IDX_ONLY: u32 = 0x0000_0040;
const WHERE_IPK: u32 = 0x0000_0100;
const WHERE_INDEXED: u32 = 0x0000_0200;
const WHERE_ONEROW: u32 = 0x0000_1000;
const WHERE_AUTO_INDEX: u32 = 0x0000_4000;
const WHERE_UNQ_WANTED: u32 = 0x0001_0000;
const WHERE_TRANSCONS: u32 = 0x0020_0000;

/// SQLite affinity codes, ordered as SQLite orders them (`SQLITE_AFF_NONE` <
/// `BLOB` < `TEXT` < `NUMERIC` < `INTEGER` < `REAL`). "No affinity" (a literal)
/// is represented as `None`, which behaves like SQLite's `0` everywhere it is
/// compared below.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Aff {
    None,
    Blob,
    Text,
    Numeric,
    Integer,
    Real,
}

impl Aff {
    fn of(a: Affinity) -> Aff {
        match a {
            Affinity::Blob => Aff::Blob,
            Affinity::Text => Aff::Text,
            Affinity::Numeric => Aff::Numeric,
            Affinity::Integer => Aff::Integer,
            Affinity::Real => Aff::Real,
        }
    }
    fn numeric(self) -> bool {
        self >= Aff::Numeric
    }
    /// Back to the executor's `Option<Affinity>` (`None` = no affinity).
    fn to_eval(self) -> Option<Affinity> {
        match self {
            Aff::None => None,
            Aff::Blob => Some(Affinity::Blob),
            Aff::Text => Some(Affinity::Text),
            Aff::Numeric => Some(Affinity::Numeric),
            Aff::Integer => Some(Affinity::Integer),
            Aff::Real => Some(Affinity::Real),
        }
    }
}

/// `sqlite3CompareAffinity(pExpr, aff2)` given `aff1 = sqlite3ExprAffinity(pExpr)`.
fn compare_affinity(aff1: Aff, aff2: Aff) -> Aff {
    if aff1 > Aff::None && aff2 > Aff::None {
        if aff1.numeric() || aff2.numeric() {
            Aff::Numeric
        } else {
            Aff::Blob
        }
    } else if aff1 <= Aff::None {
        aff2
    } else {
        aff1
    }
}

/// `sqlite3IndexAffinityOk`: can an index column of affinity `idx` serve a
/// comparison whose comparison affinity is `cmp`?
fn index_affinity_ok(cmp: Aff, idx: Aff) -> bool {
    if cmp < Aff::Text {
        true
    } else if cmp == Aff::Text {
        idx == Aff::Text
    } else {
        idx.numeric()
    }
}

/// A column of a FROM table: `(table, column)`, column `-1` for the rowid
/// (both a rowid alias and the INTEGER PRIMARY KEY column, as in SQLite).
type ColRef = (usize, i32);

/// One FROM-clause table as the planner sees it.
pub(super) struct PTable {
    /// The name the query qualifies this table's columns with (alias or name).
    pub qual: String,
    pub meta: Rc<TableMeta>,
    /// The table's indexes in SQLite's `pTab->pIndex` order.
    pub indexes: Vec<PIndex>,
    /// `szTabRow`.
    sz_tab_row: LogEst,
    /// `colUsed`.
    pub(super) col_used: u64,
    /// The first slot of this table's columns in the combined join row.
    pub off: usize,
    /// The slot of the table's hidden rowid column, when the query references
    /// a table-qualified rowid (`t.rowid`).
    pub rowid_slot: Option<usize>,
}

/// One index of a [`PTable`].
pub(super) struct PIndex {
    pub meta: IndexMeta,
    /// `aiRowLogEst[0..=nKeyCol+1]`.
    row_est: Vec<LogEst>,
    /// `szIdxRow`.
    sz_idx_row: LogEst,
    /// `colNotIdxed`.
    col_not_idxed: u64,
    /// The column affinity of each key column.
    col_aff: Vec<Aff>,
}

impl PIndex {
    fn n_key_col(&self) -> usize {
        self.meta.cols.len()
    }
    /// `aiColumn[j]`: the table column of index column `j`, `-1` for the
    /// trailing rowid.
    fn column(&self, j: usize) -> i32 {
        self.meta.cols.get(j).map_or(-1, |&c| c as i32)
    }
}

/// A comparison operator in a WHERE term, after any commuting.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum CmpOp {
    Eq,
    Lt,
    Le,
    Gt,
    Ge,
}

impl CmpOp {
    fn mask(self) -> u16 {
        match self {
            CmpOp::Eq => WO_EQ,
            CmpOp::Lt => WO_LT,
            CmpOp::Le => WO_LE,
            CmpOp::Gt => WO_GT,
            CmpOp::Ge => WO_GE,
        }
    }
    fn commute(self) -> CmpOp {
        match self {
            CmpOp::Eq => CmpOp::Eq,
            CmpOp::Lt => CmpOp::Gt,
            CmpOp::Le => CmpOp::Ge,
            CmpOp::Gt => CmpOp::Lt,
            CmpOp::Ge => CmpOp::Le,
        }
    }
    pub(super) fn from_binary(op: BinaryOp) -> Option<CmpOp> {
        Some(match op {
            BinaryOp::Eq => CmpOp::Eq,
            BinaryOp::Lt => CmpOp::Lt,
            BinaryOp::LtEq => CmpOp::Le,
            BinaryOp::Gt => CmpOp::Gt,
            BinaryOp::GtEq => CmpOp::Ge,
            _ => return None,
        })
    }
}

/// A `WhereTerm`.
struct Term<'a> {
    /// Original (non-virtual) term: its conjunct index. Virtual terms carry
    /// their parent's conjunct index.
    virt: bool,
    parent: Option<usize>,
    left: Option<ColRef>,
    e_op: u16,
    prereq_right: u64,
    prereq_all: u64,
    /// The comparison after commuting so that `lhs` is the indexed column:
    /// `lhs op rhs`. `None` for an opaque term.
    op: Option<CmpOp>,
    rhs: Option<&'a Expr>,
    /// `whereRightSubexprIsColumn`: the right operand as a (non-fixed) column.
    right_col: Option<ColRef>,
    /// `sqlite3ExprCompareCollSeq` of the comparison.
    coll: Collation,
    /// `comparisonAffinity` of the comparison.
    cmp_aff: Aff,
    /// The affinity of `lhs` / `rhs` (`sqlite3ExprAffinity`).
    lhs_aff: Aff,
    rhs_aff: Aff,
    /// For the `x==EXPR` output heuristic: `EXPR` is an integer in `-1..=1`.
    rhs_small_int: bool,
    /// For an infix `LIKE`/`GLOB` opaque term: `estLikePatternLength`.
    like_len: Option<i32>,
    /// `TERM_VNULL`: the virtual `x>NULL` term of an `x IS NOT NULL`.
    vnull: bool,
}

/// Which access a loop uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Probe {
    /// The rowid b-tree (`sPk`, the fake IPK index).
    Ipk,
    /// A real index (position in [`PTable::indexes`]).
    Index(usize),
    /// An automatic (transient) index.
    Auto,
}

/// A `WhereLoop`.
#[derive(Clone, Debug)]
struct WLoop {
    tab: usize,
    mask_self: u64,
    prereq: u64,
    r_setup: LogEst,
    r_run: LogEst,
    n_out: LogEst,
    ws: u32,
    probe: Probe,
    n_eq: u16,
    n_btm: u16,
    n_top: u16,
    lterms: Vec<usize>,
}

/// How a level of the chosen plan reads its table.
#[derive(Debug)]
pub(super) enum Access {
    /// Full scan of the rowid b-tree, in rowid order.
    FullScan,
    /// Seek one rowid.
    RowidEq(Expr),
    /// Scan a rowid range (each bound: value expression, operator).
    RowidRange(Option<(Expr, CmpOp)>, Option<(Expr, CmpOp)>),
    /// Scan an index: equality values for the leading `eq.len()` columns, then an
    /// optional range on the next column. With no constraint at all this is a
    /// full (covering) index scan.
    Index {
        index: usize,
        eq: Vec<(Expr, Option<Affinity>)>,
        lo: Option<Bound>,
        hi: Option<Bound>,
        covering: bool,
    },
    /// Probe an automatic index (`constructAutomaticIndex`): a covering index
    /// keyed by every equality the outer levels can drive, then the table's
    /// other used columns (BINARY), then the rowid — which is also the order
    /// the matching rows come out in.
    Auto {
        /// `(column, probe value, probe affinity, comparison collation)`.
        keys: Vec<(usize, Expr, Option<Affinity>, Collation)>,
        /// The remaining used columns, in column order.
        extras: Vec<usize>,
    },
}

/// One end of an index range scan: `column op value`.
#[derive(Debug)]
pub(super) struct Bound {
    pub expr: Expr,
    /// The affinity applied to the value before comparing.
    pub aff: Option<Affinity>,
    pub op: CmpOp,
    /// The virtual `x>NULL` of an `x IS NOT NULL`: skip the NULL entries.
    pub not_null: bool,
}

/// One nested-loop level of the chosen plan.
#[derive(Debug)]
pub(super) struct Level {
    /// The FROM table this level reads.
    pub tab: usize,
    pub access: Access,
    /// The WHERE/ON conjuncts first fully evaluable at this level.
    pub filters: Vec<usize>,
}

/// A chosen join plan.
pub(super) struct JoinPlan {
    pub tables: Vec<PTable>,
    /// The WHERE conjuncts followed by every `ON` conjunct, as written.
    pub conjuncts: Vec<Expr>,
    /// Conjuncts that reference no table: evaluated once, before the loops.
    pub constant_filters: Vec<usize>,
    pub levels: Vec<Level>,
    /// The combined (declared-order) column list of the join.
    pub columns: Vec<ColumnInfo>,
}

/// Flatten a top-level `AND` (through parentheses) into its conjuncts.
fn split_and<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
    match e {
        Expr::Paren(x) => split_and(x, out),
        Expr::Binary {
            op: BinaryOp::And,
            left,
            right,
        } => {
            split_and(left, out);
            split_and(right, out);
        }
        _ => out.push(e),
    }
}

fn unparen(mut e: &Expr) -> &Expr {
    while let Expr::Paren(x) = e {
        e = x;
    }
    e
}

/// `sqlite3ExprSkipCollate` (and parentheses).
fn skip_collate(mut e: &Expr) -> &Expr {
    loop {
        match e {
            Expr::Paren(x) | Expr::Collate { expr: x, .. } => e = x,
            _ => return e,
        }
    }
}

fn has_collate(e: &Expr) -> bool {
    let mut hit = false;
    walk(e, &mut |x| {
        if matches!(x, Expr::Collate { .. }) {
            hit = true;
        }
    });
    hit
}

/// Visit every node of `e` (pre-order), not descending into subqueries.
fn walk<'e>(e: &'e Expr, f: &mut dyn FnMut(&'e Expr)) {
    f(e);
    match e {
        Expr::Literal(_) | Expr::Parameter(_) | Expr::Column { .. } => {}
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Paren(expr)
        | Expr::Collate { expr, .. } => walk(expr, f),
        Expr::Binary { left, right, .. } => {
            walk(left, f);
            walk(right, f);
        }
        Expr::Function {
            args,
            filter,
            order_by,
            ..
        } => {
            for a in args {
                walk(a, f);
            }
            if let Some(x) = filter {
                walk(x, f);
            }
            for o in order_by {
                walk(&o.expr, f);
            }
        }
        Expr::InList { expr, list, .. } => {
            walk(expr, f);
            for x in list {
                walk(x, f);
            }
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            walk(expr, f);
            walk(low, f);
            walk(high, f);
        }
        Expr::Case {
            operand,
            when_then,
            else_result,
        } => {
            if let Some(o) = operand {
                walk(o, f);
            }
            for (w, t) in when_then {
                walk(w, f);
                walk(t, f);
            }
            if let Some(x) = else_result {
                walk(x, f);
            }
        }
        Expr::RowValue(v) => {
            for x in v {
                walk(x, f);
            }
        }
        Expr::InSelect { expr, .. } => walk(expr, f),
        Expr::Subquery(_) | Expr::Exists { .. } => {}
    }
}

/// Node identity of an expression (its address), for the constant-propagation
/// `EP_FixedCol` marks. Only ever compared, never dereferenced.
fn node_id(e: &Expr) -> usize {
    e as *const Expr as usize
}

/// Why planning stopped: the query uses something the port does not model.
struct Decline;

type PResult<T> = core::result::Result<T, Decline>;

/// The planner's view of the FROM tables, used to resolve column references.
struct Scope<'t> {
    tables: &'t [PTable],
    /// Set inside a correlated subquery: resolves references to the
    /// enclosing query's columns (each a constant for one run of the
    /// subquery, like a bound parameter).
    outer: Option<&'t Connection>,
}

impl Scope<'_> {
    /// An outer (correlated) column reference: one that names no column of
    /// this query's own tables but resolves in the enclosing scope. Returns
    /// its affinity and collation.
    fn outer_ref(&self, e: &Expr) -> Option<(Aff, Collation)> {
        let conn = self.outer?;
        let Expr::Column {
            schema: None,
            table,
            column,
            ..
        } = e
        else {
            return None;
        };
        let inner = match table {
            Some(q) => self.tables.iter().any(|t| t.qual.eq_ignore_ascii_case(q)),
            None => {
                eval::is_rowid_alias(column)
                    || self.tables.iter().any(|t| {
                        t.meta
                            .columns
                            .iter()
                            .any(|c| c.name.eq_ignore_ascii_case(column))
                    })
            }
        };
        if inner {
            return None;
        }
        let (_, aff, coll) = conn.outer_column(table.as_deref(), column)?;
        Some((Aff::of(aff), coll))
    }

    /// Resolve a column reference to `(table, column)`; `Err` for an
    /// unresolvable, ambiguous or otherwise unsupported reference.
    fn resolve(&self, e: &Expr) -> PResult<ColRef> {
        let Expr::Column {
            schema,
            table,
            column,
            ..
        } = e
        else {
            return Err(Decline);
        };
        if schema.is_some() {
            return Err(Decline);
        }
        match table {
            Some(q) => {
                let mut found = None;
                for (ti, t) in self.tables.iter().enumerate() {
                    if t.qual.eq_ignore_ascii_case(q) {
                        if found.is_some() {
                            return Err(Decline);
                        }
                        found = Some(ti);
                    }
                }
                let ti = found.ok_or(Decline)?;
                let meta = &self.tables[ti].meta;
                if let Some(ci) = meta
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(column))
                {
                    let col = if meta.ipk == Some(ci) { -1 } else { ci as i32 };
                    return Ok((ti, col));
                }
                if eval::is_rowid_alias(column) {
                    return Ok((ti, -1));
                }
                Err(Decline)
            }
            None => {
                let mut found = None;
                for (ti, t) in self.tables.iter().enumerate() {
                    if let Some(ci) = t
                        .meta
                        .columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(column))
                    {
                        if found.is_some() {
                            return Err(Decline);
                        }
                        let col = if t.meta.ipk == Some(ci) {
                            -1
                        } else {
                            ci as i32
                        };
                        found = Some((ti, col));
                    }
                }
                found.ok_or(Decline)
            }
        }
    }

    /// The column's affinity (`sqlite3TableColumnAffinity`).
    fn col_aff(&self, c: ColRef) -> Aff {
        if c.1 < 0 {
            Aff::Integer
        } else {
            Aff::of(self.tables[c.0].meta.columns[c.1 as usize].affinity)
        }
    }

    /// The column's declared collation.
    fn col_coll(&self, c: ColRef) -> Collation {
        if c.1 < 0 {
            Collation::Binary
        } else {
            self.tables[c.0].meta.columns[c.1 as usize].collation
        }
    }
}

/// The analyzed WHERE clause and everything the loop builder needs.
struct Analysis<'a, 't> {
    scope: Scope<'t>,
    /// The conjuncts (WHERE, then each ON), as `pWC->a[0..nBase]`.
    conj: Vec<&'a Expr>,
    /// Constant-propagated column nodes (`EP_FixedCol`): node id → the table
    /// column and the value expression it stands for (`pExpr->pLeft`).
    fixed: FixedMap<'a>,
    terms: Vec<Term<'a>>,
    params: &'a Params,
    conn: &'a Connection,
    /// Model the resolver's NOT NULL strength reduction (`x IS [NOT] NULL` on
    /// a never-NULL `x` becomes a constant). Off when computing where a
    /// conjunct can be *evaluated* (it still reads its column then).
    reduce_null: bool,
    /// Bound-parameter facts the plan depends on (for the plan cache).
    facts: Option<&'a core::cell::RefCell<Vec<(Expr, bool)>>>,
    /// Cleared when the plan bakes in a parameter's value (not cacheable).
    cacheable: Option<&'a core::cell::Cell<bool>>,
}

impl<'a> Analysis<'a, '_> {
    /// `sqlite3WhereExprUsage`: the tables `e` references. A constant-propagated
    /// column counts as its constant (no table).
    fn usage(&self, e: &'a Expr) -> PResult<u64> {
        let mut mask = 0u64;
        let mut bad = false;
        // Column nodes under a strength-reduced `IS [NOT] NULL` (gone in SQLite).
        let mut reduced: Vec<usize> = Vec::new();
        walk(e, &mut |x| match x {
            Expr::IsNull { expr, .. } if self.reduce_null && self.never_null(expr) => {
                walk(expr, &mut |y| reduced.push(node_id(y)));
            }
            Expr::Column { .. } => {
                if self.fixed.contains_key(&node_id(x)) || reduced.contains(&node_id(x)) {
                    return;
                }
                match self.scope.resolve(x) {
                    Ok((t, _)) => mask |= 1u64 << t,
                    // An outer reference is a constant here.
                    Err(_) if self.scope.outer_ref(x).is_some() => {}
                    Err(_) => bad = true,
                }
            }
            Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSelect { .. } => bad = true,
            Expr::Parameter(crate::sql::token::Param::Anonymous) => bad = true,
            Expr::Function {
                name, over, args, ..
            } => {
                if over.is_some()
                    || is_likelihood_fn(name)
                    || self.is_aggregate_fn(name, args.len(), x)
                {
                    bad = true;
                }
            }
            Expr::RowValue(_) => bad = true,
            _ => {}
        });
        if bad { Err(Decline) } else { Ok(mask) }
    }

    /// `!sqlite3ExprCanBeNull(e)`: a non-NULL literal or a NOT NULL / rowid
    /// column, through unary `+`/`-`.
    fn never_null(&self, e: &Expr) -> bool {
        let mut e = unparen(e);
        while let Expr::Unary {
            op: UnaryOp::Identity | UnaryOp::Negate,
            expr,
        } = e
        {
            e = unparen(expr);
        }
        match e {
            Expr::Literal(l) => !matches!(l, Literal::Null | Literal::Boolean(_)),
            Expr::Column { .. } => match self.scope.resolve(e) {
                Ok((t, c)) => {
                    c < 0
                        || self.scope.tables[t]
                            .meta
                            .not_null
                            .get(c as usize)
                            .is_some_and(|n| n.is_some())
                }
                Err(_) => false,
            },
            _ => false,
        }
    }

    fn is_aggregate_fn(&self, name: &str, n: usize, e: &Expr) -> bool {
        let star = matches!(e, Expr::Function { star: true, .. });
        super::func::is_aggregate_call(name, n, star)
            || self
                .conn
                .aggregates
                .contains_key(&name.to_ascii_lowercase())
    }

    /// The column an operand denotes for indexing (`exprMightBeIndexed`): a bare
    /// column (through `COLLATE`/parentheses), fixed or not.
    fn indexed_col(&self, e: &'a Expr) -> PResult<Option<ColRef>> {
        let x = skip_collate(e);
        if matches!(x, Expr::Column { .. }) {
            if self.scope.outer_ref(x).is_some() {
                return Ok(None);
            }
            return self.scope.resolve(x).map(Some);
        }
        Ok(None)
    }

    /// The term's right operand as a plain column reference (`TK_COLUMN`, not
    /// looking through `COLLATE`), constant-propagated or not.
    fn rhs_column(&self, t: &Term<'a>) -> Option<ColRef> {
        let x = unparen(t.rhs?);
        if matches!(x, Expr::Column { .. }) {
            return self.scope.resolve(x).ok();
        }
        None
    }

    fn is_fixed(&self, e: &Expr) -> bool {
        self.fixed.contains_key(&node_id(skip_collate(e)))
    }

    /// `sqlite3ExprAffinity`.
    fn expr_aff(&self, e: &Expr) -> Aff {
        match e {
            Expr::Column { .. } => match self.scope.resolve(e) {
                Ok(c) => self.scope.col_aff(c),
                Err(_) => self.scope.outer_ref(e).map_or(Aff::None, |o| o.0),
            },
            Expr::Cast { type_name, .. } => Aff::of(Affinity::from_type(Some(type_name))),
            Expr::Paren(x) | Expr::Collate { expr: x, .. } => self.expr_aff(x),
            _ => Aff::None,
        }
    }

    /// `sqlite3BinaryCompareCollSeq(left, right)`.
    fn compare_coll(&self, left: &Expr, right: &Expr) -> PResult<Collation> {
        fn explicit(e: &Expr) -> Option<&str> {
            match e {
                Expr::Collate { collation, .. } => Some(collation),
                Expr::Paren(x) => explicit(x),
                _ => None,
            }
        }
        let named = |n: &str| crate::value::resolve_collation_name(n).ok_or(Decline);
        if let Some(n) = explicit(left) {
            return named(n);
        }
        if let Some(n) = explicit(right) {
            return named(n);
        }
        // As `eval::resolve_collation`: the column's collation, looking through
        // parentheses, COLLATE, unary `+` and CAST.
        let col = |e: &Expr| -> Option<Collation> {
            let mut x = e;
            while let Expr::Paren(i)
            | Expr::Collate { expr: i, .. }
            | Expr::Cast { expr: i, .. }
            | Expr::Unary {
                op: UnaryOp::Identity,
                expr: i,
            } = x
            {
                x = i;
            }
            // A rowid / INTEGER PRIMARY KEY column has no collation
            // (`iColumn < 0`), so the other operand's applies.
            if matches!(x, Expr::Column { .. }) {
                if let Some((_, c)) = self.scope.outer_ref(x) {
                    // An outer BINARY may really be "no collation" (an outer
                    // INTEGER PRIMARY KEY): flag it for the check below.
                    return Some(c);
                }
                self.scope
                    .resolve(x)
                    .ok()
                    .filter(|c| c.1 >= 0)
                    .map(|c| self.scope.col_coll(c))
            } else {
                None
            }
        };
        let is_outer = |e: &Expr| {
            let mut x = e;
            while let Expr::Paren(i)
            | Expr::Cast { expr: i, .. }
            | Expr::Unary {
                op: UnaryOp::Identity,
                expr: i,
            } = x
            {
                x = i;
            }
            self.scope.outer_ref(x)
        };
        // Whether an outer BINARY INTEGER column is an INTEGER PRIMARY KEY (no
        // collation) is not known here; that only matters when the other
        // operand's collation differs.
        if is_outer(left) == Some((Aff::Integer, Collation::Binary))
            && col(right).is_some_and(|c| c != Collation::Binary)
        {
            return Err(Decline);
        }
        Ok(col(left).or_else(|| col(right)).unwrap_or_default())
    }

    /// `sqlite3ExprIsInteger(p, &k, pParse, 1)` with `-1 <= k <= 1`.
    fn small_int(&self, e: &Expr) -> bool {
        let mut sign = 1i64;
        let mut e = unparen(e);
        let mut allow_param = true;
        loop {
            match e {
                Expr::Literal(Literal::Integer(i)) => {
                    // `ExprUseUValue`: only an integer that fits in an `int`.
                    let Some(v) = i.checked_mul(sign) else {
                        return false;
                    };
                    return i32::try_from(*i).is_ok() && (-1..=1).contains(&v);
                }
                Expr::Unary {
                    op: UnaryOp::Identity,
                    expr,
                } => {
                    e = unparen(expr);
                    allow_param = false;
                }
                Expr::Unary {
                    op: UnaryOp::Negate,
                    expr,
                } => {
                    sign = -sign;
                    e = unparen(expr);
                    allow_param = false;
                }
                Expr::Parameter(_) if allow_param => {
                    let small = param_is_small_int(e, self.params);
                    if let Some(f) = self.facts {
                        f.borrow_mut().push((e.clone(), small));
                    }
                    return small;
                }
                _ => return false,
            }
        }
    }

    /// Append a term and return its index.
    fn push(&mut self, t: Term<'a>) -> usize {
        self.terms.push(t);
        self.terms.len() - 1
    }

    /// `exprAnalyze` for a comparison `left op right` stored at term `idx`.
    fn analyze_cmp(
        &mut self,
        idx: usize,
        op: CmpOp,
        left: &'a Expr,
        right: &'a Expr,
    ) -> PResult<()> {
        let prereq_left = self.usage(left)?;
        let prereq_right = self.usage(right)?;
        let prereq_all = prereq_left | prereq_right;
        let op_mask = if prereq_right & prereq_left == 0 {
            WO_ALL
        } else {
            WO_EQUIV
        };
        let coll = self.compare_coll(left, right)?;
        if matches!(coll, Collation::Custom(_)) {
            return Err(Decline);
        }
        let l_aff = self.expr_aff(left);
        let r_aff = self.expr_aff(right);
        let cmp_aff = compare_affinity(r_aff, l_aff);
        let lcol = self.indexed_col(left)?;
        let rcol = self.indexed_col(right)?;
        let rcol_unfixed = rcol.filter(|_| !self.is_fixed(right));
        {
            let t = &mut self.terms[idx];
            t.prereq_right = prereq_right;
            t.prereq_all = prereq_all;
            t.coll = coll;
            t.cmp_aff = cmp_aff;
            t.left = None;
            t.e_op = 0;
            t.op = Some(op);
            t.lhs_aff = l_aff;
            t.rhs_aff = r_aff;
            t.rhs = Some(right);
            t.right_col = rcol_unfixed;
        }
        if let Some(lc) = lcol {
            let t = &mut self.terms[idx];
            t.left = Some(lc);
            t.e_op = op.mask() & op_mask;
        }
        let small_rhs_orig = self.small_int(right);
        self.terms[idx].rhs_small_int = small_rhs_orig;
        if let Some(rc) = rcol_unfixed {
            let commuted = op.commute();
            if self.terms[idx].left.is_some() {
                // A commuted virtual copy, plus the transitive-equivalence mark.
                let mut extra = 0;
                if self.term_is_equivalence(op, left, right, l_aff, r_aff) {
                    self.terms[idx].e_op |= WO_EQUIV;
                    extra = WO_EQUIV;
                }
                let lcol_unfixed = lcol.filter(|_| !self.is_fixed(left));
                let small = self.small_int(left);
                let parent_conj = idx;
                self.push(Term {
                    virt: true,
                    parent: Some(parent_conj),
                    left: Some(rc),
                    e_op: (commuted.mask() | extra) & op_mask,
                    prereq_right: prereq_left,
                    prereq_all,
                    op: Some(commuted),
                    rhs: Some(left),
                    right_col: lcol_unfixed,
                    coll,
                    cmp_aff,
                    lhs_aff: r_aff,
                    rhs_aff: l_aff,
                    rhs_small_int: small,
                    like_len: None,
                    vnull: false,
                });
            } else {
                // Commute the term in place: `5 = x` becomes `x = 5`.
                let small = self.small_int(left);
                let t = &mut self.terms[idx];
                t.left = Some(rc);
                t.e_op = commuted.mask() & op_mask;
                t.prereq_right = prereq_left;
                t.op = Some(commuted);
                t.rhs = Some(left);
                t.right_col = None;
                t.lhs_aff = r_aff;
                t.rhs_aff = l_aff;
                t.rhs_small_int = small;
            }
        }
        Ok(())
    }

    /// `termIsEquivalence` for `left op right` (both operands columns).
    fn term_is_equivalence(
        &self,
        op: CmpOp,
        left: &Expr,
        right: &Expr,
        l_aff: Aff,
        r_aff: Aff,
    ) -> bool {
        if op != CmpOp::Eq || has_collate(left) || has_collate(right) {
            return false;
        }
        if l_aff != r_aff && (!l_aff.numeric() || !r_aff.numeric()) {
            return false;
        }
        // sqlite3ExprCollSeqMatch: both sides' own collations agree.
        let own = |e: &Expr| -> Collation {
            let x = skip_collate(e);
            match self.scope.resolve(x) {
                Ok(c) => self.scope.col_coll(c),
                Err(_) => Collation::Binary,
            }
        };
        own(left) == own(right)
    }

    /// An opaque (non-indexable) term at `idx`.
    fn analyze_opaque(&mut self, idx: usize, e: &'a Expr) -> PResult<()> {
        let prereq_all = self.usage(e)?;
        let t = &mut self.terms[idx];
        t.prereq_all = prereq_all;
        t.prereq_right = 0;
        t.left = None;
        t.e_op = 0;
        t.op = None;
        Ok(())
    }

    /// `exprAnalyze` for the term at `idx` (an original conjunct or a BETWEEN
    /// child).
    fn analyze(&mut self, idx: usize, e: &'a Expr) -> PResult<()> {
        let e = unparen(e);
        match e {
            Expr::Binary { op, left, right } => {
                if let Some(cop) = CmpOp::from_binary(*op) {
                    return self.analyze_cmp(idx, cop, left, right);
                }
                match op {
                    BinaryOp::Or | BinaryOp::Is | BinaryOp::IsNot => return Err(Decline),
                    BinaryOp::Like | BinaryOp::Glob => {
                        self.check_like(left, right)?;
                        self.analyze_opaque(idx, e)?;
                        let glob = *op == BinaryOp::Glob;
                        self.terms[idx].like_len = Some(like_pattern_len(right, !glob));
                        return Ok(());
                    }
                    _ => {}
                }
                self.analyze_opaque(idx, e)
            }
            Expr::Between {
                expr,
                low,
                high,
                negated: false,
            } => {
                self.analyze_opaque(idx, e)?;
                for (cop, bound) in [(CmpOp::Ge, low), (CmpOp::Le, high)] {
                    let child = self.push(blank_term(true, Some(idx)));
                    self.analyze_cmp(child, cop, expr, bound)?;
                }
                Ok(())
            }
            // Strength-reduced to a constant by the resolver.
            Expr::IsNull { expr, .. } if self.never_null(expr) => self.analyze_opaque(idx, e),
            Expr::IsNull {
                expr,
                negated: true,
            } => {
                // `x IS NOT NULL` also yields a virtual `x>NULL` range term
                // (TERM_VNULL) on a non-rowid column.
                self.analyze_opaque(idx, e)?;
                if matches!(unparen(expr), Expr::Column { .. }) {
                    let c = self.scope.resolve(unparen(expr))?;
                    if c.1 >= 0 && !self.fixed.contains_key(&node_id(unparen(expr))) {
                        let aff = self.scope.col_aff(c);
                        let mut t = blank_term(true, Some(idx));
                        t.left = Some(c);
                        t.e_op = WO_GT;
                        t.prereq_all = self.terms[idx].prereq_all;
                        t.op = Some(CmpOp::Gt);
                        t.coll = self.scope.col_coll(c);
                        t.cmp_aff = aff;
                        t.lhs_aff = aff;
                        t.vnull = true;
                        self.push(t);
                    }
                }
                Ok(())
            }
            Expr::InList { .. } | Expr::IsNull { .. } | Expr::InSelect { .. } => Err(Decline),
            Expr::Function { name, args, .. } => {
                let n = name.to_ascii_lowercase();
                if matches!(n.as_str(), "like" | "glob" | "match" | "regexp") && args.len() >= 2 {
                    return Err(Decline);
                }
                self.analyze_opaque(idx, e)
            }
            _ => self.analyze_opaque(idx, e),
        }
    }

    /// Decline a `LIKE`/`GLOB` the LIKE optimization might turn into usable
    /// range terms (a TEXT column operand that some index covers).
    fn check_like(&self, text: &'a Expr, _pattern: &'a Expr) -> PResult<()> {
        let x = skip_collate(text);
        if matches!(x, Expr::Column { .. })
            && let Ok(c) = self.scope.resolve(x)
            && self.scope.col_aff(c) == Aff::Text
        {
            let t = &self.scope.tables[c.0];
            if t.indexes
                .iter()
                .any(|ix| ix.meta.cols.iter().any(|&k| k as i32 == c.1))
            {
                return Err(Decline);
            }
        }
        Ok(())
    }
}

fn blank_term<'a>(virt: bool, parent: Option<usize>) -> Term<'a> {
    Term {
        virt,
        parent,
        left: None,
        e_op: 0,
        prereq_right: 0,
        prereq_all: 0,
        op: None,
        rhs: None,
        right_col: None,
        coll: Collation::Binary,
        cmp_aff: Aff::None,
        lhs_aff: Aff::None,
        rhs_aff: Aff::None,
        rhs_small_int: false,
        like_len: None,
        vnull: false,
    }
}

fn is_likelihood_fn(name: &str) -> bool {
    name.eq_ignore_ascii_case("likelihood")
        || name.eq_ignore_ascii_case("likely")
        || name.eq_ignore_ascii_case("unlikely")
}

/// `estLikePatternLength`: the longest string literal in the pattern, counting
/// only non-wildcard characters.
fn like_pattern_len(pattern: &Expr, like: bool) -> i32 {
    let mut best = 0i32;
    walk(pattern, &mut |x| {
        if let Expr::Literal(Literal::Str(s)) = x {
            let z = s.as_bytes();
            let (c1, c2, c3) = if like {
                (b'%', b'_', 0u8)
            } else {
                (b'*', b'?', b'[')
            };
            let mut sz = 0i32;
            let mut i = 0;
            while i < z.len() {
                let c = z[i];
                i += 1;
                if c3 != 0 && c == c3 {
                    if i < z.len() {
                        i += 1;
                    }
                    while i < z.len() && z[i] != b']' {
                        i += 1;
                    }
                } else if c != c1 && c != c2 {
                    sz += 1;
                }
            }
            best = best.max(sz);
        }
    });
    best
}

/// Constant-propagated column nodes: node id → (column, value expression).
type FixedMap<'v> = BTreeMap<usize, (ColRef, &'v Expr)>;

/// The walk of `propagateConstants`' rewrite pass (see
/// [`Analysis::propagate_constants`]).
fn visit_const<'v>(
    e: &Expr,
    has_aff_blob: bool,
    an: &Analysis<'_, '_>,
    fixed: &mut FixedMap<'v>,
    rewrite_one: &dyn Fn(&Expr, bool, &mut FixedMap<'v>) -> PResult<bool>,
) -> PResult<()> {
    let e = unparen(e);
    if has_aff_blob
        && let Expr::Binary { op, left, right } = e
        && (CmpOp::from_binary(*op).is_some() || *op == BinaryOp::Is)
    {
        if an.expr_aff(right) != Aff::Text {
            rewrite_one(left, false, fixed)?;
        }
        if an.expr_aff(left) != Aff::Text {
            rewrite_one(right, false, fixed)?;
        }
    }
    if rewrite_one(e, has_aff_blob, fixed)? {
        return Ok(());
    }
    let mut res = Ok(());
    let mut children: Vec<&Expr> = Vec::new();
    match e {
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Collate { expr, .. } => children.push(expr),
        Expr::Binary { left, right, .. } => {
            children.push(left);
            children.push(right);
        }
        Expr::Function { args, .. } => children.extend(args.iter()),
        Expr::InList { expr, list, .. } => {
            children.push(expr);
            children.extend(list.iter());
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            children.push(expr);
            children.push(low);
            children.push(high);
        }
        Expr::Case {
            operand,
            when_then,
            else_result,
        } => {
            if let Some(o) = operand {
                children.push(o);
            }
            for (w, t) in when_then {
                children.push(w);
                children.push(t);
            }
            if let Some(x) = else_result {
                children.push(x);
            }
        }
        Expr::RowValue(v) => children.extend(v.iter()),
        _ => {}
    }
    for c in children {
        if let Err(d) = visit_const(c, has_aff_blob, an, fixed, rewrite_one) {
            res = Err(d);
        }
    }
    res
}

/// Is `e` a constant SQLite's `sqlite3ExprIsConstant` accepts (for constant
/// propagation)? `Some(true)` yes, `Some(false)` certainly not a propagable
/// constant, `None` when it cannot tell (the planner then declines). A
/// constant-propagated column (`fixed` by node id) counts as constant, as
/// `exprNodeIsConstant` treats `EP_FixedCol`.
fn simple_constant_fixed(e: &Expr, fixed: &dyn Fn(usize) -> bool) -> Option<bool> {
    let simple_constant = |x: &Expr| simple_constant_fixed(x, fixed);
    match e {
        Expr::Literal(_) => Some(true),
        Expr::Parameter(crate::sql::token::Param::Anonymous) => None,
        Expr::Parameter(_) => Some(true),
        Expr::Paren(x) => simple_constant(x),
        Expr::Unary { op, expr } if *op != UnaryOp::Not => simple_constant(expr),
        Expr::Binary {
            op:
                BinaryOp::Add
                | BinaryOp::Sub
                | BinaryOp::Mul
                | BinaryOp::Div
                | BinaryOp::Mod
                | BinaryOp::Concat
                | BinaryOp::BitAnd
                | BinaryOp::BitOr
                | BinaryOp::LShift
                | BinaryOp::RShift,
            left,
            right,
        } => match (simple_constant(left), simple_constant(right)) {
            (Some(true), Some(true)) => Some(true),
            (None, _) | (_, None) => None,
            _ => Some(false),
        },
        Expr::Column { .. } => Some(fixed(node_id(e))),
        _ => {
            // Any other column-free expression might or might not be constant
            // to SQLite (function constancy flags): undecidable here.
            let mut has_col = false;
            walk(e, &mut |x| {
                if matches!(x, Expr::Column { .. }) && !fixed(node_id(x)) {
                    has_col = true;
                }
            });
            if has_col { Some(false) } else { None }
        }
    }
}

impl Connection {
    /// Plan `sel` as an inner join with SQLite's cost model, or `None` when the
    /// query is outside the modelled subset (the caller then keeps the
    /// historical join path). See the module docs.
    pub(super) fn plan_inner_join(&self, sel: &Select, params: &Params) -> Option<Rc<JoinPlan>> {
        self.plan_inner_join_cached(sel, params)
    }

    /// [`plan_inner_join_uncached`](Self::plan_inner_join_uncached) behind the
    /// per-connection plan cache (SQLite plans a statement once, at prepare).
    fn plan_inner_join_cached(&self, sel: &Select, params: &Params) -> Option<Rc<JoinPlan>> {
        let from = sel.from.as_ref()?;
        // A correlated subquery (run once per outer row) is planned even over
        // a single table: its plan is cached and its scan stops early.
        let correlated = !self.outer_scope.borrow().is_empty();
        // (A join inside a correlated subquery is not modelled: SQLite's
        // choice there also depends on the enclosing loop's estimates.)
        if from.joins.is_empty() != correlated || from.joins.len() > 63 {
            return None;
        }
        // SQLite never reorders across a CROSS JOIN; not modelled.
        if from.joins.iter().any(|j| j.cross) {
            return None;
        }
        // Context the port does not model.
        if self.temp_db.is_some()
            || !self.attached.is_empty()
            || self.read_default.get() != DbRef::Main
            || !self.cte_env.borrow().is_empty()
            || !sel.ctes.is_empty()
            || !sel.compound.is_empty()
            || self.case_sensitive_like
            || !self.automatic_index.get()
            || self.schema.table("sqlite_stat1").is_some()
            || self.schema.table("sqlite_stat4").is_some()
        {
            return None;
        }
        let names: Vec<&str> = core::iter::once(&from.first)
            .chain(from.joins.iter().map(|j| &j.table))
            .map(|t| t.name.as_str())
            .collect();
        {
            let cache = self.join_plan_cache.borrow();
            for e in cache.iter() {
                if e.sel == *sel
                    && e.n_aggregates == self.aggregates.len()
                    && self.outer_sig_matches(&e.outer_sig)
                    && self.schema_sig_matches(&names, &e.schema_sig)
                    && e.param_facts
                        .iter()
                        .all(|(p, small)| param_is_small_int(p, params) == *small)
                {
                    return e.plan.clone();
                }
            }
        }
        let facts = core::cell::RefCell::new(Vec::new());
        let cacheable = core::cell::Cell::new(true);
        let plan = self
            .plan_inner_join_uncached(sel, params, &facts, &cacheable)
            .map(Rc::new);
        if cacheable.get() {
            let mut cache = self.join_plan_cache.borrow_mut();
            if cache.len() >= 32 {
                cache.remove(0);
            }
            cache.push(PlanCacheEntry {
                sel: sel.clone(),
                n_aggregates: self.aggregates.len(),
                outer_sig: self.outer_sig(),
                schema_sig: self.schema_sig(&names),
                param_facts: facts.into_inner(),
                plan: plan.clone(),
            });
        }
        plan
    }

    /// The enclosing-scope columns a correlated plan resolved against: per
    /// frame (innermost last) each column's table, name, affinity and
    /// collation, and whether the frame has a rowid.
    fn outer_sig(&self) -> Vec<OuterSigFrame> {
        self.outer_scope
            .borrow()
            .iter()
            .map(|f| OuterSigFrame {
                cols: f
                    .columns
                    .iter()
                    .map(|c| (c.table.clone(), c.name.clone(), c.affinity, c.collation))
                    .collect(),
                rowid: f.rowid.is_some(),
            })
            .collect()
    }

    /// Whether [`outer_sig`](Self::outer_sig) would still return `sig`.
    fn outer_sig_matches(&self, sig: &[OuterSigFrame]) -> bool {
        let scope = self.outer_scope.borrow();
        scope.len() == sig.len()
            && scope.iter().zip(sig).all(|(f, s)| {
                f.rowid.is_some() == s.rowid
                    && f.columns.len() == s.cols.len()
                    && f.columns.iter().zip(&s.cols).all(|(c, (t, n, a, k))| {
                        c.table == *t && c.name == *n && c.affinity == *a && c.collation == *k
                    })
            })
    }

    /// The schema facts a plan over the tables `names` depends on: each
    /// table's and each of its indexes' root page and `CREATE` text.
    fn schema_sig(&self, names: &[&str]) -> Vec<(u32, String)> {
        let mut sig = Vec::new();
        for n in names {
            match self.schema.table(n) {
                Some(o) => sig.push((o.rootpage, o.sql.clone().unwrap_or_default())),
                None => sig.push((0, String::new())),
            }
            for ix in self.schema.indexes_on(n) {
                sig.push((ix.rootpage, ix.sql.clone().unwrap_or_default()));
            }
            // An end marker keeps one table's indexes from matching another's.
            sig.push((u32::MAX, String::new()));
        }
        sig
    }

    /// Whether [`schema_sig`](Self::schema_sig) would still return `sig`.
    fn schema_sig_matches(&self, names: &[&str], sig: &[(u32, String)]) -> bool {
        let mut it = sig.iter();
        let mut same = |root: u32, sql: Option<&str>| {
            it.next()
                .is_some_and(|(r, s)| *r == root && s.as_str() == sql.unwrap_or(""))
        };
        for n in names {
            let ok = match self.schema.table(n) {
                Some(o) => same(o.rootpage, o.sql.as_deref()),
                None => same(0, None),
            };
            if !ok {
                return false;
            }
            for ix in self.schema.indexes_on(n) {
                if !same(ix.rootpage, ix.sql.as_deref()) {
                    return false;
                }
            }
            if !same(u32::MAX, None) {
                return false;
            }
        }
        it.next().is_none()
    }

    fn plan_inner_join_uncached(
        &self,
        sel: &Select,
        params: &Params,
        facts: &core::cell::RefCell<Vec<(Expr, bool)>>,
        cacheable: &core::cell::Cell<bool>,
    ) -> Option<JoinPlan> {
        let from = sel.from.as_ref()?;
        let correlated = !self.outer_scope.borrow().is_empty();
        // Query shapes whose output order depends on more than the join order
        // (or whose planning involves ORDER BY / DISTINCT handling).
        if sel.distinct
            || !sel.order_by.is_empty()
            || !sel.group_by.is_empty()
            || !sel.window_defs.is_empty()
            || super::window::has_window(sel)
        {
            return None;
        }
        let aggregate = self.has_aggregate(sel);
        if aggregate && self.select_has_order_sensitive_aggregate(sel) {
            return None;
        }
        if sel.having.is_some() && !aggregate {
            return None;
        }
        for j in &from.joins {
            if j.kind != JoinKind::Inner || j.natural || !j.using.is_empty() {
                return None;
            }
        }

        // The FROM tables.
        let trefs: Vec<&crate::sql::ast::TableRef> = core::iter::once(&from.first)
            .chain(from.joins.iter().map(|j| &j.table))
            .collect();
        let db_label = self.db_label(DbRef::Main);
        let mut tables: Vec<PTable> = Vec::with_capacity(trefs.len());
        let mut off = 0usize;
        for tref in &trefs {
            if tref.subquery.is_some()
                || tref.tvf_args.is_some()
                || tref.schema.is_some()
                || tref.index_hint.is_some()
                || self.is_bare_tvf(tref)
                || self.is_view(&tref.name)
                || self.schema.table(&tref.name).is_none()
            {
                return None;
            }
            let mut meta = self.table_meta(&tref.name, tref.alias.as_deref()).ok()?;
            if meta.without_rowid
                || meta.columns.len() > 63
                || meta.columns.iter().any(|c| c.hidden)
                || meta.generated.iter().any(|g| g.is_some())
                || meta
                    .unique
                    .iter()
                    .any(|u| u.1 == crate::sql::ast::OnConflict::Replace)
            {
                return None;
            }
            if meta
                .columns
                .iter()
                .any(|c| c.schema.as_deref() != Some(db_label.as_str()))
            {
                for c in &mut Rc::make_mut(&mut meta).columns {
                    c.schema = Some(db_label.clone());
                }
            }
            let szests = self.table_col_szests(&tref.name)?;
            if szests.len() != meta.columns.len() {
                return None;
            }
            let mut w_tab: u32 = szests.iter().sum();
            if meta.ipk.is_none() {
                w_tab += 1;
            }
            let sz_tab_row = logest(u64::from(w_tab) * 4);
            // SQLite links indexes newest-first (`pTab->pIndex`), which is the
            // reverse of their `sqlite_schema` order.
            let idx_metas = self.indexes_of(&tref.name).ok()?;
            let mut indexes = Vec::with_capacity(idx_metas.len());
            for im in idx_metas.iter().rev() {
                if im.partial.is_some()
                    || im.key_exprs.is_some()
                    || im
                        .collations
                        .iter()
                        .any(|c| matches!(c, Collation::Custom(_)))
                {
                    return None;
                }
                let n_key = im.cols.len();
                // sqlite3DefaultRowEst.
                const AVAL: [LogEst; 5] = [33, 32, 30, 28, 26];
                let mut row_est = alloc::vec![0 as LogEst; n_key + 2];
                row_est[0] = 200;
                for (i, slot) in row_est.iter_mut().enumerate().take(n_key + 1).skip(1) {
                    *slot = if i <= AVAL.len() { AVAL[i - 1] } else { 23 };
                }
                if im.unique {
                    row_est[n_key] = 0;
                }
                // estimateIndexWidth: key columns + the rowid.
                let mut w_idx: u32 = 1;
                let mut not_idxed: u64 = !0;
                for &c in &im.cols {
                    w_idx += szests[c];
                    if c < 63 {
                        not_idxed &= !(1u64 << c);
                    }
                }
                let col_aff = im
                    .cols
                    .iter()
                    .map(|&c| Aff::of(meta.columns[c].affinity))
                    .collect();
                indexes.push(PIndex {
                    meta: im.clone(),
                    row_est,
                    sz_idx_row: logest(u64::from(w_idx) * 4),
                    col_not_idxed: not_idxed,
                    col_aff,
                });
            }
            let qual = tref.alias.clone().unwrap_or_else(|| tref.name.clone());
            let width = meta.columns.len();
            tables.push(PTable {
                qual,
                meta,
                indexes,
                sz_tab_row,
                col_used: 0,
                off,
                rowid_slot: None,
            });
            off += width;
        }
        // Duplicate qualifiers make references ambiguous: leave to the old path.
        for (i, a) in tables.iter().enumerate() {
            if tables[..i]
                .iter()
                .any(|b| b.qual.eq_ignore_ascii_case(&a.qual))
            {
                return None;
            }
        }

        // colUsed: every column reference anywhere in the query block.
        {
            let scope = Scope {
                tables: &tables,
                outer: correlated.then_some(self),
            };
            let mut used = alloc::vec![0u64; tables.len()];
            let mut bad = false;
            let mark = |e: &Expr, used: &mut Vec<u64>, bad: &mut bool| {
                walk(e, &mut |x| match x {
                    Expr::Column { .. } => match scope.resolve(x) {
                        Ok((t, c)) => {
                            if c >= 0 {
                                used[t] |= 1u64 << (c as u32).min(63);
                            }
                        }
                        Err(_) if scope.outer_ref(x).is_some() => {}
                        Err(_) => *bad = true,
                    },
                    Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSelect { .. } => *bad = true,
                    Expr::Parameter(crate::sql::token::Param::Anonymous) => *bad = true,
                    _ => {}
                });
            };
            for rc in &sel.columns {
                match rc {
                    ResultColumn::Wildcard => {
                        for (t, tab) in tables.iter().enumerate() {
                            for c in 0..tab.meta.columns.len() {
                                if tab.meta.ipk != Some(c) {
                                    used[t] |= 1u64 << c.min(63);
                                }
                            }
                        }
                    }
                    ResultColumn::TableWildcard(q) => {
                        let t = tables.iter().position(|t| t.qual.eq_ignore_ascii_case(q))?;
                        for c in 0..tables[t].meta.columns.len() {
                            if tables[t].meta.ipk != Some(c) {
                                used[t] |= 1u64 << c.min(63);
                            }
                        }
                    }
                    ResultColumn::Expr { expr, .. } => mark(expr, &mut used, &mut bad),
                }
            }
            if let Some(w) = &sel.where_clause {
                mark(w, &mut used, &mut bad);
            }
            for j in &from.joins {
                if let Some(on) = &j.on {
                    mark(on, &mut used, &mut bad);
                }
            }
            if let Some(h) = &sel.having {
                mark(h, &mut used, &mut bad);
            }
            for e in sel.limit.iter().chain(sel.offset.iter()) {
                // LIMIT/OFFSET cannot reference columns; a subquery there is
                // not modelled.
                let mut sub = false;
                walk(e, &mut |x| {
                    if matches!(
                        x,
                        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSelect { .. }
                    ) {
                        sub = true;
                    }
                });
                if sub {
                    return None;
                }
            }
            if bad {
                return None;
            }
            // An aggregate query's bare (non-aggregated) columns take their value
            // from a row that depends on the join order.
            if aggregate {
                for rc in &sel.columns {
                    if let ResultColumn::Expr { expr, .. } = rc {
                        if self.has_bare_column(expr) {
                            return None;
                        }
                    } else {
                        return None;
                    }
                }
                if sel.having.as_ref().is_some_and(|h| self.has_bare_column(h)) {
                    return None;
                }
            }
            for (t, u) in used.into_iter().enumerate() {
                tables[t].col_used = u;
            }
        }

        // The WHERE clause: WHERE conjuncts, then each ON's (sqlite3ProcessJoin
        // appends the ON terms to the WHERE).
        let mut conj_exprs: Vec<&Expr> = Vec::new();
        if let Some(w) = &sel.where_clause {
            split_and(w, &mut conj_exprs);
        }
        for j in &from.joins {
            if let Some(on) = &j.on {
                split_and(on, &mut conj_exprs);
            }
        }
        // SQLite treats an outer column as a column of its own: two `inner =
        // outer` terms on the same outer column chain into an equivalence
        // class between inner columns (`whereScanNext`). Not modelled.
        if correlated {
            let scope = Scope {
                tables: &tables,
                outer: Some(self),
            };
            let mut seen: Vec<(String, String)> = Vec::new();
            for c in &conj_exprs {
                let Expr::Binary {
                    op: BinaryOp::Eq | BinaryOp::Is,
                    left,
                    right,
                } = unparen(c)
                else {
                    continue;
                };
                for x in [skip_collate(left), skip_collate(right)] {
                    if let Expr::Column { table, column, .. } = x
                        && scope.outer_ref(x).is_some()
                    {
                        let key = (
                            table.as_deref().unwrap_or("").to_ascii_lowercase(),
                            column.to_ascii_lowercase(),
                        );
                        if seen.contains(&key) {
                            return None;
                        }
                        seen.push(key);
                    }
                }
            }
        }

        let mut an = Analysis {
            scope: Scope {
                tables: &tables,
                outer: correlated.then_some(self),
            },
            conj: conj_exprs,
            fixed: BTreeMap::new(),
            terms: Vec::new(),
            params,
            conn: self,
            reduce_null: true,
            facts: Some(facts),
            cacheable: Some(cacheable),
        };
        an.propagate_constants().ok()?;
        let n_base = an.conj.len();
        for _ in 0..n_base {
            an.terms.push(blank_term(false, None));
        }
        for i in (0..n_base).rev() {
            let e = an.conj[i];
            an.analyze(i, e).ok()?;
        }

        // Build the loops and solve.
        let mut loops: Vec<WLoop> = Vec::new();
        for t in 0..tables.len() {
            an.add_btree(t, &mut loops);
        }
        // A subquery is planned with `aFrom[0].nRow = MIN(nQueryLoop, 48)`,
        // the enclosing loop's row estimate, which this port does not track.
        // Accept the plan only when it is the same across that whole range.
        let path = if correlated {
            let mut chosen: Option<Vec<usize>> = None;
            for n_row in [0, 3, 10, 20, 30, 40, 48] {
                let mut l = loops.clone();
                let p = an.solve(&mut l, n_row)?;
                let sig: Vec<usize> = p.clone();
                match &chosen {
                    None => chosen = Some(sig),
                    Some(c) if *c == sig => {}
                    Some(_) => return None,
                }
            }
            an.solve(&mut loops, 48)?
        } else {
            an.solve(&mut loops, 0)?
        };

        // Turn the solution into executable levels.
        let mut levels: Vec<Level> = Vec::with_capacity(path.len());
        let mut ready: u64 = 0;
        // Filter placement uses each conjunct's *original* table footprint
        // (constant propagation only affects how the planner sees it).
        let orig_mask: Vec<u64> = {
            let plain = Analysis {
                scope: Scope {
                    tables: &tables,
                    outer: correlated.then_some(self),
                },
                conj: Vec::new(),
                fixed: BTreeMap::new(),
                terms: Vec::new(),
                params,
                conn: self,
                reduce_null: false,
                facts: None,
                cacheable: None,
            };
            let mut v = Vec::with_capacity(n_base);
            for e in &an.conj {
                v.push(plain.usage(e).ok()?);
            }
            v
        };
        let mut placed = alloc::vec![false; n_base];
        let mut constant_filters = Vec::new();
        for (i, m) in orig_mask.iter().enumerate() {
            if *m == 0 {
                constant_filters.push(i);
                placed[i] = true;
            }
        }
        for &li in &path {
            let lp = &loops[li];
            let access = an.access_for(lp, ready)?;
            ready |= lp.mask_self;
            let mut filters = Vec::new();
            for (i, m) in orig_mask.iter().enumerate() {
                if !placed[i] && m & !ready == 0 {
                    placed[i] = true;
                    filters.push(i);
                }
            }
            levels.push(Level {
                tab: lp.tab,
                access,
                filters,
            });
        }
        let conjuncts: Vec<Expr> = an.conj.iter().map(|e| (*e).clone()).collect();
        drop(an);
        let mut columns = Vec::new();
        for t in &tables {
            columns.extend(t.meta.columns.iter().cloned());
        }
        // A table-qualified rowid alias resolves through a hidden per-table
        // rowid column after the user columns (the historical join layout).
        if super::select_references_qualified_rowid(sel) {
            for t in &mut tables {
                t.rowid_slot = Some(columns.len());
                columns.push(super::hidden_rowid_col(&t.qual, Some(db_label.clone())));
            }
        }
        Some(JoinPlan {
            tables,
            conjuncts,
            constant_filters,
            levels,
            columns,
        })
    }

    /// How many joined rows a planned join must produce at most: `LIMIT` +
    /// `OFFSET` for a non-aggregate query (whose output rows are exactly the
    /// joined rows, in order), else `None` (no cap). Any evaluation problem
    /// also yields `None`; the tail reports it.
    pub(super) fn join_row_cap(&self, sel: &Select, params: &Params) -> Option<usize> {
        let limit = sel.limit.as_ref()?;
        if self.has_aggregate(sel) || sel.having.is_some() {
            return None;
        }
        let ctx = EvalCtx::rowless(params).with_subqueries(self);
        let int = |e: &Expr| match eval::eval(e, &ctx) {
            Ok(Value::Integer(i)) => Some(i),
            _ => None,
        };
        let l = int(limit)?;
        if l < 0 {
            return None;
        }
        let o = match &sel.offset {
            Some(e) => int(e)?.max(0),
            None => 0,
        };
        usize::try_from(l.checked_add(o)?).ok()
    }

    /// Whether `e` references a column outside any aggregate call.
    fn has_bare_column(&self, e: &Expr) -> bool {
        match e {
            Expr::Column { .. } => true,
            Expr::Function {
                name, args, star, ..
            } if super::func::is_aggregate_call(name, args.len(), *star)
                || self.aggregates.contains_key(&name.to_ascii_lowercase()) =>
            {
                false
            }
            _ => {
                let mut hit = false;
                let mut first = true;
                walk(e, &mut |x| {
                    if first {
                        first = false;
                        return;
                    }
                    if !hit && matches!(x, Expr::Column { .. }) {
                        hit = true;
                    }
                });
                if !hit {
                    return false;
                }
                // Re-check structurally so aggregate arguments are skipped.
                match e {
                    Expr::Unary { expr, .. }
                    | Expr::Paren(expr)
                    | Expr::Cast { expr, .. }
                    | Expr::Collate { expr, .. }
                    | Expr::IsNull { expr, .. } => self.has_bare_column(expr),
                    Expr::Binary { left, right, .. } => {
                        self.has_bare_column(left) || self.has_bare_column(right)
                    }
                    Expr::Function { args, .. } => args.iter().any(|a| self.has_bare_column(a)),
                    Expr::Between {
                        expr, low, high, ..
                    } => {
                        self.has_bare_column(expr)
                            || self.has_bare_column(low)
                            || self.has_bare_column(high)
                    }
                    Expr::InList { expr, list, .. } => {
                        self.has_bare_column(expr) || list.iter().any(|x| self.has_bare_column(x))
                    }
                    Expr::Case {
                        operand,
                        when_then,
                        else_result,
                    } => {
                        operand.as_deref().is_some_and(|x| self.has_bare_column(x))
                            || when_then
                                .iter()
                                .any(|(w, t)| self.has_bare_column(w) || self.has_bare_column(t))
                            || else_result
                                .as_deref()
                                .is_some_and(|x| self.has_bare_column(x))
                    }
                    _ => true,
                }
            }
        }
    }
}

impl<'a> Analysis<'a, '_> {
    /// SQLite's WHERE-clause constant propagation (`propagateConstants` in
    /// `select.c`): a top-level `COLUMN = CONSTANT` term makes every other
    /// occurrence of that column behave as the constant (`EP_FixedCol`).
    fn propagate_constants(&mut self) -> PResult<()> {
        if self.conj.len() < 2 {
            return Ok(());
        }
        let conj = self.conj.clone();
        let mut fixed: FixedMap<'a> = BTreeMap::new();
        // The pass repeats while it changes anything: a fixed column counts as
        // a constant the next time round (`+a = b AND a = 1` fixes `b` too).
        loop {
            // findConstInWhere visits the AND tree right-to-left.
            // (column, defining node id, value)
            let mut consts: Vec<(ColRef, usize, &'a Expr)> = Vec::new();
            let mut has_aff_blob = false;
            let is_fixed = |id: usize| fixed.contains_key(&id);
            for &c in conj.iter().rev() {
                let c = unparen(c);
                let Expr::Binary {
                    op: BinaryOp::Eq,
                    left,
                    right,
                } = c
                else {
                    continue;
                };
                let (l, r) = (unparen(left), unparen(right));
                for (col, val) in [(r, l), (l, r)] {
                    if !matches!(col, Expr::Column { .. }) {
                        continue;
                    }
                    match simple_constant_fixed(val, &is_fixed) {
                        Some(true) => {}
                        Some(false) => continue,
                        None => {
                            // A column-free value: if it carries an affinity
                            // SQLite would skip it anyway; otherwise its
                            // constancy is not modelled.
                            if self.expr_aff(val) != Aff::None {
                                continue;
                            }
                            return Err(Decline);
                        }
                    }
                    if is_fixed(node_id(col)) {
                        continue;
                    }
                    if self.expr_aff(val) != Aff::None {
                        continue;
                    }
                    if self.compare_coll(left, right)? != Collation::Binary {
                        continue;
                    }
                    let cr = self.scope.resolve(col)?;
                    if consts.iter().any(|(k, _, _)| *k == cr) {
                        continue;
                    }
                    if self.scope.col_aff(cr) <= Aff::Blob {
                        has_aff_blob = true;
                    }
                    consts.push((cr, node_id(col), val));
                }
            }
            if consts.is_empty() {
                break;
            }
            let before = fixed.len();
            let scope = &self.scope;
            // propagateConstantExprRewriteOne: returns true when the walk prunes.
            let rewrite_one =
                |e: &Expr, ignore_blob: bool, fixed: &mut FixedMap<'a>| -> PResult<bool> {
                    let e = unparen(e);
                    if !matches!(e, Expr::Column { .. }) {
                        return Ok(false);
                    }
                    if fixed.contains_key(&node_id(e)) {
                        return Ok(true);
                    }
                    if scope.outer_ref(e).is_some() {
                        // Never a propagated constant's column (those decline).
                        return Ok(true);
                    }
                    let cr = scope.resolve(e)?;
                    for (k, def, val) in &consts {
                        if *def == node_id(e) || *k != cr {
                            continue;
                        }
                        if ignore_blob && scope.col_aff(cr) <= Aff::Blob {
                            break;
                        }
                        fixed.insert(node_id(e), (cr, *val));
                        break;
                    }
                    Ok(true)
                };
            for &c in &conj {
                visit_const(c, has_aff_blob, self, &mut fixed, &rewrite_one)?;
            }
            if fixed.len() == before {
                break;
            }
        }
        self.fixed = fixed;
        Ok(())
    }

    /// `whereScanInit`/`whereScanNext`: the terms constraining column `col` of
    /// table `tab` (following `X=Y` equivalences), each with its equivalence
    /// depth. `idx` supplies the index affinity/collation checks (`None` for the
    /// rowid).
    fn scan(
        &self,
        tab: usize,
        col: i32,
        op_mask: u16,
        idx_check: Option<(Aff, Collation)>,
    ) -> Vec<(usize, usize)> {
        let mut equiv: Vec<ColRef> = alloc::vec![(tab, col)];
        let mut out = Vec::new();
        let mut i_equiv = 0;
        while i_equiv < equiv.len() {
            let (cur, column) = equiv[i_equiv];
            for (k, t) in self.terms.iter().enumerate() {
                if t.left != Some((cur, column)) {
                    continue;
                }
                if t.e_op & WO_EQUIV != 0
                    && equiv.len() < 11
                    && let Some(rc) = t.right_col
                    && (t.coll == Collation::Binary
                        || idx_check.as_ref().is_some_and(|(_, c)| *c == t.coll))
                    && !equiv.contains(&rc)
                {
                    equiv.push(rc);
                }
                if t.e_op & op_mask == 0 {
                    continue;
                }
                if let Some((idxaff, coll)) = &idx_check {
                    if !index_affinity_ok(t.cmp_aff, *idxaff) {
                        continue;
                    }
                    if t.coll != *coll {
                        continue;
                    }
                }
                // `x = x` through an equivalence chain is skipped. This test reads
                // the raw right operand, so a constant-propagated column counts.
                if t.e_op & WO_EQ != 0 && self.rhs_column(t) == Some(equiv[0]) {
                    continue;
                }
                out.push((k, i_equiv + 1));
            }
            i_equiv += 1;
        }
        out
    }

    /// `whereLoopOutputAdjust`.
    fn output_adjust(&self, lp: &mut WLoop, n_row: LogEst) {
        // Skipped for a single-table FROM without ORDER BY (ORDER BY is
        // never planned here).
        if self.scope.tables.len() <= 1 {
            return;
        }
        let not_allowed = !(lp.prereq | lp.mask_self);
        let mut i_reduce: LogEst = 0;
        let n_base = self.conj.len();
        for (k, t) in self.terms.iter().enumerate().take(n_base) {
            if t.prereq_all & not_allowed != 0 {
                continue;
            }
            if t.prereq_all & lp.mask_self == 0 {
                continue;
            }
            if t.virt {
                continue;
            }
            let used = lp
                .lterms
                .iter()
                .any(|&x| x == k || self.terms[x].parent == Some(k));
            if used {
                continue;
            }
            lp.n_out -= 1;
            if t.e_op & WO_EQ != 0 {
                let kk = if t.rhs_small_int { 10 } else { 20 };
                if i_reduce < kk {
                    i_reduce = kk;
                }
            } else if let Some(sz) = t.like_len
                && sz > 0
            {
                lp.n_out -= (sz * 2) as LogEst;
            }
        }
        if lp.n_out > n_row - i_reduce {
            lp.n_out = n_row - i_reduce;
        }
    }

    /// `whereLoopAddBtree` for table `tab` (rowid table, no INDEXED BY).
    fn add_btree(&self, tab: usize, loops: &mut Vec<WLoop>) {
        let t = &self.scope.tables[tab];
        let mask_self = 1u64 << tab;
        let r_size: LogEst = 200;
        // Automatic indexes.
        {
            let r_log_size = est_log(r_size);
            for (k, term) in self.terms.iter().enumerate() {
                if term.prereq_right & mask_self != 0 {
                    continue;
                }
                if !self.term_can_drive_index(term, tab) {
                    continue;
                }
                let mut r_setup = r_log_size + r_size + 28;
                if r_setup < 0 {
                    r_setup = 0;
                }
                let n_out: LogEst = 43;
                let lp = WLoop {
                    tab,
                    mask_self,
                    prereq: term.prereq_right,
                    r_setup,
                    r_run: logest_add(r_log_size, n_out),
                    n_out,
                    ws: WHERE_AUTO_INDEX,
                    probe: Probe::Auto,
                    n_eq: 1,
                    n_btm: 0,
                    n_top: 0,
                    lterms: alloc::vec![k],
                };
                insert_loop(loops, lp);
            }
        }
        // The rowid "index" first, then the real indexes.
        let probes: Vec<Probe> = core::iter::once(Probe::Ipk)
            .chain((0..t.indexes.len()).map(Probe::Index))
            .collect();
        for probe in probes {
            let mut lp = WLoop {
                tab,
                mask_self,
                prereq: 0,
                r_setup: 0,
                r_run: 0,
                n_out: r_size,
                ws: 0,
                probe,
                n_eq: 0,
                n_btm: 0,
                n_top: 0,
                lterms: Vec::new(),
            };
            match probe {
                Probe::Ipk => {
                    lp.ws = WHERE_IPK;
                    lp.r_run = r_size + 16;
                    self.output_adjust(&mut lp, r_size);
                    insert_loop(loops, lp.clone());
                    lp.n_out = r_size;
                    lp.r_run = 0;
                }
                Probe::Index(i) => {
                    let ix = &t.indexes[i];
                    let m = t.col_used & ix.col_not_idxed;
                    lp.ws = if m == 0 {
                        WHERE_IDX_ONLY | WHERE_INDEXED
                    } else {
                        WHERE_INDEXED
                    };
                    if m == 0 && ix.sz_idx_row < t.sz_tab_row {
                        // Full scan via a covering index.
                        let mut full = lp.clone();
                        full.r_run = r_size + 1 + (15 * ix.sz_idx_row) / t.sz_tab_row;
                        self.output_adjust(&mut full, r_size);
                        insert_loop(loops, full);
                    }
                }
                Probe::Auto => unreachable!(),
            }
            self.add_btree_index(tab, probe, &mut lp, 0, loops);
        }
    }

    /// `termCanDriveIndex` (with `notReady == 0`).
    fn term_can_drive_index(&self, term: &Term, tab: usize) -> bool {
        let Some((t, col)) = term.left else {
            return false;
        };
        if t != tab || term.e_op & WO_EQ == 0 || col < 0 {
            return false;
        }
        let aff = self.scope.col_aff((t, col));
        if !index_affinity_ok(term.cmp_aff, aff) {
            return false;
        }
        // columnIsGoodIndexCandidate (no stat1): not the leading column of an
        // existing index.
        !self.scope.tables[tab]
            .indexes
            .iter()
            .any(|ix| ix.meta.cols.first().is_some_and(|&c| c as i32 == col))
    }

    /// `whereLoopAddBtreeIndex`: try one more constraint on `probe` after the
    /// `lp.n_eq` equalities (and any lower bound) already in `lp`.
    fn add_btree_index(
        &self,
        tab: usize,
        probe: Probe,
        lp: &mut WLoop,
        n_in_mul: LogEst,
        loops: &mut Vec<WLoop>,
    ) {
        let t = &self.scope.tables[tab];
        let op_mask = if lp.ws & WHERE_BTM_LIMIT != 0 {
            WO_LT | WO_LE
        } else {
            WO_EQ | WO_RANGE
        };
        let saved = lp.clone();
        // The probe's shape.
        let row_est: &[LogEst];
        let (n_key_col, n_column, column_at): (usize, usize, i32);
        let idx_check: Option<(Aff, Collation)>;
        let unique_onerow: bool;
        let ipk_est = [200 as LogEst, 0, 0];
        match probe {
            Probe::Ipk => {
                row_est = &ipk_est;
                n_key_col = 1;
                n_column = 1;
                column_at = -1;
                idx_check = None;
                unique_onerow = true;
            }
            Probe::Index(i) => {
                let ix = &t.indexes[i];
                row_est = &ix.row_est;
                n_key_col = ix.n_key_col();
                n_column = n_key_col + 1;
                let j = saved.n_eq as usize;
                column_at = ix.column(j);
                idx_check = if column_at < 0 || Some(column_at as usize) == t.meta.ipk {
                    None
                } else {
                    Some((ix.col_aff[j], ix.meta.collations[j]))
                };
                // `uniqNotNull || (nKeyCol==1 && onError)`: a single-column
                // UNIQUE index (or every key column NOT NULL).
                let all_not_null = ix
                    .meta
                    .cols
                    .iter()
                    .all(|&c| t.meta.not_null.get(c).is_some_and(|n| n.is_some()));
                unique_onerow = ix.meta.unique && (n_key_col == 1 || all_not_null);
            }
            Probe::Auto => return,
        }
        // An IPK column found through the index's key maps to the rowid.
        let scan_col = if column_at >= 0 && Some(column_at as usize) == t.meta.ipk {
            -1
        } else {
            column_at
        };
        let r_size = row_est[0];
        let r_log_size = est_log(r_size);
        // indexColumnNotNull: the rowid, or a NOT NULL table column.
        let col_not_null = column_at < 0
            || t.meta
                .not_null
                .get(column_at as usize)
                .is_some_and(|n| n.is_some());
        for (k, depth) in self.scan(tab, scan_col, op_mask, idx_check) {
            let term = &self.terms[k];
            if term.vnull && col_not_null {
                continue;
            }
            if term.prereq_right & lp.mask_self != 0 {
                continue;
            }
            lp.ws = saved.ws;
            lp.n_eq = saved.n_eq;
            lp.n_btm = saved.n_btm;
            lp.n_top = saved.n_top;
            lp.lterms.truncate(saved.lterms.len());
            lp.lterms.push(k);
            lp.prereq = (saved.prereq | term.prereq_right) & !lp.mask_self;
            let e_op = term.e_op;
            let mut p_btm: Option<usize> = None;
            let mut p_top: Option<usize> = None;
            if e_op & WO_EQ != 0 {
                lp.ws |= WHERE_COLUMN_EQ;
                let i_col = column_at;
                if i_col < 0 || (n_in_mul == 0 && saved.n_eq as usize == n_key_col - 1) {
                    if i_col < 0 || unique_onerow {
                        lp.ws |= WHERE_ONEROW;
                    } else {
                        lp.ws |= WHERE_UNQ_WANTED;
                    }
                }
                if depth > 1 {
                    lp.ws |= WHERE_TRANSCONS;
                }
            } else if e_op & (WO_GT | WO_GE) != 0 {
                lp.ws |= WHERE_COLUMN_RANGE | WHERE_BTM_LIMIT;
                lp.n_btm = 1;
                p_btm = Some(k);
            } else {
                lp.ws |= WHERE_COLUMN_RANGE | WHERE_TOP_LIMIT;
                lp.n_top = 1;
                p_top = Some(k);
                p_btm = if lp.ws & WHERE_BTM_LIMIT != 0 {
                    Some(lp.lterms[lp.lterms.len() - 2])
                } else {
                    None
                };
            }
            if lp.ws & WHERE_COLUMN_RANGE != 0 {
                // whereRangeScanEst without STAT4.
                let mut n_out = lp.n_out as i32;
                // whereRangeAdjust: -20 per bound, but nothing for a VNULL one.
                let adjust = |x: Option<usize>, n: i32| -> i32 {
                    match x {
                        Some(k) if !self.terms[k].vnull => n - 20,
                        _ => n,
                    }
                };
                let mut n_new = adjust(p_btm, n_out);
                n_new = adjust(p_top, n_new);
                if p_btm.is_some() && p_top.is_some() {
                    n_new -= 20;
                }
                n_out -= i32::from(p_btm.is_some()) + i32::from(p_top.is_some());
                if n_new < 10 {
                    n_new = 10;
                }
                if n_new < n_out {
                    n_out = n_new;
                }
                lp.n_out = n_out as LogEst;
            } else {
                lp.n_eq += 1;
                let n_eq = lp.n_eq as usize;
                lp.n_out += row_est[n_eq] - row_est[n_eq - 1];
            }
            let mut r_cost_idx = if probe == Probe::Ipk {
                lp.n_out + 16
            } else {
                let ix = match probe {
                    Probe::Index(i) => &t.indexes[i],
                    _ => unreachable!(),
                };
                lp.n_out + 1 + (15 * ix.sz_idx_row) / t.sz_tab_row
            };
            r_cost_idx = logest_add(r_log_size, r_cost_idx);
            lp.r_run = r_cost_idx;
            if lp.ws & (WHERE_IDX_ONLY | WHERE_IPK) == 0 {
                lp.r_run = logest_add(lp.r_run, lp.n_out + 16);
            }
            let n_out_unadjusted = lp.n_out;
            lp.r_run += n_in_mul;
            lp.n_out += n_in_mul;
            let mut adjusted = lp.clone();
            self.output_adjust(&mut adjusted, r_size);
            lp.n_out = adjusted.n_out;
            insert_loop(loops, adjusted);
            if lp.ws & WHERE_COLUMN_RANGE != 0 {
                lp.n_out = saved.n_out;
            } else {
                lp.n_out = n_out_unadjusted;
            }
            if lp.ws & WHERE_TOP_LIMIT == 0 && (lp.n_eq as usize) < n_column {
                self.add_btree_index(tab, probe, lp, n_in_mul, loops);
            }
            lp.n_out = saved.n_out;
        }
        *lp = saved;
    }

    /// `wherePathSolver` with no ORDER BY. Returns the chosen loop per level.
    fn solve(&self, loops: &mut [WLoop], n_row0: LogEst) -> Option<Vec<usize>> {
        let n_loop = self.scope.tables.len();
        let mx_choice = if n_loop <= 1 {
            1
        } else if n_loop == 2 {
            5
        } else {
            self.compute_mx_choice(loops)
        };
        #[derive(Clone)]
        struct Path {
            mask: u64,
            n_row: LogEst,
            r_cost: LogEst,
            r_unsort: LogEst,
            loops: Vec<usize>,
        }
        let mut from: Vec<Path> = alloc::vec![Path {
            mask: 0,
            n_row: n_row0,
            r_cost: 0,
            r_unsort: 0,
            loops: Vec::new(),
        }];
        for _ in 0..n_loop {
            let mut to: Vec<Path> = Vec::new();
            let mut mx_i = 0usize;
            let mut mx_cost: LogEst = 0;
            let mut mx_unsort: LogEst = 0;
            for pf in &from {
                for (li, w) in loops.iter().enumerate() {
                    if w.prereq & !pf.mask != 0 || w.mask_self & pf.mask != 0 {
                        continue;
                    }
                    if w.ws & WHERE_AUTO_INDEX != 0 && pf.n_row < 3 {
                        continue;
                    }
                    let mut r_unsort = w.r_run + pf.n_row;
                    if w.r_setup != 0 {
                        r_unsort = logest_add(w.r_setup, r_unsort);
                    }
                    r_unsort = logest_add(r_unsort, pf.r_unsort);
                    let n_out = pf.n_row + w.n_out;
                    let mask_new = pf.mask | w.mask_self;
                    let r_cost = r_unsort;
                    let r_unsort = r_unsort - 2;
                    let jj = to.iter().position(|p| p.mask == mask_new);
                    let slot = match jj {
                        None => {
                            if to.len() >= mx_choice
                                && (r_cost > mx_cost
                                    || (r_cost == mx_cost && r_unsort >= mx_unsort))
                            {
                                continue;
                            }
                            if to.len() < mx_choice {
                                to.push(Path {
                                    mask: 0,
                                    n_row: 0,
                                    r_cost: 0,
                                    r_unsort: 0,
                                    loops: Vec::new(),
                                });
                                to.len() - 1
                            } else {
                                mx_i
                            }
                        }
                        Some(j) => {
                            let p = &to[j];
                            if p.r_cost < r_cost
                                || (p.r_cost == r_cost && p.n_row < n_out)
                                || (p.r_cost == r_cost && p.n_row == n_out && p.r_unsort < r_unsort)
                                || (p.r_cost == r_cost
                                    && p.n_row == n_out
                                    && p.r_unsort == r_unsort
                                    && loop_is_no_better(
                                        &self.scope,
                                        w,
                                        &loops[*p.loops.last().unwrap()],
                                    ))
                            {
                                continue;
                            }
                            j
                        }
                    };
                    let mut nl = pf.loops.clone();
                    nl.push(li);
                    to[slot] = Path {
                        mask: mask_new,
                        n_row: n_out,
                        r_cost,
                        r_unsort,
                        loops: nl,
                    };
                    if to.len() >= mx_choice {
                        mx_i = 0;
                        mx_cost = to[0].r_cost;
                        mx_unsort = to[0].n_row;
                        for (j, p) in to.iter().enumerate().skip(1) {
                            if p.r_cost > mx_cost || (p.r_cost == mx_cost && p.r_unsort > mx_unsort)
                            {
                                mx_cost = p.r_cost;
                                mx_unsort = p.r_unsort;
                                mx_i = j;
                            }
                        }
                    }
                }
            }
            if to.is_empty() {
                return None;
            }
            from = to;
        }
        // Lowest-cost path (first on ties).
        let mut best = 0;
        for (i, p) in from.iter().enumerate().skip(1) {
            if p.r_cost < from[best].r_cost {
                best = i;
            }
        }
        Some(from.swap_remove(best).loops)
    }

    /// `computeMxChoice`, including the star-query cost adjustment.
    fn compute_mx_choice(&self, loops: &mut [WLoop]) -> usize {
        let n_loop = self.scope.tables.len();
        let mut star_used = false;
        if n_loop >= 4 {
            for fact in 0..n_loop {
                let m = 1u64 << fact;
                let mut n_dep = 0;
                let mut m_seen = 0u64;
                let mut m_self_join = 0u64;
                for w in loops.iter() {
                    if w.prereq & m != 0
                        && w.mask_self & m_seen == 0
                        && w.mask_self & m_self_join == 0
                    {
                        let same_table =
                            self.scope.tables[w.tab].meta.root == self.scope.tables[fact].meta.root;
                        if same_table {
                            m_self_join |= m;
                        } else {
                            n_dep += 1;
                            m_seen |= w.mask_self;
                        }
                    }
                }
                if n_dep <= 2 {
                    continue;
                }
                star_used = true;
                let mut mx_run = LogEst::MIN;
                for w in loops.iter() {
                    if w.tab == fact && w.r_run > mx_run {
                        mx_run = w.r_run;
                    }
                }
                if mx_run < LogEst::MAX {
                    mx_run += 1;
                }
                for w in loops.iter_mut() {
                    if w.mask_self & m_seen == 0 || !w.lterms.is_empty() {
                        continue;
                    }
                    if w.r_run < mx_run {
                        w.r_run = mx_run;
                    }
                }
            }
        }
        if star_used { 18 } else { 12 }
    }

    /// The executable access for a chosen loop.
    fn access_for(&self, lp: &WLoop, ready_before: u64) -> Option<Access> {
        let t = &self.scope.tables[lp.tab];
        let rhs = |k: usize| -> Option<Expr> {
            let term = &self.terms[k];
            self.owned_rhs(term.rhs?)
        };
        // The affinity applied to a probe value for the comparison with the
        // constrained column.
        let probe_aff = |k: usize| -> Option<Affinity> {
            let term = &self.terms[k];
            super::vdbe::side_comparison_affinity(term.rhs_aff.to_eval(), term.lhs_aff.to_eval())
        };
        let op_of = |k: usize| self.terms[k].op;
        if lp.ws & WHERE_AUTO_INDEX != 0 {
            // Every term that can drive the index once the outer levels are
            // bound, first per column, in WHERE-clause order.
            let mut keys = Vec::new();
            let mut idx_cols = 0u64;
            for (k, term) in self.terms.iter().enumerate() {
                if term.prereq_right & !ready_before != 0
                    || !self.term_can_drive_index(term, lp.tab)
                {
                    continue;
                }
                let (_, col) = term.left?;
                let bit = 1u64 << col;
                if idx_cols & bit != 0 {
                    continue;
                }
                idx_cols |= bit;
                keys.push((col as usize, rhs(k)?, probe_aff(k), term.coll));
            }
            if keys.is_empty() {
                return None;
            }
            let extras = (0..t.meta.columns.len().min(63))
                .filter(|&c| t.col_used & !idx_cols & (1u64 << c) != 0)
                .collect();
            return Some(Access::Auto { keys, extras });
        }
        let n_eq = lp.n_eq as usize;
        let range_terms = &lp.lterms[n_eq..];
        let mut lo = None;
        let mut hi = None;
        for &k in range_terms {
            let op = op_of(k)?;
            match op {
                CmpOp::Gt | CmpOp::Ge => lo = Some(k),
                CmpOp::Lt | CmpOp::Le => hi = Some(k),
                CmpOp::Eq => return None,
            }
        }
        match lp.probe {
            Probe::Ipk => {
                if n_eq == 1 {
                    Some(Access::RowidEq(rhs(lp.lterms[0])?))
                } else if lo.is_some() || hi.is_some() {
                    let b = |k: Option<usize>| -> Option<Option<(Expr, CmpOp)>> {
                        match k {
                            None => Some(None),
                            Some(k) => Some(Some((rhs(k)?, op_of(k)?))),
                        }
                    };
                    Some(Access::RowidRange(b(lo)?, b(hi)?))
                } else {
                    Some(Access::FullScan)
                }
            }
            Probe::Index(i) => {
                let mut eq = Vec::with_capacity(n_eq);
                for &k in &lp.lterms[..n_eq] {
                    eq.push((rhs(k)?, probe_aff(k)));
                }
                let b = |k: Option<usize>| -> Option<Option<Bound>> {
                    let Some(k) = k else { return Some(None) };
                    if self.terms[k].vnull {
                        return Some(Some(Bound {
                            expr: Expr::Literal(Literal::Null),
                            aff: None,
                            op: CmpOp::Gt,
                            not_null: true,
                        }));
                    }
                    Some(Some(Bound {
                        expr: rhs(k)?,
                        aff: probe_aff(k),
                        op: op_of(k)?,
                        not_null: false,
                    }))
                };
                Some(Access::Index {
                    index: i,
                    eq,
                    lo: b(lo)?,
                    hi: b(hi)?,
                    covering: lp.ws & WHERE_IDX_ONLY != 0,
                })
            }
            Probe::Auto => None,
        }
    }

    /// An owned copy of a term operand with each constant-propagated column
    /// replaced by its constant (with the column's affinity applied, as
    /// SQLite's code generator does for an `EP_FixedCol` column).
    fn owned_rhs(&self, e: &Expr) -> Option<Expr> {
        if self.fixed.is_empty() {
            return Some(e.clone());
        }
        self.subst_fixed(e)
    }

    fn subst_fixed(&self, e: &Expr) -> Option<Expr> {
        if let Some(&(cr, val)) = self.fixed.get(&node_id(e)) {
            // The constant the column stands for (itself possibly built on
            // fixed columns), with the column's affinity applied.
            let val = self.const_value(val)?;
            let aff = self.scope.col_aff(cr);
            let v = if aff > Aff::Blob {
                aff.to_eval().unwrap_or(Affinity::Blob).coerce(val)
            } else {
                val
            };
            return Some(super::value_to_literal_expr(v));
        }
        Some(match e {
            Expr::Paren(x) => Expr::Paren(Box::new(self.subst_fixed(x)?)),
            Expr::Unary { op, expr } => Expr::Unary {
                op: *op,
                expr: Box::new(self.subst_fixed(expr)?),
            },
            Expr::Binary { op, left, right } => Expr::Binary {
                op: *op,
                left: Box::new(self.subst_fixed(left)?),
                right: Box::new(self.subst_fixed(right)?),
            },
            Expr::Collate { expr, collation } => Expr::Collate {
                expr: Box::new(self.subst_fixed(expr)?),
                collation: collation.clone(),
            },
            Expr::Cast { expr, type_name } => Expr::Cast {
                expr: Box::new(self.subst_fixed(expr)?),
                type_name: type_name.clone(),
            },
            Expr::Literal(_) | Expr::Parameter(_) | Expr::Column { .. } => e.clone(),
            _ => {
                // A fixed column nested somewhere this rewriter does not reach.
                let mut nested = false;
                walk(e, &mut |x| {
                    if self.fixed.contains_key(&node_id(x)) {
                        nested = true;
                    }
                });
                if nested {
                    return None;
                }
                e.clone()
            }
        })
    }

    /// The value of a propagated constant expression.
    fn const_value(&self, val: &Expr) -> Option<Value> {
        let mut has_param = false;
        walk(val, &mut |x| has_param |= matches!(x, Expr::Parameter(_)));
        if has_param && let Some(c) = self.cacheable {
            c.set(false);
        }
        let val = self.subst_fixed(val)?;
        let ctx = EvalCtx::rowless(self.params).with_subqueries(self.conn);
        eval::eval(&val, &ctx).ok()
    }
}

/// Whether the bound parameter `p` is an integer in `0..=1` (what
/// `sqlite3ExprIsInteger` reports for a bound variable; the `-1` case needs a
/// unary minus, which never wraps a parameter here).
fn param_is_small_int(p: &Expr, params: &Params) -> bool {
    let ctx = EvalCtx::rowless(params);
    matches!(eval::eval(p, &ctx), Ok(Value::Integer(v)) if (0..=1).contains(&v))
}

/// One enclosing-scope frame as a cached correlated plan saw it.
pub(super) struct OuterSigFrame {
    cols: Vec<(String, String, Affinity, Collation)>,
    rowid: bool,
}

/// A cached join plan (or a cached decline) for one statement.
pub(super) struct PlanCacheEntry {
    /// The statement as written.
    sel: Select,
    /// `aggregates.len()` at plan time (a newly registered aggregate can change
    /// how the statement is classified).
    n_aggregates: usize,
    /// See [`Connection::outer_sig`].
    outer_sig: Vec<OuterSigFrame>,
    /// See [`Connection::schema_sig`].
    schema_sig: Vec<(u32, String)>,
    /// Each parameter whose small-integer-ness the cost model consulted.
    param_facts: Vec<(Expr, bool)>,
    plan: Option<Rc<JoinPlan>>,
}

/// `whereLoopIsNoBetter`.
fn loop_is_no_better(scope: &Scope, cand: &WLoop, base: &WLoop) -> bool {
    if cand.ws & WHERE_INDEXED == 0 || base.ws & WHERE_INDEXED == 0 {
        return true;
    }
    let sz = |w: &WLoop| match w.probe {
        Probe::Index(i) => scope.tables[w.tab].indexes[i].sz_idx_row,
        _ => 0,
    };
    sz(cand) >= sz(base)
}

/// `whereLoopCheaperProperSubset(x, y)`.
fn cheaper_proper_subset(x: &WLoop, y: &WLoop) -> bool {
    if x.r_run > y.r_run && x.n_out > y.n_out {
        return false;
    }
    if x.n_eq < y.n_eq && x.probe == y.probe {
        return true;
    }
    if x.lterms.len() >= y.lterms.len() {
        return false;
    }
    for t in &x.lterms {
        if !y.lterms.contains(t) {
            return false;
        }
    }
    !(x.ws & WHERE_IDX_ONLY != 0 && y.ws & WHERE_IDX_ONLY == 0)
}

/// `whereLoopAdjustCost`.
fn adjust_cost(loops: &[WLoop], t: &mut WLoop) {
    if t.ws & WHERE_INDEXED == 0 {
        return;
    }
    for p in loops {
        if p.tab != t.tab || p.ws & WHERE_INDEXED == 0 {
            continue;
        }
        if cheaper_proper_subset(p, t) {
            t.r_run = t.r_run.min(p.r_run);
            t.n_out = t.n_out.min(p.n_out - 1);
        } else if cheaper_proper_subset(t, p) {
            t.r_run = t.r_run.max(p.r_run);
            t.n_out = t.n_out.max(p.n_out + 1);
        }
    }
}

enum Lesser {
    Discard,
    At(usize),
    End,
}

/// `whereLoopFindLesser` starting at `start`.
fn find_lesser(loops: &[WLoop], start: usize, t: &WLoop) -> Lesser {
    for (i, p) in loops.iter().enumerate().skip(start) {
        if p.tab != t.tab {
            continue;
        }
        if p.ws & WHERE_AUTO_INDEX != 0
            && t.ws & WHERE_INDEXED != 0
            && t.ws & WHERE_COLUMN_EQ != 0
            && p.prereq & t.prereq == t.prereq
        {
            return Lesser::At(i);
        }
        if p.prereq & t.prereq == p.prereq
            && p.r_setup <= t.r_setup
            && p.r_run <= t.r_run
            && p.n_out <= t.n_out
        {
            return Lesser::Discard;
        }
        if p.prereq & t.prereq == t.prereq && p.r_run >= t.r_run && p.n_out >= t.n_out {
            return Lesser::At(i);
        }
    }
    Lesser::End
}

/// `whereLoopInsert`.
fn insert_loop(loops: &mut Vec<WLoop>, mut t: WLoop) {
    adjust_cost(loops, &mut t);
    match find_lesser(loops, 0, &t) {
        Lesser::Discard => {}
        Lesser::End => loops.push(t),
        Lesser::At(i) => {
            // Delete any later loops the template also supplants.
            let mut j = i + 1;
            while let Lesser::At(k) = find_lesser(loops, j, &t) {
                loops.remove(k);
                j = k;
            }
            loops[i] = t;
        }
    }
}
