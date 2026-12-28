//! The query planner: `WhereInfo`/`WhereLoop`/`WhereTerm` (whereInt.h) and
//! the where.c family.
//!
//! * [`whereexpr`] — whereexpr.c: splitting the WHERE clause into terms
//!   (`sqlite3WhereSplit`), `exprAnalyze` (commuting, virtual BETWEEN /
//!   `IS NOT NULL` / OR-to-IN / two-way OR combination terms, transitive
//!   `WO_EQUIV` marking, prerequisite masks).
//! * [`where_`] — where.c: the `WhereLoop` builder and its cost model
//!   (`whereLoopAddBtree`, `whereLoopAddBtreeIndex`, `whereLoopAddOr`,
//!   automatic indexes), the N-way join solver `wherePathSolver` with
//!   `wherePathSatisfiesOrderBy`, `whereShortCut`, the omit-noop-join
//!   optimization, and the automatic-index / Bloom-filter constructors.
//! * [`wherecode`] — wherecode.c: `sqlite3WhereCodeOneLoopStart` (rowid
//!   seeks and ranges, index seeks and ranges, full scans, LEFT JOIN match
//!   flags, transitive constraints) and the `EXPLAIN QUERY PLAN` text.
//!
//! This file holds the shared structures, `sqlite3WhereBegin` and
//! `sqlite3WhereEnd`.
//!
//! Partial indexes (`whereUsablePartialIndex`, `wherePartIdxExpr`),
//! indexes on expressions (`Parse.pIdxEpr`, `whereIndexExprTrans` via
//! `sqlite3IndexedExprLookup`) and WITHOUT ROWID tables are planned and
//! coded as in where.c.
//!
//! Not ported yet (the statement falls back with `Unsupported`): vector
//! comparisons against a sub-select (`(a,b) = (SELECT ...)`, which needs
//! `TK_SELECT_COLUMN`) and vector rowid ranges, virtual tables, STAT4, GROUP BY over an expression index
//! (select.c's `optimizeAggregateUseOfIndexedExpr`) and indexes on VIRTUAL
//! generated columns.

pub mod explain;
pub mod where_;
pub mod wherecode;
pub mod whereexpr;
pub mod wherevtab;

use crate::error::{Error, Result};
use crate::vm::codegen::Parse;
use crate::vm::codegen::build::{sqlite3_open_table, sqlite3_vdbe_set_p4_key_info};
use crate::vm::codegen::expr::*;
use crate::vm::codegen::tree::*;
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::{OPFLAG_FORDELETE, OPFLAG_SAVEPOSITION, OPFLAG_SEEKEQ, P4};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;

pub use where_::sqlite3_log_est_add;

/// `Bitmask`.
pub type Bitmask = u64;
/// `BMS`: bits in a [`Bitmask`].
pub const BMS: i32 = 64;
/// `MASKBIT(n)`.
pub const fn maskbit(n: i32) -> Bitmask {
    1u64 << n
}
/// `ALLBITS`.
pub const ALLBITS: Bitmask = !0;
/// `TOPBIT`.
pub const TOPBIT: Bitmask = 1u64 << (BMS - 1);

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
/// `WO_AUX`.
pub const WO_AUX: u16 = 0x0040;
/// `WO_IS`.
pub const WO_IS: u16 = 0x0080;
/// `WO_ISNULL`.
pub const WO_ISNULL: u16 = 0x0100;
/// `WO_OR`.
pub const WO_OR: u16 = 0x0200;
/// `WO_AND`.
pub const WO_AND: u16 = 0x0400;
/// `WO_EQUIV`.
pub const WO_EQUIV: u16 = 0x0800;
/// `WO_NOOP`.
pub const WO_NOOP: u16 = 0x1000;
/// `WO_ROWVAL`.
pub const WO_ROWVAL: u16 = 0x2000;
/// `WO_ALL`.
pub const WO_ALL: u16 = 0x3fff;
/// `WO_SINGLE`.
pub const WO_SINGLE: u16 = 0x01ff;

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
/// `WHERE_BOTH_LIMIT`.
pub const WHERE_BOTH_LIMIT: u32 = 0x0000_0030;
/// `WHERE_IDX_ONLY`.
pub const WHERE_IDX_ONLY: u32 = 0x0000_0040;
/// `WHERE_IPK`.
pub const WHERE_IPK: u32 = 0x0000_0100;
/// `WHERE_INDEXED`.
pub const WHERE_INDEXED: u32 = 0x0000_0200;
/// `WHERE_VIRTUALTABLE`.
pub const WHERE_VIRTUALTABLE: u32 = 0x0000_0400;
/// `WHERE_IN_ABLE`.
pub const WHERE_IN_ABLE: u32 = 0x0000_0800;
/// `WHERE_ONEROW`.
pub const WHERE_ONEROW: u32 = 0x0000_1000;
/// `WHERE_MULTI_OR`.
pub const WHERE_MULTI_OR: u32 = 0x0000_2000;
/// `WHERE_AUTO_INDEX`.
pub const WHERE_AUTO_INDEX: u32 = 0x0000_4000;
/// `WHERE_SKIPSCAN`.
pub const WHERE_SKIPSCAN: u32 = 0x0000_8000;
/// `WHERE_UNQ_WANTED`.
pub const WHERE_UNQ_WANTED: u32 = 0x0001_0000;
/// `WHERE_PARTIALIDX`.
pub const WHERE_PARTIALIDX: u32 = 0x0002_0000;
/// `WHERE_IN_EARLYOUT`.
pub const WHERE_IN_EARLYOUT: u32 = 0x0004_0000;
/// `WHERE_BIGNULL_SORT`.
pub const WHERE_BIGNULL_SORT: u32 = 0x0008_0000;
/// `WHERE_IN_SEEKSCAN`.
pub const WHERE_IN_SEEKSCAN: u32 = 0x0010_0000;
/// `WHERE_TRANSCONS`.
pub const WHERE_TRANSCONS: u32 = 0x0020_0000;
/// `WHERE_BLOOMFILTER`.
pub const WHERE_BLOOMFILTER: u32 = 0x0040_0000;
/// `WHERE_SELFCULL`.
pub const WHERE_SELFCULL: u32 = 0x0080_0000;
/// `WHERE_OMIT_OFFSET`.
pub const WHERE_OMIT_OFFSET: u32 = 0x0100_0000;
/// `WHERE_COROUTINE`.
pub const WHERE_COROUTINE: u32 = 0x0200_0000;
/// `WHERE_EXPRIDX`.
pub const WHERE_EXPRIDX: u32 = 0x0400_0000;

/// `TERM_DYNAMIC`.
pub const TERM_DYNAMIC: u16 = 0x0001;
/// `TERM_VIRTUAL`.
pub const TERM_VIRTUAL: u16 = 0x0002;
/// `TERM_CODED`.
pub const TERM_CODED: u16 = 0x0004;
/// `TERM_COPIED`.
pub const TERM_COPIED: u16 = 0x0008;
/// `TERM_ORINFO`.
pub const TERM_ORINFO: u16 = 0x0010;
/// `TERM_ANDINFO`.
pub const TERM_ANDINFO: u16 = 0x0020;
/// `TERM_OK`.
pub const TERM_OK: u16 = 0x0040;
/// `TERM_VNULL`.
pub const TERM_VNULL: u16 = 0x0080;
/// `TERM_LIKEOPT`.
pub const TERM_LIKEOPT: u16 = 0x0100;
/// `TERM_LIKECOND`.
pub const TERM_LIKECOND: u16 = 0x0200;
/// `TERM_LIKE`.
pub const TERM_LIKE: u16 = 0x0400;
/// `TERM_IS`.
pub const TERM_IS: u16 = 0x0800;
/// `TERM_VARSELECT`.
pub const TERM_VARSELECT: u16 = 0x1000;
/// `TERM_HEURTRUTH`.
pub const TERM_HEURTRUTH: u16 = 0x2000;
/// `TERM_HIGHTRUTH` (0 without STAT4).
pub const TERM_HIGHTRUTH: u16 = 0;
/// `TERM_SLICE`.
pub const TERM_SLICE: u16 = 0x8000;

/// `WHERE_ORDERBY_NORMAL`.
pub const WHERE_ORDERBY_NORMAL: u16 = 0x0000;
/// `WHERE_ORDERBY_MIN`.
pub const WHERE_ORDERBY_MIN: u16 = 0x0001;
/// `WHERE_ORDERBY_MAX`.
pub const WHERE_ORDERBY_MAX: u16 = 0x0002;
/// `WHERE_ONEPASS_DESIRED`.
pub const WHERE_ONEPASS_DESIRED: u16 = 0x0004;
/// `WHERE_ONEPASS_MULTIROW`.
pub const WHERE_ONEPASS_MULTIROW: u16 = 0x0008;
/// `WHERE_DUPLICATES_OK`.
pub const WHERE_DUPLICATES_OK: u16 = 0x0010;
/// `WHERE_OR_SUBCLAUSE`.
pub const WHERE_OR_SUBCLAUSE: u16 = 0x0020;
/// `WHERE_GROUPBY`.
pub const WHERE_GROUPBY: u16 = 0x0040;
/// `WHERE_DISTINCTBY`.
pub const WHERE_DISTINCTBY: u16 = 0x0080;
/// `WHERE_WANT_DISTINCT`.
pub const WHERE_WANT_DISTINCT: u16 = 0x0100;
/// `WHERE_SORTBYGROUP`.
pub const WHERE_SORTBYGROUP: u16 = 0x0200;
/// `WHERE_AGG_DISTINCT`.
pub const WHERE_AGG_DISTINCT: u16 = 0x0400;
/// `WHERE_ORDERBY_LIMIT`.
pub const WHERE_ORDERBY_LIMIT: u16 = 0x0800;
/// `WHERE_RIGHT_JOIN`.
pub const WHERE_RIGHT_JOIN: u16 = 0x1000;
/// `WHERE_KEEP_ALL_JOINS`.
pub const WHERE_KEEP_ALL_JOINS: u16 = 0x2000;
/// `WHERE_USE_LIMIT`.
pub const WHERE_USE_LIMIT: u16 = 0x4000;

/// `WHERE_DISTINCT_NOOP`.
pub const WHERE_DISTINCT_NOOP: u8 = 0;
/// `WHERE_DISTINCT_UNIQUE`.
pub const WHERE_DISTINCT_UNIQUE: u8 = 1;
/// `WHERE_DISTINCT_ORDERED`.
pub const WHERE_DISTINCT_ORDERED: u8 = 2;
/// `WHERE_DISTINCT_UNORDERED`.
pub const WHERE_DISTINCT_UNORDERED: u8 = 3;

/// `ONEPASS_OFF`.
pub const ONEPASS_OFF: u8 = 0;
/// `ONEPASS_SINGLE`.
pub const ONEPASS_SINGLE: u8 = 1;
/// `ONEPASS_MULTI`.
pub const ONEPASS_MULTI: u8 = 2;

/// `SQLITE_STMTSTATUS_AUTOINDEX`.
pub const SQLITE_STMTSTATUS_AUTOINDEX: u16 = 3;

/// `KEYINFO_ORDER_DESC`.
pub const KEYINFO_ORDER_DESC: u8 = 0x01;
/// `KEYINFO_ORDER_BIGNULL`.
pub const KEYINFO_ORDER_BIGNULL: u8 = 0x02;

/// A reference to a [`WhereTerm`]: its `uid` (C compares `WhereTerm*`
/// pointers; terms of OR/AND sub-clauses live in other arrays, so a unique
/// id stands in for the address). [`TERM_NONE`] is the NULL slot a
/// skip-scan leaves in `aLTerm[]`.
pub type TermRef = u32;
/// The NULL entry of `aLTerm[]`.
pub const TERM_NONE: TermRef = u32::MAX;

/// One term of a WHERE clause (`struct WhereTerm`).
#[derive(Debug, Clone, Default)]
pub struct WhereTerm {
    /// `pExpr` (owned: `exprCommute` and the IS-NULL folding rewrite it).
    pub p_expr: Expr,
    /// `truthProb`.
    pub truth_prob: LogEst,
    /// `wtFlags` (`TERM_*`).
    pub wt_flags: u16,
    /// `eOperator` (`WO_*`).
    pub e_operator: u16,
    /// `nChild`.
    pub n_child: u8,
    /// `eMatchOp`.
    pub e_match_op: u8,
    /// `iParent`.
    pub i_parent: i32,
    /// `leftCursor`.
    pub left_cursor: i32,
    /// `u.x.leftColumn`.
    pub left_column: i32,
    /// `u.x.iField`.
    pub i_field: i32,
    /// `u.pOrInfo` (`eOperator == WO_OR`).
    pub or_info: Option<Box<WhereOrInfo>>,
    /// `u.pAndInfo->wc` (`eOperator == WO_AND`).
    pub and_info: Option<Box<WhereClause>>,
    /// `prereqRight`.
    pub prereq_right: Bitmask,
    /// `prereqAll`.
    pub prereq_all: Bitmask,
    /// The term's identity (see [`TermRef`]).
    pub uid: TermRef,
}

/// `struct WhereClause`.
#[derive(Debug, Clone, Default)]
pub struct WhereClause {
    /// `op`: `TK_AND` or `TK_OR`.
    pub op: u8,
    /// `hasOr`.
    pub has_or: bool,
    /// `nBase`: terms through the last non-virtual one.
    pub n_base: usize,
    /// `a[]` (`nTerm` is `a.len()`).
    pub a: Vec<WhereTerm>,
}

/// `struct WhereOrInfo`.
#[derive(Debug, Clone, Default)]
pub struct WhereOrInfo {
    /// `wc`: the OR-connected subterms.
    pub wc: WhereClause,
    /// `indexable`.
    pub indexable: Bitmask,
}

/// `struct WhereMaskSet`.
#[derive(Debug, Clone, Default)]
pub struct WhereMaskSet {
    /// `bVarSelect`.
    pub b_var_select: bool,
    /// `ix[]` (`n` is `ix.len()`).
    pub ix: Vec<i32>,
}

impl WhereMaskSet {
    /// `createMask`.
    pub fn create_mask(&mut self, i_cursor: i32) {
        self.ix.push(i_cursor);
    }
    /// `sqlite3WhereGetMask`.
    pub fn get_mask(&self, i_cursor: i32) -> Bitmask {
        for (i, &c) in self.ix.iter().enumerate() {
            if c == i_cursor {
                return maskbit(i as i32);
            }
        }
        0
    }
}

/// `struct WhereLoop` (btree loops).
#[derive(Debug, Clone, Default)]
pub struct WhereLoop {
    /// `prereq`.
    pub prereq: Bitmask,
    /// `maskSelf`.
    pub mask_self: Bitmask,
    /// `iTab`: position in the FROM clause.
    pub i_tab: u8,
    /// `iSortIdx`.
    pub i_sort_idx: u8,
    /// `rSetup`.
    pub r_setup: LogEst,
    /// `rRun`.
    pub r_run: LogEst,
    /// `nOut`.
    pub n_out: LogEst,
    /// `u.btree.nEq`.
    pub n_eq: u16,
    /// `u.btree.nBtm`.
    pub n_btm: u16,
    /// `u.btree.nTop`.
    pub n_top: u16,
    /// `u.btree.nDistinctCol`.
    pub n_distinct_col: u16,
    /// `u.btree.pIndex`; `None` for the rowid pseudo-index (`sPk`).
    pub p_index: Option<Rc<Index>>,
    /// `wsFlags`.
    pub ws_flags: u32,
    /// `nSkip`.
    pub n_skip: u16,
    /// `aLTerm[]` (`nLTerm` is `a_l_term.len()`).
    pub a_l_term: Vec<TermRef>,
    /// Subqueries area: `u.btree.pOrderBy`, the ORDER BY of a FROM-clause
    /// subquery scanned by this loop.
    pub sub_order_by: Option<ExprList>,
    /// Virtual-table area: `u.vtab` (`wsFlags & WHERE_VIRTUALTABLE`).
    pub u_vtab: WhereVtab,
}

/// `WhereLoop.u.vtab`: the plan a virtual table's `xBestIndex` chose.
#[derive(Debug, Clone, Default)]
pub struct WhereVtab {
    /// `idxNum`.
    pub idx_num: i32,
    /// `idxStr`.
    pub idx_str: Option<String>,
    /// `isOrdered`: number of ORDER BY terms the scan delivers in order.
    pub is_ordered: i8,
    /// `omitMask`: terms that need not be tested.
    pub omit_mask: u16,
    /// `bOmitOffset`: the OFFSET is applied by the module.
    pub b_omit_offset: bool,
    /// `bIdxNumHex`: show `idxNum` as hex in EXPLAIN QUERY PLAN.
    pub b_idx_num_hex: bool,
    /// `mHandleIn`: IN terms the module handles (`sqlite3_vtab_in`).
    pub m_handle_in: u32,
}

/// `struct InLoop`.
#[derive(Debug, Clone, Default)]
pub struct InLoop {
    /// `iCur`.
    pub i_cur: i32,
    /// `addrInTop`.
    pub addr_in_top: i32,
    /// `iBase`.
    pub i_base: i32,
    /// `nPrefix`.
    pub n_prefix: i32,
    /// `lblNull`.
    pub lbl_null: i32,
    /// `eEndLoopOp`.
    pub e_end_loop_op: u8,
}

/// `struct WhereRightJoin`.
#[derive(Debug, Clone, Default)]
pub struct WhereRightJoin {
    /// `iMatch`.
    pub i_match: i32,
    /// `regBloom`.
    pub reg_bloom: i32,
    /// `regReturn`.
    pub reg_return: i32,
    /// `addrSubrtn`.
    pub addr_subrtn: i32,
    /// `endSubrtn`.
    pub end_subrtn: i32,
}

/// `struct WhereLevel`.
#[derive(Debug, Clone, Default)]
pub struct WhereLevel {
    /// `iLeftJoin`.
    pub i_left_join: i32,
    /// `iTabCur`.
    pub i_tab_cur: i32,
    /// `iIdxCur`.
    pub i_idx_cur: i32,
    /// `addrBrk`.
    pub addr_brk: i32,
    /// `addrHalt`.
    pub addr_halt: i32,
    /// `addrNxt`.
    pub addr_nxt: i32,
    /// `addrSkip`.
    pub addr_skip: i32,
    /// `addrCont`.
    pub addr_cont: i32,
    /// `addrDeleteCont`.
    pub addr_delete_cont: i32,
    /// `addrFirst`.
    pub addr_first: i32,
    /// `addrBody`.
    pub addr_body: i32,
    /// `addrVisit`: the first instruction after the loop's start (the
    /// scan status' "rows visited" counter).
    pub addr_visit: i32,
    /// `regBignull`.
    pub reg_bignull: i32,
    /// `addrBignull`.
    pub addr_bignull: i32,
    /// `iLikeRepCntr`.
    pub i_like_rep_cntr: u32,
    /// `addrLikeRep`.
    pub addr_like_rep: i32,
    /// `regFilter`.
    pub reg_filter: i32,
    /// `pRJ`.
    pub p_rj: Option<WhereRightJoin>,
    /// `iFrom`.
    pub i_from: u8,
    /// `op`: the loop-closing opcode.
    pub op: u8,
    /// `p3`.
    pub p3: i32,
    /// `p5`.
    pub p5: u16,
    /// `p1`.
    pub p1: i32,
    /// `p2`.
    pub p2: i32,
    /// `u.in.aInLoop[]`.
    pub a_in_loop: Vec<InLoop>,
    /// `u.pCoveringIdx`.
    pub p_covering_idx: Option<Rc<Index>>,
    /// `pWLoop`.
    pub w_loop: WhereLoop,
    /// `notReady`.
    pub not_ready: Bitmask,
}

/// `struct WhereInfo`.
#[derive(Debug, Clone, Default)]
pub struct WhereInfo {
    /// `pTabList`.
    pub p_tab_list: SrcList,
    /// `pOrderBy`.
    pub p_order_by: Option<ExprList>,
    /// `pResultSet`.
    pub p_result_set: Option<ExprList>,
    /// `pSelect != 0`.
    pub has_select: bool,
    /// `pSelect->pEList->nExpr`.
    pub n_select_cols: i32,
    /// `aiCurOnePass[]`.
    pub ai_cur_one_pass: [i32; 2],
    /// `iContinue`.
    pub i_continue: i32,
    /// `iBreak`.
    pub i_break: i32,
    /// `savedNQueryLoop`.
    pub saved_n_query_loop: i16,
    /// `wctrlFlags`.
    pub wctrl_flags: u16,
    /// `iLimit`.
    pub i_limit: LogEst,
    /// `nOBSat`.
    pub n_ob_sat: i8,
    /// `eOnePass`.
    pub e_one_pass: u8,
    /// `eDistinct`.
    pub e_distinct: u8,
    /// `bDeferredSeek`.
    pub b_deferred_seek: bool,
    /// `untestedTerms`.
    pub untested_terms: bool,
    /// `bOrderedInnerLoop`.
    pub b_ordered_inner_loop: bool,
    /// `sorted`.
    pub sorted: bool,
    /// `bStarDone`.
    pub b_star_done: bool,
    /// `bStarUsed`.
    pub b_star_used: bool,
    /// `nRowOut`.
    pub n_row_out: LogEst,
    /// `iTop`.
    pub i_top: i32,
    /// `iEndWhere`.
    pub i_end_where: i32,
    /// `pLoops`.
    pub p_loops: Vec<WhereLoop>,
    /// `revMask`.
    pub rev_mask: Bitmask,
    /// `sWC`.
    pub wc: WhereClause,
    /// `sMaskSet`.
    pub mask_set: WhereMaskSet,
    /// `a[]` (`nLevel` is `levels.len()`).
    pub levels: Vec<WhereLevel>,
    /// The next unused [`TermRef`].
    pub n_uid: u32,
    /// Virtual-table area: `pSelect->iOffset` (the OFFSET counter a
    /// virtual table that applies the OFFSET zeroes).
    pub vtab_i_offset: i32,
}

impl WhereInfo {
    /// `sqlite3WhereOutputRowCount`.
    pub fn output_row_count(&self) -> LogEst {
        self.n_row_out
    }
    /// `sqlite3WhereIsDistinct`.
    pub fn is_distinct(&self) -> u8 {
        self.e_distinct
    }
    /// `sqlite3WhereIsOrdered`.
    pub fn is_ordered(&self) -> i32 {
        i32::from(self.n_ob_sat.max(0))
    }
    /// `sqlite3WhereIsSorted`.
    pub fn is_sorted(&self) -> bool {
        self.sorted
    }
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
    /// `sqlite3WhereMightRerunAfterWrite`.
    pub fn might_rerun_after_write(&self) -> bool {
        self.n_ob_sat > 0 || self.e_distinct == WHERE_DISTINCT_ORDERED
    }
    /// `sqlite3WhereOrderByLimitOptLabel`.
    pub fn order_by_limit_opt_label(&self) -> i32 {
        if !self.b_ordered_inner_loop {
            return self.i_continue;
        }
        let inner = self.levels.last().expect("a level");
        if inner.p_rj.is_some() {
            return self.i_continue;
        }
        if inner.addr_nxt != 0 {
            inner.addr_nxt
        } else {
            inner.addr_cont
        }
    }
    /// `sqlite3WhereMinMaxOptEarlyOut`.
    pub fn min_max_opt_early_out(&self, p: &mut Parse) {
        if !self.b_ordered_inner_loop {
            return;
        }
        if self.n_ob_sat == 0 {
            return;
        }
        for i in (0..self.levels.len()).rev() {
            let inner = &self.levels[i];
            if inner.w_loop.ws_flags & WHERE_COLUMN_IN != 0 {
                p.v.goto(inner.addr_nxt);
                return;
            }
        }
        p.v.goto(self.i_break);
    }

    /// The main-clause index of the term `r`.
    pub fn term_idx(&self, r: TermRef) -> usize {
        self.wc
            .a
            .iter()
            .position(|t| t.uid == r)
            .expect("term of the main WHERE clause")
    }
}

/// `exprIsDeterministic`: no non-constant function call.
fn expr_is_deterministic(e: &Expr) -> bool {
    if e.op == TK_FUNCTION && !e.has(EP_ConstFunc) {
        return false;
    }
    if e.op == TK_SELECT || e.has(EP_xIsSelect) {
        // sqlite3SelectWalkFail: subqueries are not walked (and fail).
        return e.op != TK_SELECT && !e.has(EP_xIsSelect);
    }
    e.p_left.as_deref().is_none_or(expr_is_deterministic)
        && e.p_right.as_deref().is_none_or(expr_is_deterministic)
        && e.x_list
            .as_ref()
            .is_none_or(|l| l.a.iter().all(|it| expr_is_deterministic(&it.p_expr)))
}

/// `goto whereBeginError` after `if( pParse->nErr )`: `sqlite3WhereBegin`
/// returns 0 and the select fails (its caller, coding a subquery, goes on).
fn where_begin_error(p: &mut Parse, m: alloc::string::String) -> Error {
    p.select_abort = true;
    Error::Error(m)
}

/// `sqlite3WhereBegin`.
///
/// `i_aux_arg` is the first index cursor for one-pass DML, the index cursor
/// with `WHERE_OR_SUBCLAUSE`, or the LIMIT with `WHERE_USE_LIMIT`.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_where_begin(
    p: &mut Parse,
    p_tab_list: &SrcList,
    p_where: Option<&Expr>,
    p_order_by: Option<&ExprList>,
    p_result_set: Option<&ExprList>,
    p_select: Option<&Select>,
    mut wctrl_flags: u16,
    i_aux_arg: i32,
) -> Result<WhereInfo> {
    cov!(wctrl_flags);
    if p.schema.has_stat && !p.schema.stat1_loaded {
        // The connection applies sqlite_stat1 to the schema it compiles
        // against (`VmSchema::with_stat1`) whenever the tables exist.
        return Err(crate::vm::codegen::internal_error(
            "planning without the sqlite_stat1 statistics",
        ));
    }
    let mut p_order_by = p_order_by;
    if p_order_by.is_some_and(|o| o.n_expr() >= BMS) {
        p_order_by = None;
        wctrl_flags &= !WHERE_WANT_DISTINCT;
        wctrl_flags |= WHERE_KEEP_ALL_JOINS;
    }
    if p_tab_list.a.len() as i32 > BMS {
        let msg = alloc::format!("at most {BMS} tables in a join");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    let n_tab_list = if wctrl_flags & WHERE_OR_SUBCLAUSE != 0 {
        1
    } else {
        p_tab_list.a.len()
    };
    let mut w = WhereInfo {
        p_tab_list: p_tab_list.clone(),
        p_order_by: p_order_by.cloned(),
        p_result_set: p_result_set.cloned(),
        has_select: p_select.is_some(),
        n_select_cols: p_select.map_or(0, |s| s.p_e_list.n_expr()),
        ai_cur_one_pass: [-1, -1],
        wctrl_flags,
        i_limit: if wctrl_flags & WHERE_USE_LIMIT != 0 {
            i_aux_arg as LogEst
        } else {
            0
        },
        saved_n_query_loop: p.n_query_loop,
        vtab_i_offset: p_select.map_or(0, |s| s.i_offset),
        ..WhereInfo::default()
    };
    w.levels = alloc::vec![WhereLevel::default(); n_tab_list];
    w.i_break = p.make_label();
    w.i_continue = w.i_break;

    // Split the WHERE clause into AND-connected terms.
    whereexpr::sqlite3_where_split(&mut w.wc, &mut w.n_uid, p_where, TK_AND);

    if n_tab_list == 0 {
        if let Some(ob) = &w.p_order_by {
            w.n_ob_sat = ob.n_expr() as i8;
        }
        if wctrl_flags & WHERE_WANT_DISTINCT != 0 {
            w.e_distinct = WHERE_DISTINCT_UNIQUE;
        }
        if p_select.is_some_and(|s| s.sel_flags & SF_MultiValue == 0) {
            where_::sqlite3_vdbe_explain(p, 0, "SCAN CONSTANT ROW".into());
        }
    } else {
        for item in &p_tab_list.a {
            w.mask_set.create_mask(item.i_cursor);
            // Virtual-table area: sqlite3WhereTabFuncArgs.
            if item.func_args.is_some() {
                crate::vm::codegen::vtab::sqlite3_where_tab_func_args(
                    p,
                    item,
                    &mut w.wc,
                    &mut w.n_uid,
                )?;
            }
            let Some(tab) = &item.p_tab else {
                // Every FROM term has its table once the SELECT is expanded.
                return Err(crate::vm::codegen::internal_error(
                    "FROM term without a table",
                ));
            };
            // The key expressions and WHERE clauses of partial and
            // expression indexes, for exprAnalyze and the loop builder.
            load_index_exprs(p, tab)?;
        }
    }

    // Analyze all of the subexpressions.
    whereexpr::sqlite3_where_expr_analyze(p, &mut w)?;
    if let Some(sel) = p_select
        && sel.p_limit.is_some()
    {
        // sqlite3WhereAddLimit: virtual tables only.
        crate::vm::codegen::vtab::sqlite3_where_add_limit(
            p,
            &mut w.wc,
            &mut w.n_uid,
            sel,
            p_tab_list,
        );
    }
    if let Some(m) = p.z_err_msg.clone() {
        return Err(where_begin_error(p, m));
    }

    // The False-WHERE-Term-Bypass optimization.
    for ii in 0..w.wc.n_base {
        let t = &w.wc.a[ii];
        if t.wt_flags & TERM_VIRTUAL != 0 {
            continue;
        }
        let x = &t.p_expr;
        if t.prereq_all == 0
            && (n_tab_list == 0 || expr_is_deterministic(x))
            && !(x.has(EP_InnerON) && p_tab_list.a[0].jointype & JT_LTORJ != 0)
        {
            sqlite3_expr_if_false(p, x, w.i_break, SQLITE_JUMPIFNULL)?;
            w.wc.a[ii].wt_flags |= TERM_CODED;
        }
    }

    if wctrl_flags & WHERE_WANT_DISTINCT != 0 {
        let rs = w.p_result_set.clone().unwrap_or_default();
        if where_::is_distinct_redundant(p, &w, &rs)? {
            w.e_distinct = WHERE_DISTINCT_UNIQUE;
        } else if w.p_order_by.is_none() {
            w.wctrl_flags |= WHERE_DISTINCTBY;
            w.p_order_by = w.p_result_set.clone();
        }
    }

    // Construct the WhereLoop objects.
    if n_tab_list != 1 || !where_::where_short_cut(p, &mut w)? {
        where_::where_loop_add_all(p, &mut w, p_select)?;
        where_::where_path_solver(p, &mut w, 0)?;
        if w.p_order_by.is_some() {
            where_::where_interstage_heuristic(&mut w);
            let n = if w.n_row_out < 0 { 1 } else { w.n_row_out + 1 };
            where_::where_path_solver(p, &mut w, n)?;
        }
        if w.wctrl_flags & WHERE_WANT_DISTINCT != 0 {
            w.n_row_out -= 30;
        }
    }
    // whereReverseScanOrder (`PRAGMA reverse_unordered_selects`): every
    // loop but a materialized CTE with an ORDER BY of its own runs in
    // reverse.
    if w.p_order_by.is_none()
        && p.trig.db_flags & crate::vm::codegen::trigger::SQLITE_ReverseOrder != 0
    {
        for (ii, item) in p_tab_list.a.iter().enumerate().take(64) {
            let keep = item
                .cte_use
                .as_ref()
                .is_some_and(|u| u.borrow().e_m10d == crate::vm::codegen::tree::M10d_Yes)
                && item
                    .p_select
                    .as_ref()
                    .is_some_and(|s| s.p_order_by.is_some());
            if !keep {
                w.rev_mask |= 1u64 << ii;
            }
        }
    }
    // `if( pParse->nErr ) goto whereBeginError;`: an error the
    // False-WHERE-Term-Bypass coded (a row value as a WHERE term) stops the
    // statement before its loop body codes anything.
    if let Some(m) = p.z_err_msg.clone() {
        return Err(where_begin_error(p, m));
    }

    // Attempt to omit tables from a join that do not affect the result.
    let mut not_ready: Bitmask = !0;
    if w.levels.len() >= 2
        && p_result_set.is_some()
        && wctrl_flags & (WHERE_AGG_DISTINCT | WHERE_KEEP_ALL_JOINS) == 0
    {
        not_ready = where_::where_omit_noop_join(&mut w, not_ready);
    }
    let n_tab_list = w.levels.len();

    // Bloom filters only come from sqlite_stat1 (TF_HasStat1).
    if w.levels.len() >= 2 && !w.might_rerun_after_write() {
        where_::where_check_if_bloom_filter_is_useful(&mut w);
    }
    p.n_query_loop += w.n_row_out;

    // One-pass UPDATE/DELETE.
    let mut b_fordelete = 0u16;
    if wctrl_flags & WHERE_ONEPASS_DESIRED != 0 {
        let ws = w.levels[0].w_loop.ws_flags;
        let b_onerow = ws & WHERE_ONEROW != 0;
        if b_onerow
            || (wctrl_flags & WHERE_ONEPASS_MULTIROW != 0
                && !p_tab_list.a[0]
                    .p_tab
                    .as_ref()
                    .is_some_and(|t| t.is_virtual())
                && (ws & WHERE_MULTI_OR == 0 || wctrl_flags & WHERE_DUPLICATES_OK != 0))
        {
            w.e_one_pass = if b_onerow {
                ONEPASS_SINGLE
            } else {
                ONEPASS_MULTI
            };
            let has_rowid = p_tab_list.a[0]
                .p_tab
                .as_ref()
                .is_some_and(|t| t.has_rowid());
            if has_rowid && ws & WHERE_IDX_ONLY != 0 {
                if wctrl_flags & WHERE_ONEPASS_MULTIROW != 0 {
                    b_fordelete = OPFLAG_FORDELETE;
                }
                w.levels[0].w_loop.ws_flags = ws & !WHERE_IDX_ONLY;
            }
        }
    }

    // Open all tables and indexes.
    for ii in 0..n_tab_list {
        let i_from = w.levels[ii].i_from as usize;
        let item = &p_tab_list.a[i_from];
        let tab = item.p_tab.clone().expect("resolved FROM term");
        let i_db = tab.i_db;
        w.levels[ii].addr_brk = p.make_label();
        w.levels[ii].addr_halt = if ii == 0 || item.jointype & JT_LEFT != 0 {
            w.levels[ii].addr_brk
        } else if w.levels[ii - 1].p_rj.is_some() {
            w.levels[ii - 1].addr_brk
        } else {
            w.levels[ii - 1].addr_halt
        };
        let lp_flags = w.levels[ii].w_loop.ws_flags;
        if tab.tab_flags
            & (crate::vm::codegen::subquery::TF_Ephemeral | crate::vm::codegen::subquery::TF_IsView)
            != 0
        {
            // Subqueries area: a subquery, CTE or view needs no cursor
            // opened here (it is a co-routine or materialized).
        } else if lp_flags & WHERE_VIRTUALTABLE != 0 {
            // Virtual-table area.
            let vt = tab.vtab.clone().expect("virtual table");
            p.v.add_op4(OP_VOpen, item.i_cursor, 0, 0, P4::Vtab(vt));
        } else if tab.is_virtual() {
            // noop
        } else if (lp_flags & WHERE_IDX_ONLY == 0 && wctrl_flags & WHERE_OR_SUBCLAUSE == 0)
            || item.jointype & (JT_LTORJ | JT_RIGHT) != 0
        {
            let op = if w.e_one_pass != ONEPASS_OFF {
                w.ai_cur_one_pass[0] = item.i_cursor;
                OP_OpenWrite
            } else {
                OP_OpenRead
            };
            sqlite3_open_table(p, item.i_cursor, i_db, &tab, op);
            if w.e_one_pass == ONEPASS_OFF
                && tab.n_col() < BMS
                && tab.tab_flags & (TF_HAS_GENERATED | TF_WITHOUT_ROWID) == 0
                && lp_flags & (WHERE_AUTO_INDEX | WHERE_BLOOMFILTER) == 0
            {
                let mut b = item.col_used;
                let mut n = 0;
                while b != 0 {
                    b >>= 1;
                    n += 1;
                }
                let addr = p.v.current_addr() - 1;
                p.v.change_p4(addr, P4::Int32(n));
            }
            p.v.change_p5(b_fordelete);
            if ii >= 2
                && item.jointype & (JT_LTORJ | JT_LEFT) == 0
                && w.levels[ii].addr_halt == w.levels[0].addr_halt
            {
                p.v.add_op2(OP_IfEmpty, item.i_cursor, w.i_break);
            }
        } else {
            crate::vm::codegen::build::sqlite3_table_lock(p, i_db, tab.tnum, false, &tab.name);
        }
        if lp_flags & WHERE_INDEXED != 0 {
            let ix = w.levels[ii].w_loop.p_index.clone().expect("indexed loop");
            let mut op = OP_OpenRead;
            let i_index_cur;
            if !tab.has_rowid() && ix.is_primary_key() && wctrl_flags & WHERE_OR_SUBCLAUSE != 0 {
                // One term of an OR-optimization using the PRIMARY KEY of a
                // WITHOUT ROWID table: no separate index cursor.
                i_index_cur = w.levels[ii].i_tab_cur;
                op = 0;
            } else if w.e_one_pass != ONEPASS_OFF {
                let pos = tab
                    .p_index
                    .iter()
                    .position(|j| Rc::ptr_eq(j, &ix))
                    .expect("index of table") as i32;
                i_index_cur = i_aux_arg + pos;
                op = OP_OpenWrite;
                w.ai_cur_one_pass[1] = i_index_cur;
            } else if i_aux_arg != 0 && wctrl_flags & WHERE_OR_SUBCLAUSE != 0 {
                i_index_cur = i_aux_arg;
                op = OP_ReopenIdx;
            } else {
                i_index_cur = p.n_tab;
                p.n_tab += 1;
                if ix.b_has_expr {
                    where_::where_add_indexed_expr(p, &ix, &tab, i_index_cur, item)?;
                }
                if ix.p_part_idx_where.is_some() && item.jointype & JT_RIGHT == 0 {
                    where_::where_part_idx_expr(p, &ix, &tab, i_index_cur, item)?;
                }
            }
            w.levels[ii].i_idx_cur = i_index_cur;
            if op != 0 {
                p.v.add_op3(op, i_index_cur, ix.tnum as i32, i_db);
                sqlite3_vdbe_set_p4_key_info(p, &ix)?;
                if lp_flags & WHERE_CONSTRAINT != 0
                    && lp_flags & (WHERE_COLUMN_RANGE | WHERE_SKIPSCAN) == 0
                    && lp_flags & WHERE_BIGNULL_SORT == 0
                    && lp_flags & WHERE_IN_SEEKSCAN == 0
                    && w.wctrl_flags & WHERE_ORDERBY_MIN == 0
                    && w.e_distinct != WHERE_DISTINCT_ORDERED
                {
                    p.v.change_p5(OPFLAG_SEEKEQ);
                }
                p.v.comment(ix.name.clone());
            }
        }
        if i_db >= 0 {
            p.code_verify_schema(i_db);
        }
        if item.jointype & JT_RIGHT != 0 {
            // The right-join match table and its Bloom filter.
            let mut rj = WhereRightJoin {
                i_match: p.n_tab,
                ..WhereRightJoin::default()
            };
            p.n_tab += 1;
            p.n_mem += 1;
            rj.reg_return = p.n_mem;
            p.v.add_op2(OP_Null, 0, rj.reg_return);
            let b_bloomable = if tab.has_rowid() {
                let addr = p.v.add_op2(OP_OpenEphemeral, rj.i_match, 1);
                let mut ki = KeyInfo::alloc(1, 0);
                ki.a_coll[0] = None;
                ki.a_sort_flags[0] = 0;
                p.v.change_p4(addr, P4::KeyInfo(Rc::new(ki)));
                true
            } else {
                let pk = tab.pk_index().expect("WITHOUT ROWID PRIMARY KEY").clone();
                p.v.add_op2(OP_OpenEphemeral, rj.i_match, pk.n_key_col as i32);
                sqlite3_vdbe_set_p4_key_info(p, &pk)?;
                where_::index_bloomable(&pk, pk.n_key_col as usize)
            };
            if b_bloomable {
                p.n_mem += 1;
                rj.reg_bloom = p.n_mem;
                p.v.add_op2(OP_Blob, 65536, rj.reg_bloom);
            }
            w.levels[ii].w_loop.ws_flags &= !WHERE_IDX_ONLY;
            // RIGHT JOIN output order needs an actual sort.
            w.n_ob_sat = 0;
            w.e_distinct = WHERE_DISTINCT_UNORDERED;
            w.levels[ii].p_rj = Some(rj);
        }
    }
    w.i_top = p.v.current_addr();

    // Generate the code to do the search.
    for ii in 0..n_tab_list {
        // `if( pParse->nErr ) goto whereBeginError`: an error recorded
        // while coding an outer loop (a misused aggregate) stops here.
        if let Some(m) = p.z_err_msg.clone() {
            return Err(where_begin_error(p, m));
        }
        let ws_flags = w.levels[ii].w_loop.ws_flags;
        let src = &w.p_tab_list.a[w.levels[ii].i_from as usize];
        if src.is_materialized {
            // Subqueries area: run the materialization subroutine.
            let (reg, addr, corr) = (
                src.subq_reg_return,
                src.subq_addr_fill_sub,
                src.is_correlated,
            );
            let name = crate::vm::codegen::subquery::src_item_name_alt2(src);
            let i_once = if corr { 0 } else { p.v.add_op0(OP_Once) };
            p.v.add_op2(OP_Gosub, reg, addr);
            p.v.comment(alloc::format!("materialize {name}"));
            if i_once != 0 {
                p.v.jump_here(i_once);
            }
        }
        if ws_flags & (WHERE_AUTO_INDEX | WHERE_BLOOMFILTER) != 0 {
            if ws_flags & WHERE_AUTO_INDEX != 0 {
                where_::construct_automatic_index(p, &mut w, not_ready, ii)?;
            } else {
                where_::sqlite3_construct_bloom_filter(p, &mut w, ii, not_ready)?;
            }
        }
        let addr_explain = wherecode::sqlite3_where_explain_one_scan(p, &w, ii, wctrl_flags);
        w.levels[ii].addr_body = p.v.current_addr();
        not_ready = wherecode::sqlite3_where_code_one_loop_start(p, &mut w, ii, not_ready)?;
        w.i_continue = w.levels[ii].addr_cont;
        if ws_flags & WHERE_MULTI_OR == 0 && wctrl_flags & WHERE_OR_SUBCLAUSE == 0 {
            wherecode::sqlite3_where_add_scan_status(p, &w, ii, addr_explain);
        }
    }
    w.i_end_where = p.v.current_addr();
    Ok(w)
}

/// `sqlite3WhereEnd`.
pub fn sqlite3_where_end(p: &mut Parse, mut w: WhereInfo) -> Result<()> {
    let i_end = p.v.current_addr();
    let n_rj = w.levels.iter().filter(|l| l.p_rj.is_some()).count() as u8;
    let mut addr_seek = 0;
    let n_level = w.levels.len();
    for i in (0..n_level).rev() {
        if w.levels[i].p_rj.is_some() {
            // End the subroutine that forms the interior of the RIGHT JOIN
            // table's loop.
            p.resolve_label(w.levels[i].addr_cont);
            w.levels[i].addr_cont = p.make_label();
            let end = p.v.current_addr();
            let rj = w.levels[i].p_rj.as_mut().expect("right join");
            rj.end_subrtn = end;
            let (reg_return, addr_subrtn) = (rj.reg_return, rj.addr_subrtn);
            p.v.add_op3(OP_Return, reg_return, addr_subrtn, 1);
        }
        let level = &w.levels[i];
        let lp = &level.w_loop;
        if level.op != OP_Noop
            && w.e_distinct == WHERE_DISTINCT_ORDERED
            && i == n_level - 1
            && lp.ws_flags & WHERE_INDEXED != 0
        {
            let idx = lp.p_index.clone().expect("indexed loop");
            let n = lp.n_distinct_col as i32;
            // (`aiRowLogEst[]` has nColumn+1 slots in SQLite, zero past
            // nKeyCol: a distinct column count reaching into the rowid
            // reads 0.)
            if idx.has_stat1
                && n > 0
                && idx.ai_row_log_est.get(n as usize).copied().unwrap_or(0) >= 36
            {
                let r1 = p.n_mem + 1;
                let mut addr_if_null = 0;
                if level.i_left_join != 0 {
                    addr_if_null = p.v.add_op2(OP_IfNullRow, level.i_idx_cur, r1);
                }
                for j in 0..n {
                    p.v.add_op3(OP_Column, level.i_idx_cur, j, r1 + j);
                }
                p.n_mem += n + 1;
                let op = if level.op == OP_Prev {
                    OP_SeekLT
                } else {
                    OP_SeekGT
                };
                addr_seek = p.v.add_op4_int(op, level.i_idx_cur, 0, r1, n);
                p.v.add_op2(OP_Goto, 1, level.p2);
                if level.i_left_join != 0 {
                    p.v.jump_here(addr_if_null);
                }
            }
        }
        if w.p_tab_list.a[w.levels[i].i_from as usize].from_exists {
            // Subqueries area: an EXISTS-to-JOIN loop breaks out of itself
            // on its first row.
            p.v.add_op2(OP_Goto, 0, w.levels[i].addr_brk);
            p.v.comment(alloc::format!("EXISTS break {i}"));
        }
        let level = &w.levels[i];
        let lp = &level.w_loop;
        if level.addr_delete_cont != 0 {
            let i_bypass = p.v.add_op0(OP_Goto);
            p.resolve_label(level.addr_delete_cont);
            p.v.add_op1(OP_Delete, level.i_idx_cur);
            p.v.change_p5(OPFLAG_SAVEPOSITION);
            p.v.comment("delete useless auto-index entry");
            p.v.jump_here(i_bypass);
        }
        p.resolve_label(level.addr_cont);
        if level.op != OP_Noop {
            p.v.add_op3(level.op, level.p1, level.p2, level.p3);
            p.v.change_p5(level.p5);
            if addr_seek != 0 {
                p.v.jump_here(addr_seek);
                addr_seek = 0;
            }
            if level.reg_bignull != 0 {
                p.resolve_label(level.addr_bignull);
                p.v.add_op2(OP_DecrJumpZero, level.reg_bignull, level.p2 - 1);
            }
        }
        if level.addr_nxt != level.addr_brk {
            p.resolve_label(level.addr_nxt);
        }
        if level.addr_like_rep != 0 {
            p.v.add_op2(
                OP_DecrJumpZero,
                (level.i_like_rep_cntr >> 1) as i32,
                level.addr_like_rep,
            );
        }
        if lp.ws_flags & WHERE_IN_ABLE != 0 && !level.a_in_loop.is_empty() {
            for p_in in level.a_in_loop.iter().rev() {
                if p_in.e_end_loop_op == OP_Noop {
                    continue;
                }
                if p_in.n_prefix != 0 {
                    let b_early_out = lp.ws_flags & WHERE_VIRTUALTABLE == 0
                        && lp.ws_flags & WHERE_IN_EARLYOUT != 0;
                    if level.i_left_join != 0 {
                        let a = p.v.current_addr() + 2 + i32::from(b_early_out);
                        p.v.add_op3(OP_IfNullRow, p_in.i_cur, a, p_in.i_base);
                    }
                    if b_early_out {
                        let a = p.v.current_addr() + 2;
                        p.v.add_op4_int(
                            OP_IfNoHope,
                            level.i_idx_cur,
                            a,
                            p_in.i_base,
                            p_in.n_prefix,
                        );
                    }
                }
                p.resolve_label(p_in.lbl_null);
                p.v.add_op2(p_in.e_end_loop_op, p_in.i_cur, p_in.addr_in_top);
                p.v.jump_here(p_in.addr_in_top - 1);
            }
        }
        p.resolve_label(level.addr_brk);
        if let Some(rj) = &level.p_rj {
            p.v.add_op3(OP_Return, rj.reg_return, 0, 1);
        }
        if level.addr_skip != 0 {
            p.v.goto(level.addr_skip);
            let name = lp
                .p_index
                .as_ref()
                .map(|i| i.name.clone())
                .unwrap_or_default();
            p.v.comment(alloc::format!("next skip-scan on {name}"));
            p.v.jump_here(level.addr_skip);
            p.v.jump_here(level.addr_skip - 2);
        }
        if level.i_left_join != 0 {
            let ws = lp.ws_flags;
            let addr = p.v.add_op1(OP_IfPos, level.i_left_join);
            if ws & WHERE_IDX_ONLY == 0 {
                p.v.add_op1(OP_NullRow, level.i_tab_cur);
            }
            if ws & WHERE_INDEXED != 0
                || (ws & WHERE_MULTI_OR != 0 && level.p_covering_idx.is_some())
            {
                if ws & WHERE_MULTI_OR != 0 {
                    let ix = level.p_covering_idx.clone().expect("covering index");
                    let i_db = w.p_tab_list.a[level.i_from as usize]
                        .p_tab
                        .as_ref()
                        .map_or(0, |t| t.i_db.max(0));
                    p.v.add_op3(OP_ReopenIdx, level.i_idx_cur, ix.tnum as i32, i_db);
                    sqlite3_vdbe_set_p4_key_info(p, &ix)?;
                }
                p.v.add_op1(OP_NullRow, level.i_idx_cur);
            }
            if ws & WHERE_IN_ABLE != 0 {
                for p_in in &level.a_in_loop {
                    if p_in.e_end_loop_op != OP_Noop {
                        p.v.add_op1(OP_NullRow, p_in.i_cur);
                    }
                }
            }
            if level.addr_like_rep != 0 {
                p.v.add_op2(OP_Integer, 0, (level.i_like_rep_cntr >> 1) as i32);
            }
            if level.op == OP_Return {
                p.v.add_op2(OP_Gosub, level.p1, level.addr_first);
            } else {
                p.v.goto(level.addr_first);
            }
            p.v.jump_here(addr);
        }
    }

    for i_lvl in 0..w.levels.len() {
        if w.levels[i_lvl].p_rj.is_some() {
            // Output the unmatched rows of the right operand.
            wherecode::sqlite3_where_right_join_loop(p, &mut w, i_lvl)?;
            continue;
        }
        let level = &mut w.levels[i_lvl];
        let item = &w.p_tab_list.a[level.i_from as usize];
        let tab = item.p_tab.clone().expect("resolved FROM term");
        if item.via_coroutine {
            // Subqueries area: a co-routine's columns are registers.
            translate_column_to_copy(p, level.addr_body, level.i_tab_cur, item.subq_reg_result, 0);
            continue;
        }
        let lp = &mut level.w_loop;
        let p_idx = if lp.ws_flags & (WHERE_INDEXED | WHERE_IDX_ONLY) != 0 {
            lp.p_index.clone()
        } else if lp.ws_flags & WHERE_MULTI_OR != 0 {
            level.p_covering_idx.clone()
        } else {
            None
        };
        let Some(idx) = p_idx else { continue };
        let last = if w.e_one_pass == ONEPASS_OFF || !tab.has_rowid() {
            i_end
        } else {
            w.i_end_where
        };
        if idx.b_has_expr {
            disable_indexed_exprs(p, level.i_idx_cur);
        }
        let pk = if tab.has_rowid() {
            None
        } else {
            tab.pk_index().cloned()
        };
        let mut rewrite_explain = false;
        let mut k = level.addr_body + 1;
        while k < last {
            let op = p.v.get_op(k);
            k += 1;
            if op.p1 != level.i_tab_cur {
                continue;
            }
            if op.opcode == OP_Column || op.opcode == OP_Offset {
                // where.c: OP_Offset's column number is not translated.
                let x = if op.opcode == OP_Offset {
                    op.p2 as i16
                } else {
                    match &pk {
                        Some(pk) => pk.ai_column[op.p2 as usize],
                        None => tab.storage_column_to_table(op.p2 as i16),
                    }
                };
                let x = idx.table_column_to_index(x);
                if x >= 0 {
                    op.p2 = x;
                    op.p1 = level.i_idx_cur;
                } else if lp.ws_flags & (WHERE_IDX_ONLY | WHERE_EXPRIDX) != 0 {
                    if lp.ws_flags & WHERE_IDX_ONLY != 0 {
                        let msg = "internal query planner error".to_string();
                        p.error_msg(msg.clone());
                        return Err(Error::Error(msg));
                    }
                    // Not a covering index after all: rewrite the plan line.
                    lp.ws_flags &= !WHERE_EXPRIDX;
                    rewrite_explain = true;
                }
            } else if op.opcode == OP_Rowid {
                op.p1 = level.i_idx_cur;
                op.opcode = OP_IdxRowid;
            } else if op.opcode == OP_IfNullRow {
                op.p1 = level.i_idx_cur;
            }
        }
        if rewrite_explain && (p.explain_top == 2 || where_::is_stmt_scanstatus(p)) {
            // sqlite3WhereAddExplainText on the loop's OP_Explain.
            let addr = w.levels[i_lvl].addr_body - 1;
            if p.v.get_op(addr).opcode == OP_Explain {
                let z = wherecode::where_explain_text(&w, i_lvl, w.wctrl_flags);
                p.v.change_p4(addr, P4::Dynamic(z.into_bytes()));
            }
        }
    }
    p.resolve_label(w.i_break);
    p.n_query_loop = w.saved_n_query_loop;
    p.sq.within_rj_subrtn -= n_rj;
    Ok(())
}

/// `translateColumnToCopy`: turn the `OP_Column` / `OP_Rowid` reads of
/// cursor `i_tab_cur` from `i_start` on into `OP_Copy` from the registers
/// at `i_register` / `OP_Sequence` on `i_autoidx_cur`.
pub fn translate_column_to_copy(
    p: &mut Parse,
    i_start: i32,
    i_tab_cur: i32,
    i_register: i32,
    i_autoidx_cur: i32,
) {
    let i_end = p.v.current_addr();
    for k in i_start..i_end {
        let op = p.v.get_op(k);
        if op.p1 != i_tab_cur {
            continue;
        }
        if op.opcode == OP_Column {
            op.opcode = OP_Copy;
            op.p1 = op.p2 + i_register;
            op.p2 = op.p3;
            op.p3 = 0;
            op.p5 = 2;
        } else if op.opcode == OP_Rowid {
            op.opcode = OP_Sequence;
            op.p1 = i_autoidx_cur;
        }
    }
}

use alloc::string::{String, ToString};

// ---------------------------------------------------------------------
// Partial and expression indexes: `Parse.pIdxEpr`, `Parse.pIdxPartExpr`.
// ---------------------------------------------------------------------

/// One entry of `Parse.pIdxEpr` or `Parse.pIdxPartExpr` (`struct
/// IndexedExpr`).
#[derive(Debug, Clone)]
pub struct IndexedExpr {
    /// `pExpr`: the indexed expression (`pIdxEpr`) or the constant that
    /// replaces a column (`pIdxPartExpr`).
    pub p_expr: Expr,
    /// `iDataCur`: the table cursor (-1 once disabled).
    pub i_data_cur: i32,
    /// `iIdxCur`: the index cursor.
    pub i_idx_cur: i32,
    /// `iIdxCol`: the index column (`pIdxEpr`) or the table column
    /// (`pIdxPartExpr`).
    pub i_idx_col: i32,
    /// `bMaybeNullRow`: the index may be on the NULL row of an outer join.
    pub b_maybe_null_row: bool,
    /// `aff`.
    pub aff: u8,
    /// `zIdxName`.
    pub z_idx_name: String,
}

/// The key expressions (`aColExpr`) and the WHERE clause (`pPartIdxWhere`)
/// of an index, resolved against its table as `sqlite3ResolveSelfReference`
/// does (column references carry `iTable == -1`).
#[derive(Debug, Default)]
pub struct IndexExprs {
    /// `aColExpr->a[i].pExpr` for each `XN_EXPR` column (else `None`).
    pub a_col_expr: Vec<Option<Expr>>,
    /// `pPartIdxWhere`.
    pub p_part_idx_where: Option<Expr>,
}

/// The planner's part of `Parse` (planner package 2).
#[derive(Debug, Default)]
pub struct WhereParse {
    /// `pIdxEpr` (the list head is the last element).
    pub p_idx_epr: Vec<IndexedExpr>,
    /// `pIdxPartExpr` (the list head is the last element).
    pub p_idx_part_expr: Vec<IndexedExpr>,
    /// The resolved expressions of the partial and expression indexes of
    /// the tables being planned (keyed by the index object).
    pub idx_exprs: Vec<(Rc<Index>, Rc<IndexExprs>)>,
}

/// The resolved expressions of index `ix`, when it is a partial or an
/// expression index whose table [`load_index_exprs`] has seen.
pub fn index_exprs(p: &Parse, ix: &Index) -> Option<Rc<IndexExprs>> {
    p.wh.idx_exprs
        .iter()
        .find(|(i, _)| core::ptr::eq(&**i, ix))
        .map(|(_, x)| x.clone())
}

/// Resolve the key expressions and WHERE clauses of the partial and
/// expression indexes of `tab` (done once per statement).
pub fn load_index_exprs(p: &mut Parse, tab: &Table) -> Result<()> {
    use crate::vm::codegen::delete::index_self_expr;
    use crate::vm::codegen::resolve::{NC_IdxExpr, NC_PartIdx};
    for ix in &tab.p_index {
        if ix.a_col_expr.is_empty() && ix.p_part_idx_where.is_none() {
            continue;
        }
        if p.wh.idx_exprs.iter().any(|(i, _)| Rc::ptr_eq(i, ix)) {
            continue;
        }
        let mut x = IndexExprs::default();
        for (j, &c) in ix.ai_column.iter().enumerate() {
            let e = match ix.a_col_expr.get(j) {
                Some(Some(ae)) if c == XN_EXPR => {
                    Some(index_self_expr(p, tab, ae, -1, NC_IdxExpr)?)
                }
                _ => None,
            };
            x.a_col_expr.push(e);
        }
        if let Some(w) = &ix.p_part_idx_where {
            x.p_part_idx_where = Some(index_self_expr(p, tab, w, -1, NC_PartIdx)?);
        }
        p.wh.idx_exprs.push((ix.clone(), Rc::new(x)));
    }
    Ok(())
}

/// `indexedExprCompare`: whether `e` differs from the indexed expression.
pub(crate) fn indexed_expr_compare(ie: &IndexedExpr, e: &Expr, i_data_cur: i32) -> bool {
    if sqlite3_expr_compare(Some(e), Some(&ie.p_expr), i_data_cur) != 0 {
        return true;
    }
    let expr_aff = sqlite3_expr_affinity(e);
    (expr_aff <= SQLITE_AFF_BLOB && ie.aff != SQLITE_AFF_BLOB)
        || (expr_aff == SQLITE_AFF_TEXT && ie.aff != SQLITE_AFF_TEXT)
        || (expr_aff >= SQLITE_AFF_NUMERIC && ie.aff != SQLITE_AFF_NUMERIC)
}

/// `sqlite3IndexedExprLookup`: when `e` is an indexed expression of
/// `Parse.pIdxEpr`, read it from the index into `target`.
pub fn sqlite3_indexed_expr_lookup(p: &mut Parse, e: &Expr, target: i32) -> Result<Option<i32>> {
    for i in (0..p.wh.p_idx_epr.len()).rev() {
        let ie = &p.wh.p_idx_epr[i];
        let mut i_data_cur = ie.i_data_cur;
        if i_data_cur < 0 {
            continue;
        }
        if p.i_self_tab != 0 {
            if ie.i_data_cur != p.i_self_tab - 1 {
                continue;
            }
            i_data_cur = -1;
        }
        if indexed_expr_compare(ie, e, i_data_cur) {
            continue;
        }
        // A function that might set a subtype is not read from an index
        // when it is itself an argument of another function.
        if e.has(crate::vm::codegen::resolve::EP_SubtArg)
            && crate::vm::codegen::subquery::expr_can_return_subtype(e)
        {
            continue;
        }
        // Never read a constant from an index (it may be coded outside the
        // loop that uses the index).
        if sqlite3_expr_is_constant(e) {
            return Ok(None);
        }
        let ie = ie.clone();
        let comment = alloc::format!("{} expr-column {}", ie.z_idx_name, ie.i_idx_col);
        if ie.b_maybe_null_row {
            // On the NULL row of an outer join, compute the expression.
            let addr = p.v.current_addr();
            p.v.add_op3(OP_IfNullRow, ie.i_idx_cur, addr + 3, target);
            p.v.add_op3(OP_Column, ie.i_idx_cur, ie.i_idx_col, target);
            p.v.comment(comment);
            p.v.goto(0);
            let saved = core::mem::take(&mut p.wh.p_idx_epr);
            let r = sqlite3_expr_code(p, e, target);
            p.wh.p_idx_epr = saved;
            r?;
            p.v.jump_here(addr + 2);
        } else {
            p.v.add_op3(OP_Column, ie.i_idx_cur, ie.i_idx_col, target);
            p.v.comment(comment);
        }
        return Ok(Some(target));
    }
    Ok(None)
}

/// `exprPartidxExprLookup`: when column `e` is fixed to a constant by the
/// WHERE clause of the partial index driving its loop, code that constant.
pub fn expr_partidx_expr_lookup(p: &mut Parse, e: &Expr, i_target: i32) -> Result<Option<i32>> {
    for i in (0..p.wh.p_idx_part_expr.len()).rev() {
        let ie = &p.wh.p_idx_part_expr[i];
        if e.i_column as i32 != ie.i_idx_col || e.i_table != ie.i_data_cur {
            continue;
        }
        let ie = ie.clone();
        let mut addr = 0;
        let ok_const_factor = p.ok_const_factor;
        if ie.b_maybe_null_row {
            // OP_IfNullRow can overwrite the result register: recompute.
            addr = p.v.add_op1(OP_IfNullRow, ie.i_idx_cur);
            p.ok_const_factor = false;
        }
        let ret = sqlite3_expr_code_target(p, Some(&ie.p_expr), i_target)?;
        p.v.add_op4(OP_Affinity, ret, 1, 0, P4::Dynamic(alloc::vec![ie.aff]));
        if crate::vm::codegen::subquery::expr_can_return_subtype(&ie.p_expr) {
            // Values read from columns have no subtype.
            p.v.add_op1(OP_ClrSubtype, ret);
        }
        if addr != 0 {
            p.ok_const_factor = ok_const_factor;
            p.v.jump_here(addr);
            p.v.change_p3(addr, ret);
        }
        return Ok(Some(ret));
    }
    Ok(None)
}

/// `disableIndexedExprs`: the loop owning index cursor `i_idx_cur` ended.
pub fn disable_indexed_exprs(p: &mut Parse, i_idx_cur: i32) {
    for ie in &mut p.wh.p_idx_epr {
        if ie.i_idx_cur == i_idx_cur {
            ie.i_data_cur = -1;
            ie.i_idx_cur = -1;
        }
    }
}
