//! Subqueries (select.c, expr.c, resolve.c): FROM-clause subqueries and
//! views (`selectExpander`'s FROM-term lookups, `sqlite3ExpandSubquery`,
//! `sqlite3ViewGetColumnNames`, `sqlite3ColumnsFromExprList`,
//! `sqlite3SubqueryColumnTypes`), the name contexts of correlated
//! subqueries (`resolveExprStep`'s `TK_SELECT`/`TK_EXISTS`/`TK_IN` case and
//! the `NameContext.pNext` chain), and expression subqueries
//! (`sqlite3CodeSubselect`, the subroutine signatures of
//! `sqlite3CodeRhsOfIN`, `isCandidateForInOpt`).
//!
//! CTEs (`WITH`) live in [`super::cte`]; the FROM-clause subquery code
//! generation of `sqlite3Select` (co-routines, materialization,
//! flattening) in `select.rs`.
//!
//! # Name contexts
//!
//! SQLite links the `NameContext` of a subquery to the context of the
//! expression holding it (`pNext`). Here the enclosing contexts are frames
//! of [`SubqueryParse::nc_stack`]: when name resolution reaches a subquery,
//! the current context's FROM list is moved into a new frame (and moved back
//! afterwards), so `lookupName` can search outward and count references
//! (`nRef`) to decide whether the subquery is correlated.

use super::Parse;
use super::expr::*;
use super::resolve::{NC_SelfRef, NC_Subquery, NameContext};
use super::select::{
    SF_Compound, SRT_Coroutine, SRT_EphemTab, SRT_Exists, SRT_Mem, TK_ALL,
    sqlite3_resolve_select_names, sqlite3_select, sqlite3_select_dest_init, sqlite3_select_expand,
    sqlite3_select_parse, sqlite3_select_prep_tree,
};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::schema::{CollSeq, Column, SQLITE_AFF_BLOB, SQLITE_AFF_FLEXNUM, SQLITE_AFF_NONE};
use crate::vm::schema::{OE_DEFAULT, SQLITE_AFF_NUMERIC, SQLITE_AFF_TEXT, Table};
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// `TF_Ephemeral`: an ephemeral table (subquery, CTE).
pub const TF_Ephemeral: u32 = 0x0000_4000;
/// `TF_NoVisibleRowid`: no user-visible "rowid" column.
pub const TF_NoVisibleRowid: u32 = 0x0000_0200;
/// `IsView(pTab)` (`eTabType == TABTYP_VIEW`), kept in an unused `tabFlags`
/// bit since `Table` has no `eTabType`.
pub const TF_IsView: u32 = 0x8000_0000;

/// One enclosing name context (`NameContext` reached through `pNext`).
#[derive(Debug, Default)]
pub struct NcFrame {
    /// `pSrcList`, moved out of the context while a subquery resolves.
    pub src: SrcList,
    /// `nRef`: references resolved to this context or beyond.
    pub n_ref: i32,
    /// `ncFlags`.
    pub nc_flags: u32,
    /// `nNestedSelect`: FROM-clause subqueries being resolved with this
    /// context as their outer context.
    pub n_nested_select: u32,
    /// `uNC.pEList` when the context has `NC_UEList` (lookupName's alias
    /// search of an outer context), moved out of `p.agg.p_e_list` while the
    /// subquery resolves.
    pub ue_list: Option<ExprList>,
}

/// `struct SubrtnSig`: the signature of an IN-operator RHS subroutine.
#[derive(Debug, Default, Clone)]
pub struct SubrtnSig {
    /// `selId`.
    pub sel_id: u32,
    /// `zAff`.
    pub z_aff: Vec<u8>,
    /// `iAddr`.
    pub i_addr: i32,
    /// `regReturn`.
    pub reg_return: i32,
    /// `iTable`.
    pub i_table: i32,
    /// `bComplete`.
    pub b_complete: bool,
}

/// The subquery state of a `Parse`.
#[derive(Debug, Default)]
pub struct SubqueryParse {
    /// `pParse->pWith` (innermost last).
    pub with_stack: Vec<Rc<With>>,
    /// The enclosing name contexts (innermost last).
    pub nc_stack: Vec<NcFrame>,
    /// `pWalker->eCode` of `sqlite3SelectExpand`: renumber `selId`s (the
    /// selects of a view).
    pub renumber_sel_id: bool,
    /// `bHasExists`.
    pub b_has_exists: bool,
    /// The `nTabRef` of each view this statement expanded (by `iDb` and
    /// lower-cased name), counting the schema's own reference.
    pub view_refs: alloc::collections::BTreeMap<(i32, String), u32>,
    /// The views whose column names are being computed (C marks them with
    /// `nCol = -1`): meeting one again is a circular definition.
    pub views_busy: Vec<String>,
    /// `mSubrtnSig`.
    pub m_subrtn_sig: u8,
    /// The `P4_SUBRTNSIG` operands coded so far, in address order.
    pub sigs: Vec<SubrtnSig>,
    /// EXPLAIN QUERY PLAN: addresses of the `OP_OpenEphemeral`s whose plan
    /// lines are ported (IN right-hand sides, materializations).
    pub eqp_ephemeral: Vec<i32>,
    /// `withinRJSubrtn`: the depth of RIGHT JOIN subroutines being coded.
    pub within_rj_subrtn: u8,
    /// The subqueries shared by `TK_SELECT_COLUMN` nodes (C's common
    /// `pLeft` pointer), keyed by [`Expr::sel_col_key`].
    pub select_cols: Vec<SelectColShared>,
    /// The last `TK_SELECT_COLUMN` sharing key handed out.
    pub n_select_col_key: u32,
    /// `pNext!=0` of the next select [`super::select::sqlite3_select`]
    /// codes (the left part of a UNION ALL compound).
    pub select_has_next: bool,
    /// `pNext!=0` of the compound `multiSelect` is coding.
    pub multi_select_has_next: bool,
    /// PRAGMA table_list (added at the end): the views whose columns
    /// `view_get_column_names` computed (`pTab->nCol` set as a side
    /// effect), with their column counts.
    pub views_computed: Vec<(String, i32)>,
    /// The error selectExpander left with the walk going on (`pParse->nErr`
    /// set by a `*` with nothing to expand): the next select expanded stops
    /// once its FROM terms are looked up, and the outermost expansion
    /// fails with it. (Added at the end.)
    pub expand_err: Option<Error>,
    /// The error recorded before a subquery's partial resolution (see
    /// `resolve_expr_subselect`): `pParse->nErr` stays set for the
    /// subqueries nested in what it still resolves.
    pub probe_err: Option<String>,
    /// The depth of `sqlite3SelectExpand` walks in progress.
    pub expand_depth: u32,
}

/// The state C keeps in the `TK_SELECT` node that several
/// `TK_SELECT_COLUMN` nodes point to (`pLeft->iTable`, `pLeft->op2` and
/// its `EP_Subrtn` / `y.sub`).
#[derive(Debug, Clone, Default)]
pub struct SelectColShared {
    /// The sharing key.
    pub key: u32,
    /// `pLeft->iTable`: the first result register (0 = not coded yet).
    pub i_table: i32,
    /// `pLeft->op2`: `withinRJSubrtn` when it was coded.
    pub op2: u8,
    /// `EP_Subrtn` / `y.sub` of the coded subquery.
    pub sub: SubrtnState,
}

/// `++pParse->nSelect`.
pub fn next_sel_id(p: &mut Parse) -> u32 {
    p.vars.n_select += 1;
    p.vars.n_select
}

/// `sqlite3IsBinary`.
pub fn coll_is_binary(c: &CollSeq) -> bool {
    c.name.eq_ignore_ascii_case("BINARY")
}

// ---------------------------------------------------------------------
// Parse actions.
// ---------------------------------------------------------------------

/// Parse a subquery met while converting an expression (`LP select RP`):
/// the parse actions need the parser state, which `expr_from_ast` carries
/// in its `VarList`.
///
/// On the recursion path of nested subqueries: the `Parse` and the
/// `Select` live on the heap, keeping this frame small.
pub fn parse_subselect(vars: &mut VarList, s: &ast::Select) -> Result<Box<Select>> {
    let Some(schema) = vars.schema.clone() else {
        // Expression conversion of a statement always carries its schema.
        return Err(super::internal_error("subquery outside a statement"));
    };
    let mut tp = boxed_parse(schema);
    tp.vars = core::mem::take(vars);
    let r = super::select::sqlite3_select_parse_boxed(&mut tp, s);
    *vars = core::mem::take(&mut tp.vars);
    r
}

/// A `Parse` on the heap, built in a frame of its own.
#[inline(never)]
fn boxed_parse(schema: Rc<crate::vm::schema::VmSchema>) -> Box<Parse> {
    Box::new(Parse::new(schema))
}

/// The FROM term `(SELECT ...) AS alias` (`sqlite3SrcListAppendFromTerm`
/// with a subquery).
pub fn src_item_subquery(p: &mut Parse, sub: &ast::Select, t: &ast::TableRef) -> Result<SrcItem> {
    if t.index_hint.is_some() {
        // `(SELECT …) INDEXED BY x` is a syntax error.
        return Err(super::internal_error("index hint on a subquery"));
    }
    let mut sel = sqlite3_select_parse(p, sub)?;
    if sub.nested_from {
        // parse.y's `LP seltablist RP` term: `SELECT * FROM <join>`.
        sel.sel_flags |= super::tree::SF_NestedFrom;
    }
    Ok(SrcItem {
        z_alias: t.alias.clone(),
        p_select: Some(Box::new(sel)),
        i_cursor: -1,
        ..SrcItem::default()
    })
}

/// A FROM name that may be a CTE in scope or a view: left unresolved for
/// `selectExpander`. `None` for an ordinary table name.
pub fn src_item_deferred(p: &mut Parse, t: &ast::TableRef) -> Result<Option<SrcItem>> {
    let maybe_cte = t.schema.is_none()
        && p.vars
            .cte_names
            .iter()
            .any(|n| n.eq_ignore_ascii_case(&t.name));
    let maybe_view = !maybe_cte
        && matches!(
            super::build::sqlite3_locate_db(p, t.schema.as_deref(), &t.name),
            Ok(super::build::Located::View(..))
        );
    if !maybe_cte && !maybe_view {
        return Ok(None);
    }
    Ok(Some(SrcItem {
        z_name: t.name.clone(),
        z_alias: t.alias.clone(),
        z_database: t.schema.clone(),
        // Looked up by selectExpander (resolveFromTermToCte quotes the
        // name; a view has no indexes: sqlite3IndexedByLookup).
        not_indexed: matches!(t.index_hint, Some(ast::IndexHint::NotIndexed)),
        z_indexed_by: match &t.index_hint {
            Some(ast::IndexHint::IndexedBy(z)) => Some(z.clone()),
            _ => None,
        },
        i_cursor: -1,
        ..SrcItem::default()
    }))
}

// ---------------------------------------------------------------------
// selectExpander: FROM terms.
// ---------------------------------------------------------------------

/// `%!S` of a FROM term (printf.c `etSRCITEM`).
pub fn src_item_name(item: &SrcItem) -> String {
    if let Some(a) = &item.z_alias {
        return a.clone();
    }
    if !item.z_name.is_empty() {
        return match &item.z_database {
            Some(db) if item.p_select.is_none() => format!("{db}.{}", item.z_name),
            _ => item.z_name.clone(),
        };
    }
    match &item.p_select {
        Some(sel) if sel.sel_flags & SF_NestedFrom != 0 => format!("(join-{})", sel.sel_id),
        Some(sel) if sel.sel_flags & SF_MultiValue != 0 => {
            format!("{}-ROW VALUES CLAUSE", item.values_n_row)
        }
        Some(sel) => format!("(subquery-{})", sel.sel_id),
        None => String::new(),
    }
}

/// `%!S` of a `SrcItem` (printf.c `etSRCITEM` with `flag_altform2`): the
/// name (of the table, view or CTE) before the alias.
pub fn src_item_name_alt2(item: &SrcItem) -> String {
    if item.z_name.is_empty() {
        return src_item_name(item);
    }
    match &item.z_database {
        Some(db) if item.p_select.is_none() => format!("{db}.{}", item.z_name),
        _ => item.z_name.clone(),
    }
}

/// `sqlite3SrcListAssignCursors`: give every FROM term without one a
/// cursor, recursing into the FROM clause of subqueries.
pub fn src_list_assign_cursors(p: &mut Parse, src: &mut SrcList) {
    for it in &mut src.a {
        if it.i_cursor >= 0 {
            continue;
        }
        it.i_cursor = p.n_tab;
        p.n_tab += 1;
        if let Some(sub) = it.p_select.as_deref_mut() {
            src_list_assign_cursors(p, &mut sub.p_src);
        }
    }
}

/// `convertCompoundSelectToSubquery` over the FROM-clause subqueries of
/// `src` (and theirs), ahead of the cursor assignment that recurses into
/// them.
fn convert_from_subqueries(src: &mut SrcList) {
    for it in &mut src.a {
        let mut cur = it.p_select.as_deref_mut();
        if let Some(s) = cur.as_deref_mut()
            && super::select::needs_convert_compound_select_to_subquery(s)
        {
            super::select::convert_compound_select_to_subquery(s);
        }
        while let Some(s) = cur {
            convert_from_subqueries(&mut s.p_src);
            cur = s.p_prior.as_deref_mut();
        }
    }
}

/// The FROM part of `selectExpander`: `selId` renumbering of view copies,
/// pushing the WITH clause, cursor assignment, and the lookup of every FROM
/// term (subquery, CTE, view or table).
pub fn select_expander_from(p: &mut Parse, sel: &mut Select) -> Result<()> {
    if p.sq.renumber_sel_id {
        // Renumber selId because it has been copied from a view.
        sel.sel_id = next_sel_id(p);
    }
    if !p.sq.with_stack.is_empty() && sel.sel_flags & SF_View != 0 {
        let mut w = sel.p_with.as_deref().cloned().unwrap_or_default();
        w.b_view = true;
        sel.p_with = Some(Rc::new(w));
    }
    if let Some(w) = &sel.p_with {
        p.sq.with_stack.push(w.clone());
    }
    // The walk of convertCompoundSelectToSubquery ran over the whole tree
    // before any cursor was assigned.
    convert_from_subqueries(&mut sel.p_src);
    src_list_assign_cursors(p, &mut sel.p_src);
    for i in 0..sel.p_src.a.len() {
        if let Some(tab) = &sel.p_src.a[i].p_tab {
            // A virtual table (looked up by the parser actions):
            // sqlite3ViewGetColumnNames connects it.
            if tab.vtab.is_some() {
                let tab = Rc::clone(tab);
                super::vtab::sqlite3_vtab_call_connect(p, &tab)?;
            }
            continue;
        }
        // (a quoted empty name, `FROM "" AS x`, is a table name: no such
        // table)
        if sel.p_src.a[i].z_name.is_empty() && sel.p_src.a[i].p_select.is_some() {
            // A sub-query in the FROM clause.
            let mut sub = sel.p_src.a[i].p_select.take().expect("subquery");
            let r = sqlite3_select_expand(p, &mut sub);
            sel.p_src.a[i].p_select = Some(sub);
            r?;
            sqlite3_expand_subquery(&mut sel.p_src.a[i]);
            // `return pParse->nErr ? SQLITE_ERROR : SQLITE_OK;`
            if let Some(e) = p.sq.expand_err.take() {
                return Err(e);
            }
        } else if !super::cte::resolve_from_term_to_cte(p, &mut sel.p_src.a[i])? {
            locate_table_item(p, &mut sel.p_src.a[i])?;
        }
        // Locate the index named by the INDEXED BY clause, if any.
        indexed_by_lookup(p, &mut sel.p_src.a[i])?;
    }
    Ok(())
}

/// `SF_ComplexResult`: the result set uses functions or subqueries.
pub fn select_set_complex_result(sel: &mut Select) {
    if sel
        .p_e_list
        .a
        .iter()
        .any(|it| it.p_expr.has(EP_HasFunc | EP_Subquery))
    {
        sel.sel_flags |= SF_ComplexResult;
    }
}

/// An ephemeral `Table` (`sqlite3DbMallocZero(sizeof(Table))` +
/// `nRowLogEst = 200`, `iPKey = -1`).
pub fn ephemeral_table(name: String, a_col: Vec<Column>, tab_flags: u32) -> Table {
    Table {
        name,
        tnum: 0,
        a_col,
        i_pkey: -1,
        key_conf: OE_DEFAULT,
        tab_flags,
        n_row_log_est: 200,
        sz_tab_row: 0,
        p_index: Vec::new(),
        // sqlite3SchemaToIndex(db, 0) for an ephemeral table: no schema.
        i_db: if tab_flags & TF_Ephemeral != 0 {
            -32768
        } else {
            0
        },
        checks: Vec::new(),
        has_fkeys: false,
        check_names: Vec::new(),
        p_fkey: Vec::new(),
        vtab: None,
    }
}

/// `sqlite3ExpandSubquery`: the transient `Table` of a FROM subquery.
pub fn sqlite3_expand_subquery(item: &mut SrcItem) {
    let name = src_item_name_alt2(item);
    let sel = item.p_select.as_deref().expect("subquery");
    let mut left = sel;
    while let Some(pr) = &left.p_prior {
        left = pr;
    }
    let cols = sqlite3_columns_from_expr_list(&left.p_e_list);
    // `pTab->eTabType = TABTYP_VIEW`.
    item.p_tab = Some(Rc::new(ephemeral_table(
        name,
        cols,
        TF_Ephemeral | TF_NoVisibleRowid | TF_IsView,
    )));
}

/// `sqlite3IsTrueOrFalse`.
fn is_true_or_false(z: &str) -> bool {
    z.eq_ignore_ascii_case("true") || z.eq_ignore_ascii_case("false")
}

/// A result column of a subquery table (`Column` zero-initialized).
fn column_named(name: String) -> Column {
    Column {
        name,
        z_type: None,
        affinity: 0,
        sz_est: 0,
        not_null: 0,
        col_flags: 0,
        z_coll: None,
        default: None,
        generated: None,
        default_text: None,
    }
}

/// `sqlite3ColumnsFromExprList`: unique column names for a result set.
pub fn sqlite3_columns_from_expr_list(list: &ExprList) -> Vec<Column> {
    let mut out: Vec<Column> = Vec::with_capacity(list.a.len());
    for (i, x) in list.a.iter().enumerate() {
        let z: Option<String> = if x.z_e_name.is_some() && x.e_e_name == ENAME_NAME {
            x.z_e_name.clone()
        } else {
            let c = sqlite3_expr_skip_collate_and_likely(&x.p_expr);
            if c.op == TK_COLUMN
                && let Some(tab) = &c.y_tab
            {
                let mut i_col = c.i_column as i32;
                if i_col < 0 {
                    i_col = tab.i_pkey as i32;
                }
                Some(if i_col >= 0 {
                    tab.a_col[i_col as usize].name.clone()
                } else {
                    "rowid".to_string()
                })
            } else if c.op == TK_ID {
                c.u_token.clone()
            } else {
                x.z_e_name.clone()
            }
        };
        let mut name = match z {
            Some(z) if !is_true_or_false(&z) => z,
            _ => format!("column{}", i + 1),
        };
        // Make the name unique.
        let mut cnt: u32 = 0;
        let mut col_flags = 0;
        while let Some(k) = out.iter().position(|c| c.name.eq_ignore_ascii_case(&name)) {
            if list.a[k].b_using_term {
                col_flags |= crate::vm::schema::COLFLAG_NOEXPAND;
            }
            let b = name.as_bytes();
            let mut n_name = b.len();
            if n_name > 0 {
                let mut j = n_name - 1;
                while j > 0 && b[j].is_ascii_digit() {
                    j -= 1;
                }
                if b[j] == b':' {
                    n_name = j;
                }
            }
            cnt += 1;
            name = format!("{}:{}", &name[..n_name], cnt);
        }
        if x.b_no_expand {
            col_flags |= crate::vm::schema::COLFLAG_NOEXPAND;
        }
        let mut col = column_named(name);
        col.col_flags |= col_flags;
        out.push(col);
    }
    out
}

/// `sqlite3ExprDataType`: a bitmask of the datatypes `e` may produce
/// (0x01 numeric, 0x02 text, 0x04 blob).
pub fn sqlite3_expr_data_type(e: &Expr) -> u8 {
    let mut cur = Some(e);
    while let Some(x) = cur {
        match x.op {
            TK_COLLATE | TK_IF_NULL_ROW | TK_UPLUS => cur = x.p_left.as_deref(),
            TK_NULL => cur = None,
            TK_STRING => return 0x02,
            TK_BLOB => return 0x04,
            TK_CONCAT => return 0x06,
            TK_VARIABLE | TK_AGG_FUNCTION | TK_FUNCTION => return 0x07,
            TK_COLUMN | TK_AGG_COLUMN | TK_SELECT | TK_CAST | TK_SELECT_COLUMN | TK_VECTOR => {
                let aff = sqlite3_expr_affinity(x);
                if aff >= SQLITE_AFF_NUMERIC {
                    return 0x05;
                }
                if aff == SQLITE_AFF_TEXT {
                    return 0x06;
                }
                return 0x07;
            }
            TK_CASE => {
                let list = x.x_list.as_ref().expect("CASE list");
                let mut res = 0;
                let n = list.a.len();
                let mut ii = 1;
                while ii < n {
                    res |= sqlite3_expr_data_type(&list.a[ii].p_expr);
                    ii += 2;
                }
                if n % 2 == 1 {
                    res |= sqlite3_expr_data_type(&list.a[n - 1].p_expr);
                }
                return res;
            }
            _ => return 0x01,
        }
    }
    0x00
}

/// `columnType` (select.c, without `SQLITE_ENABLE_COLUMN_METADATA`): the
/// declared type of the column `e` reads, through FROM-clause subqueries
/// and views (`srcs`: the FROM clauses in scope, innermost last), or of
/// the single column of a scalar subquery.
fn column_type<'a>(srcs: &mut Vec<&'a SrcList>, e: &'a Expr) -> Option<String> {
    match e.op {
        TK_COLUMN => {
            let found: &'a SrcItem = srcs
                .iter()
                .rev()
                .find_map(|src| src.a.iter().find(|it| it.i_cursor == e.i_table))?;
            match found.p_select.as_deref() {
                Some(sub) => {
                    let it = sub.p_e_list.a.get(usize::try_from(e.i_column).ok()?)?;
                    srcs.push(&sub.p_src);
                    let r = column_type(srcs, &it.p_expr);
                    srcs.pop();
                    r
                }
                None => {
                    let tab = found.p_tab.as_ref()?;
                    if e.i_column < 0 {
                        Some(String::from("INTEGER"))
                    } else {
                        let c = tab.a_col.get(e.i_column as usize)?;
                        // sqlite3ColumnType(pCol, 0): a standard type in its
                        // canonical spelling, a custom one as written.
                        match c.std_type() {
                            Some(t) => Some(String::from(t)),
                            None => c.z_type.clone(),
                        }
                    }
                }
            }
        }
        TK_SELECT => {
            let sub = e.x_select.as_deref()?;
            let it = sub.p_e_list.a.first()?;
            srcs.push(&sub.p_src);
            let r = column_type(srcs, &it.p_expr);
            srcs.pop();
            r
        }
        _ => None,
    }
}

/// `sqlite3SubqueryColumnTypes`: the affinity and collation of each column
/// of the transient table `tab` of the (resolved) subquery `sel`.
pub fn sqlite3_subquery_column_types(
    p: &Parse,
    tab: &mut Table,
    sel: &Select,
    aff: u8,
) -> Result<()> {
    // The arms, leftmost first (`pSelect` / `pNext`).
    let mut arms: Vec<&Select> = Vec::new();
    let mut s = Some(sel);
    while let Some(x) = s {
        arms.push(x);
        s = x.p_prior.as_deref();
    }
    arms.reverse();
    let n = arms.len();
    for i in 0..tab.a_col.len() {
        let e = &arms[0].p_e_list.a[i].p_expr;
        let mut m = 0u8;
        let mut k = 0;
        let mut a = sqlite3_expr_affinity(e);
        while a <= SQLITE_AFF_NONE && k + 1 < n {
            m |= sqlite3_expr_data_type(&arms[k].p_e_list.a[i].p_expr);
            k += 1;
            a = sqlite3_expr_affinity(&arms[k].p_e_list.a[i].p_expr);
        }
        if a <= SQLITE_AFF_NONE {
            a = aff;
        }
        if a >= SQLITE_AFF_TEXT && (k + 1 < n || k != 0) {
            for arm in &arms[k + 1..] {
                m |= sqlite3_expr_data_type(&arm.p_e_list.a[i].p_expr);
            }
            if (a == SQLITE_AFF_TEXT && m & 0x01 != 0) || (a >= SQLITE_AFF_NUMERIC && m & 0x02 != 0)
            {
                a = SQLITE_AFF_BLOB;
            }
            if a >= SQLITE_AFF_NUMERIC && e.op == TK_CAST {
                a = SQLITE_AFF_FLEXNUM;
            }
        }
        tab.a_col[i].affinity = a;
        // The declared type: the column's, or the standard type of its
        // affinity ("NUM" for NUMERIC).
        let mut z_type = column_type(&mut alloc::vec![&arms[0].p_src], e);
        if z_type
            .as_deref()
            .is_none_or(|z| crate::vm::schema::sqlite3_affinity_type(z).0 != a)
        {
            z_type = if a == SQLITE_AFF_NUMERIC || a == SQLITE_AFF_FLEXNUM {
                Some(String::from("NUM"))
            } else {
                [
                    (crate::vm::schema::SQLITE_AFF_BLOB, "BLOB"),
                    (crate::vm::schema::SQLITE_AFF_INTEGER, "INT"),
                    (crate::vm::schema::SQLITE_AFF_INTEGER, "INTEGER"),
                    (crate::vm::schema::SQLITE_AFF_REAL, "REAL"),
                    (crate::vm::schema::SQLITE_AFF_TEXT, "TEXT"),
                ]
                .iter()
                .find(|(aff, _)| *aff == a)
                .map(|(_, z)| String::from(*z))
            };
        }
        if let Some(z) = z_type {
            tab.a_col[i].z_type = Some(z);
            tab.a_col[i].col_flags |= crate::vm::schema::COLFLAG_HASTYPE;
        }
        if let Some(c) = sqlite3_expr_coll_seq(p, e)? {
            tab.a_col[i].z_coll = Some(c.name.clone());
        }
    }
    tab.sz_tab_row = 1;
    Ok(())
}

/// `sqlite3IndexedByLookup`: the index an `INDEXED BY` names (stored under
/// its own spelling).
fn indexed_by_lookup(p: &mut Parse, item: &mut SrcItem) -> Result<()> {
    let Some(z) = &item.z_indexed_by else {
        return Ok(());
    };
    let tab = item.p_tab.clone().expect("located table");
    match tab
        .p_index
        .iter()
        .find(|ix| ix.name.eq_ignore_ascii_case(z))
    {
        Some(ix) => {
            item.z_indexed_by = Some(ix.name.clone());
            Ok(())
        }
        None => {
            let msg = format!("no such index: {z}");
            p.error_msg(msg.clone());
            Err(Error::Error(msg))
        }
    }
}

/// `cannotBeFunction`: a table-valued-function call on a FROM term that is
/// not a virtual table.
pub(crate) fn cannot_be_function(p: &mut Parse, item: &SrcItem) -> Result<()> {
    if item.func_args.is_some() {
        let msg = format!("'{}' is not a function", item.z_name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(())
}

/// `sqlite3LocateTableItem` + the view branch of `selectExpander`: an
/// ordinary table, or a view expanded into a subquery.
fn locate_table_item(p: &mut Parse, item: &mut SrcItem) -> Result<()> {
    // ALTER TABLE's nested statements over the TEMP schema table.
    if super::ddl::nested_temp_schema_name(p, item.z_database.as_deref(), &item.z_name) {
        item.z_database = None;
        item.z_name = String::from("sqlite_temp_master");
    }
    // Schema-shapes area: the database holding the name (TEMP, main, then
    // the attached ones), a table or a view of it.
    let (schema, i_db) =
        match super::build::sqlite3_locate_db(p, item.z_database.as_deref(), &item.z_name)? {
            super::build::Located::Table(t) => {
                let virt = t.is_virtual();
                item.p_tab = Some(t);
                if !virt {
                    cannot_be_function(p, item)?;
                }
                return Ok(());
            }
            super::build::Located::View(schema, i_db) => {
                cannot_be_function(p, item)?;
                (schema, i_db)
            }
            super::build::Located::Missing(msg) => {
                p.error_msg(msg.clone());
                return Err(Error::Error(msg));
            }
        };
    let view = schema.find_view(&item.z_name).expect("located view");
    // `pTab->nTabRef>=0xffff`: a view referenced too often (exponentially
    // nested views) is an error, not an endless expansion.
    let refs =
        p.sq.view_refs
            .entry((i_db, item.z_name.to_ascii_lowercase()))
            .or_insert(1);
    if *refs >= 0xffff {
        let msg = format!("too many references to \"{}\": max 65535", view.name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    *refs += 1;
    let saved_view_db = core::mem::replace(&mut p.vars.fixed_db, (i_db != 1).then_some(i_db));
    let r = expand_view(p, item, view);
    p.vars.fixed_db = saved_view_db;
    // The view's `pSchema` (a `DB.VIEW.COLUMN` reference matches on it).
    if let Some(t) = item.p_tab.as_mut() {
        Rc::make_mut(t).i_db = i_db;
    }
    r
}

/// The view branch of [`locate_table_item`].
fn expand_view(p: &mut Parse, item: &mut SrcItem, view: &crate::vm::schema::VmView) -> Result<()> {
    let tab = view_get_column_names(p, view)?;
    item.p_tab = Some(Rc::new(tab));
    // sqlite3SrcItemAttachSubquery(pFrom, pTab->u.view.pSelect, 1)
    let mut sel = parse_view_select(p, view)?;
    sel.sel_flags |= SF_View;
    let saved = p.sq.renumber_sel_id;
    p.sq.renumber_sel_id = true;
    let r = sqlite3_select_expand(p, &mut sel);
    p.sq.renumber_sel_id = saved;
    item.p_select = Some(Box::new(sel));
    r
}

/// Parse the SELECT of a view (`pTab->u.view.pSelect`, parsed when the
/// schema was loaded: no `selId`s of this statement are consumed, and no
/// CTE of the statement is in scope).
fn parse_view_select(p: &mut Parse, view: &crate::vm::schema::VmView) -> Result<Select> {
    let saved_sel = p.vars.n_select;
    let saved_ctes = core::mem::take(&mut p.vars.cte_names);
    // Parsed with the schema (`db->init.busy`): VALUES as UNION ALL.
    let saved_mode = core::mem::replace(&mut p.vars.mv_mode, super::select::MV_UNION_ALL);
    let saved_with = core::mem::replace(&mut p.vars.b_has_with, false);
    // Error offsets: a view's expressions are `EP_FromDDL`.
    let saved_ddl = core::mem::replace(&mut p.vars.from_ddl, true);
    let r = sqlite3_select_parse(p, &view.select);
    p.vars.from_ddl = saved_ddl;
    p.vars.mv_mode = saved_mode;
    p.vars.b_has_with = saved_with;
    p.vars.cte_names = saved_ctes;
    p.vars.n_select = saved_sel;
    let sel = r?;
    Ok(sel)
}

/// `sqlite3ViewGetColumnNames`: the columns of `view`, computed on a
/// throwaway copy of its SELECT (cursor and `selId` counters restored).
pub(crate) fn view_get_column_names(
    p: &mut Parse,
    view: &crate::vm::schema::VmView,
) -> Result<Table> {
    crate::util::stack::check()?;
    let key = view.name.to_ascii_lowercase();
    if p.sq.views_busy.contains(&key) {
        let msg = format!("view {} is circularly defined", view.name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    p.sq.views_busy.push(key);
    let r = view_get_column_names_busy(p, view);
    p.sq.views_busy.pop();
    r
}

/// The body of [`view_get_column_names`], with `view` marked busy.
fn view_get_column_names_busy(p: &mut Parse, view: &crate::vm::schema::VmView) -> Result<Table> {
    let n_tab = p.n_tab;
    let n_select = p.vars.n_select;
    let with = core::mem::take(&mut p.sq.with_stack);
    let ncs = core::mem::take(&mut p.sq.nc_stack);
    let renumber = core::mem::replace(&mut p.sq.renumber_sel_id, false);
    let has_exists = p.sq.b_has_exists;
    let r = (|| -> Result<Table> {
        let mut sel = parse_view_select(p, view)?;
        sel.sel_flags |= SF_View;
        src_list_assign_cursors(p, &mut sel.p_src);
        // sqlite3ResultSetOfSelect(pParse, pSel, SQLITE_AFF_NONE), with
        // no authorizer.
        super::auth::without_auth(p, |p| sqlite3_select_prep_tree(p, &mut sel))?;
        let mut left = &sel;
        while let Some(pr) = &left.p_prior {
            left = pr;
        }
        let mut tab = ephemeral_table(
            view.name.clone(),
            sqlite3_columns_from_expr_list(&left.p_e_list),
            0,
        );
        sqlite3_subquery_column_types(p, &mut tab, &sel, SQLITE_AFF_NONE)?;
        if !view.columns.is_empty() {
            // CREATE VIEW name(arglist) AS ...
            let mut names = ExprList::default();
            for c in &view.columns {
                let mut e = Expr::leaf(TK_ID);
                e.u_token = Some(c.clone());
                names.a.push(ExprListItem {
                    p_expr: e,
                    z_e_name: Some(c.clone()),
                    e_e_name: ENAME_NAME,
                    ..ExprListItem::default()
                });
            }
            let mut t2 =
                ephemeral_table(view.name.clone(), sqlite3_columns_from_expr_list(&names), 0);
            if t2.a_col.len() == left.p_e_list.a.len() {
                sqlite3_subquery_column_types(p, &mut t2, &sel, SQLITE_AFF_NONE)?;
            }
            tab = t2;
        }
        Ok(tab)
    })();
    p.n_tab = n_tab;
    p.vars.n_select = n_select;
    p.sq.with_stack = with;
    p.sq.nc_stack = ncs;
    p.sq.renumber_sel_id = renumber;
    p.sq.b_has_exists = has_exists;
    let mut tab = r?;
    // sqlite3CreateView: "Never allow rowid in view".
    tab.tab_flags = TF_IsView | TF_NoVisibleRowid;
    tab.sz_tab_row = 0;
    p.sq.views_computed.push((view.name.clone(), tab.n_col()));
    Ok(tab)
}

/// The expression pass of `sqlite3WalkSelect` under `sqlite3SelectExpand`:
/// expand the subqueries of the expressions of one arm (result list,
/// WHERE, GROUP BY, HAVING, ORDER BY, LIMIT — the ON clauses are in the
/// WHERE by now).
pub fn expand_expr_subqueries(p: &mut Parse, sel: &mut Select) -> Result<()> {
    for it in &mut sel.p_e_list.a {
        walk_expand(p, &mut it.p_expr)?;
    }
    if let Some(w) = &mut sel.p_where {
        walk_expand(p, w)?;
    }
    if let Some(l) = &mut sel.p_group_by {
        for it in &mut l.a {
            walk_expand(p, &mut it.p_expr)?;
        }
    }
    if let Some(h) = &mut sel.p_having {
        walk_expand(p, h)?;
    }
    if let Some(l) = &mut sel.p_order_by {
        for it in &mut l.a {
            walk_expand(p, &mut it.p_expr)?;
        }
    }
    if let Some((l, o)) = &mut sel.p_limit {
        walk_expand(p, l)?;
        if let Some(o) = o {
            walk_expand(p, o)?;
        }
    }
    // sqlite3WalkSelectExpr: the WINDOW definitions (walked while the
    // expander's sqlite3SelectPopWith is the select callback).
    for w in &mut sel.p_win_defn {
        walk_expand_window(p, w)?;
    }
    // sqlite3WalkSelectFrom: the table-valued-function arguments.
    for it in &mut sel.p_src.a {
        if let Some(l) = &mut it.func_args {
            for a in &mut l.a {
                walk_expand(p, &mut a.p_expr)?;
            }
        }
    }
    Ok(())
}

/// `walkWindowList` with the expander.
fn walk_expand_window(p: &mut Parse, w: &mut super::window::Window) -> Result<()> {
    for l in [w.p_order_by.as_mut(), w.p_partition.as_mut()]
        .into_iter()
        .flatten()
    {
        for it in &mut l.a {
            walk_expand(p, &mut it.p_expr)?;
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
        walk_expand(p, x)?;
    }
    Ok(())
}

/// `walkExpr` with the expander: expand every subquery inside `e`.
pub(super) fn walk_expand(p: &mut Parse, e: &mut Expr) -> Result<()> {
    if e.has(EP_WinFunc)
        && let Some(w) = e.y_win.as_deref_mut()
    {
        walk_expand_window(p, w)?;
    }
    // (No pruning on EP_Subquery / EP_HasFunc: a COLLATE node does not
    // propagate them, so a subquery may sit below a node without them.)
    if e.has(EP_TokenOnly | EP_Leaf) {
        return Ok(());
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        walk_expand(p, l)?;
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        walk_expand(p, r)?;
    }
    if let Some(s) = e.x_select.as_deref_mut() {
        sqlite3_select_expand(p, s)?;
    } else if let Some(list) = &mut e.x_list {
        for it in &mut list.a {
            walk_expand(p, &mut it.p_expr)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Name resolution.
// ---------------------------------------------------------------------

/// `resolveSelectStep`'s FROM loop: resolve the subqueries of the FROM
/// clause (in the context enclosing `sel`), flag the correlated ones, and
/// give their transient tables column types (`sqlite3SelectAddTypeInfo`,
/// done here, as soon as each subquery is resolved, because resolved
/// column references copy the table).
pub fn resolve_from_subqueries(p: &mut Parse, sel: &mut Select) -> Result<()> {
    // `if( pOuterNC ) pOuterNC->nNestedSelect++;`
    if let Some(f) = p.sq.nc_stack.last_mut() {
        f.n_nested_select += 1;
    }
    let r = resolve_from_subqueries_loop(p, sel);
    if let Some(f) = p.sq.nc_stack.last_mut() {
        f.n_nested_select = f.n_nested_select.saturating_sub(1);
    }
    r
}

/// The loop of [`resolve_from_subqueries`].
fn resolve_from_subqueries_loop(p: &mut Parse, sel: &mut Select) -> Result<()> {
    for i in 0..sel.p_src.a.len() {
        let item = &mut sel.p_src.a[i];
        let Some(sub) = item.p_select.as_deref_mut() else {
            continue;
        };
        if sub.sel_flags & SF_Resolved != 0 {
            continue;
        }
        let n_ref = p.sq.nc_stack.last().map(|f| f.n_ref);
        // The authorization context: the view / CTE name, if it has one.
        let ctx = (!item.z_name.is_empty()).then(|| item.z_name.clone());
        match ctx {
            Some(z) => super::auth::with_auth_context(p, Some(&z), |p| {
                sqlite3_resolve_select_names(p, sub)
            })?,
            None => sqlite3_resolve_select_names(p, sub)?,
        }
        if let Some(r) = n_ref {
            item.is_correlated = p.sq.nc_stack.last().expect("outer context").n_ref > r;
        }
        let is_eph = item
            .p_tab
            .as_ref()
            .is_some_and(|t| t.tab_flags & TF_Ephemeral != 0);
        if is_eph {
            let mut tab = (**item.p_tab.as_ref().expect("table")).clone();
            sqlite3_subquery_column_types(
                p,
                &mut tab,
                item.p_select.as_deref().expect("sub"),
                SQLITE_AFF_NONE,
            )?;
            let tab = Rc::new(tab);
            if item.cte_use.is_some() {
                // The recursive references of a recursive CTE share this
                // table (`pItem->pSTab = pTab`).
                let cur = recursive_cursor(item.p_select.as_deref().expect("sub"));
                if let Some(c) = cur {
                    retarget_recursive(item.p_select.as_deref_mut().expect("sub"), c, &tab);
                }
            }
            item.p_tab = Some(tab);
        }
    }
    Ok(())
}

/// The cursor of the recursive self-reference inside a CTE body, if any.
pub fn recursive_cursor(sel: &Select) -> Option<i32> {
    let mut s = Some(sel);
    while let Some(x) = s {
        if let Some(it) = x.p_src.a.iter().find(|it| it.is_recursive) {
            return Some(it.i_cursor);
        }
        s = x.p_prior.as_deref();
    }
    None
}

/// Point the recursive self-references of a CTE body (FROM terms and the
/// column expressions reading them) at the typed table `tab`.
pub fn retarget_recursive(sel: &mut Select, cur: i32, tab: &Rc<Table>) {
    fn walk(e: &mut Expr, cur: i32, tab: &Rc<Table>) {
        if e.op == TK_COLUMN && e.i_table == cur {
            e.y_tab = Some(tab.clone());
        }
        if let Some(l) = e.p_left.as_deref_mut() {
            walk(l, cur, tab);
        }
        if let Some(r) = e.p_right.as_deref_mut() {
            walk(r, cur, tab);
        }
        if let Some(list) = &mut e.x_list {
            for it in &mut list.a {
                walk(&mut it.p_expr, cur, tab);
            }
        }
        if let Some(s) = e.x_select.as_deref_mut() {
            retarget_recursive(s, cur, tab);
        }
    }
    let mut s = Some(sel);
    while let Some(x) = s {
        for it in &mut x.p_src.a {
            if it.is_recursive && it.i_cursor == cur {
                it.p_tab = Some(tab.clone());
            }
            if let Some(sub) = it.p_select.as_deref_mut() {
                retarget_recursive(sub, cur, tab);
            }
        }
        for it in &mut x.p_e_list.a {
            walk(&mut it.p_expr, cur, tab);
        }
        if let Some(w) = &mut x.p_where {
            walk(w, cur, tab);
        }
        if let Some(l) = &mut x.p_order_by {
            for it in &mut l.a {
                walk(&mut it.p_expr, cur, tab);
            }
        }
        if let Some(l) = &mut x.p_group_by {
            for it in &mut l.a {
                walk(&mut it.p_expr, cur, tab);
            }
        }
        if let Some(h) = &mut x.p_having {
            walk(h, cur, tab);
        }
        s = x.p_prior.as_deref_mut();
    }
}

/// `sqlite3SelectAddTypeInfo`: the column types of FROM-clause subqueries
/// are computed by [`resolve_from_subqueries`] already.
pub fn sqlite3_select_add_type_info(_p: &mut Parse, _sel: &mut Select) -> Result<()> {
    Ok(())
}

/// The `TK_SELECT` / `TK_EXISTS` / `TK_IN` (subquery) case of
/// `resolveExprStep`: resolve the subquery in a new name context whose
/// `pNext` is `nc`, and flag it `EP_VarSelect` / `SF_Correlated` if it
/// referred to `nc` or beyond.
pub fn resolve_expr_subselect(p: &mut Parse, nc: &mut NameContext, e: &mut Expr) -> Result<()> {
    if e.op == TK_EXISTS {
        p.sq.b_has_exists = true;
    }
    if nc.nc_flags & NC_SelfRef != 0 {
        let at = e.clone();
        super::resolve::not_valid_impl(p, nc, "subqueries", Some(e), &at);
        return Err(Error::Error(p.z_err_msg.clone().unwrap_or_default()));
    }
    let had_src = nc.p_src_list.is_some();
    let src = nc
        .p_src_list
        .as_deref_mut()
        .map(core::mem::take)
        .unwrap_or_default();
    let ue_list = p.agg.p_e_list.take();
    p.sq.nc_stack.push(NcFrame {
        src,
        n_ref: 0,
        nc_flags: nc.nc_flags,
        n_nested_select: 0,
        ue_list,
    });
    let sub = e.x_select.as_deref_mut().expect("subquery");
    // An error the walk went on after (a function's, which the walk of its
    // arguments and the operands around it does not stop): sqlite3SelectPrep
    // still looks up the FROM terms (`selectExpander`), whose error replaces
    // it, then stops (`pParse->nErr`).
    // An expanded one (resolveSelectStep) resolves its first result
    // column's root node only, `pParse->nErr` aborting the walk after it —
    // unless a LIMIT or a FROM-clause subquery, resolved first, aborts it
    // before: a name there is looked up, its error replacing the prior one.
    let prior = (p.agg.n_nc_err > 0)
        .then(|| p.z_err_msg.clone())
        .flatten()
        .or_else(|| p.sq.probe_err.clone());
    let r = if let Some(m) = prior.clone().filter(|_| sub.sel_flags & SF_Expanded != 0) {
        if sub.p_limit.is_none()
            && sub.p_prior.is_none()
            && sub.p_src.a.iter().all(|it| it.p_select.is_none())
            && let Some(first) = sub
                .p_e_list
                .a
                .first()
                .and_then(|it| visited_after_error(&it.p_expr))
        {
            let mut probe = sub.clone();
            probe.p_e_list.a.truncate(1);
            probe.p_e_list.a[0].p_expr = first;
            probe.p_where = None;
            probe.p_group_by = None;
            probe.p_having = None;
            probe.p_order_by = None;
            let saved = (p.z_err_msg.take(), p.agg.n_nc_err, p.err_offset);
            p.agg.n_nc_err = 0;
            // A subquery nested in the probe still sees the error.
            let saved_probe = p.sq.probe_err.replace(m.clone());
            let r = sqlite3_resolve_select_names(p, &mut probe);
            p.sq.probe_err = saved_probe;
            match r {
                Ok(()) => {
                    (p.z_err_msg, p.agg.n_nc_err, p.err_offset) = saved;
                    Err(Error::Error(m))
                }
                // The nested subquery's walk stopped on the error itself
                // (no new error recorded: a new one, even with the same
                // text, replaces it and its position).
                Err(Error::Error(z)) if z == m && p.z_err_msg.is_none() => {
                    (p.z_err_msg, p.agg.n_nc_err, p.err_offset) = saved;
                    Err(Error::Error(m))
                }
                Err(e) => {
                    p.agg.n_nc_err = p.agg.n_nc_err.max(1);
                    Err(e)
                }
            }
        } else {
            Err(Error::Error(m))
        }
    } else if let Some(m) = prior {
        p.sq.expand_err = Some(Error::Error(m.clone()));
        let r = super::select::sqlite3_select_expand(p, sub);
        p.sq.expand_err = None;
        match r {
            Err(Error::Error(z)) if z != m => {
                p.z_err_msg = Some(z.clone());
                p.err_offset = super::resolve::ErrOffset::None;
                Err(Error::Error(z))
            }
            Err(e) => Err(e),
            Ok(()) => Err(Error::Error(m)),
        }
    } else if sub.sel_flags & SF_Expanded == 0 {
        sqlite3_select_prep_tree(p, sub)
    } else {
        sqlite3_resolve_select_names(p, sub)
    };
    let mut frame = p.sq.nc_stack.pop().expect("name context frame");
    p.agg.p_e_list = frame.ue_list.take();
    if had_src && let Some(s) = nc.p_src_list.as_deref_mut() {
        *s = frame.src;
    }
    // An aggregate of this (outer) context met inside the subquery
    // (`pNC2->ncFlags |= NC_HasAgg|…` in resolveExprStep).
    nc.nc_flags |= frame.nc_flags
        & (super::resolve::NC_HasAgg | super::resolve::NC_MinMaxAgg | super::resolve::NC_OrderAgg);
    r?;
    if frame.n_ref != 0 {
        e.flags |= EP_VarSelect;
        sub.sel_flags |= SF_Correlated;
    }
    nc.nc_flags |= NC_Subquery;
    Ok(())
}

// ---------------------------------------------------------------------
// Expression subqueries: code generation.
// ---------------------------------------------------------------------

/// The part of `e` that resolving it once an error is recorded still
/// visits (`None`: nothing that can raise one). `resolveExprStep` aborts the
/// walk at the first node that reaches its end (`pParse->nErr`): a name is
/// looked up (the walk goes on), and a call walks its arguments itself, up
/// to one that aborts (made NULL from there).
fn visited_after_error(e: &Expr) -> Option<Expr> {
    match e.op {
        TK_ID => Some(e.clone()),
        // (A window function's arguments too: its window is not resolved
        // once an error is recorded.)
        TK_FUNCTION => {
            let mut f = e.clone();
            if let Some(list) = f.x_list.as_mut() {
                let mut stopped = false;
                for it in &mut list.a {
                    let v = if stopped {
                        None
                    } else {
                        visited_after_error(&it.p_expr)
                    };
                    // A subquery's step stops the walk after it.
                    stopped |= v.as_ref().is_none_or(|x| x.x_select.is_some());
                    it.p_expr = v.unwrap_or_else(|| Expr {
                        op: TK_NULL,
                        i_agg: -1,
                        ..Expr::default()
                    });
                }
            }
            Some(f)
        }
        // A subquery is resolved (an `IN`'s, before its left operand),
        // then the walk stops (`pParse->nErr`).
        TK_SELECT | TK_EXISTS | TK_IN if e.x_select.is_some() => {
            let mut f = e.clone();
            if f.op == TK_IN {
                f.p_left = Some(Box::new(Expr {
                    op: TK_NULL,
                    i_agg: -1,
                    ..Expr::default()
                }));
            }
            Some(f)
        }
        // TK_ISNULL / TK_NOTNULL walk their operand themselves, then let
        // the walk go on (`WRC_Prune`).
        TK_ISNULL | TK_NOTNULL => {
            let mut f = e.clone();
            f.p_left = Some(Box::new(
                e.p_left
                    .as_deref()
                    .and_then(visited_after_error)
                    .unwrap_or_else(|| Expr {
                        op: TK_NULL,
                        i_agg: -1,
                        ..Expr::default()
                    }),
            ));
            Some(f)
        }
        _ => None,
    }
}

/// `sqlite3ExprForVectorField`: an expression for field `i_field` of the
/// vector `v` (of `n_field` fields). A field of a subquery is a
/// `TK_SELECT_COLUMN` node whose `pLeft` is the subquery: every field of
/// one vector shares it, so the subquery is coded once. `key` carries the
/// sharing across the calls for one vector (0 before the first call).
pub fn sqlite3_expr_for_vector_field(
    p: &mut Parse,
    v: &Expr,
    i_field: usize,
    n_field: i32,
    key: &mut u32,
) -> Expr {
    if v.op == TK_SELECT {
        if *key == 0 {
            p.sq.n_select_col_key += 1;
            *key = p.sq.n_select_col_key;
        }
        let mut r = Expr::pexpr(TK_SELECT_COLUMN, None, None);
        r.i_table = n_field;
        r.i_column = i_field as i16;
        r.p_left = Some(Box::new(v.clone()));
        r.sel_col_key = *key;
        return r;
    }
    if v.op == TK_VECTOR {
        return v.x_list.as_ref().expect("vector list").a[i_field]
            .p_expr
            .clone();
    }
    v.clone()
}

/// The `TK_SELECT_COLUMN` case of `sqlite3ExprCodeTarget`: code the shared
/// subquery the first time (or again inside a RIGHT JOIN subroutine) and
/// return the register of field `iColumn`.
pub fn code_select_column(p: &mut Parse, x: &Expr) -> Result<i32> {
    let left = x.left();
    let key = x.sel_col_key;
    let idx = if key == 0 {
        None
    } else {
        p.sq.select_cols.iter().position(|s| s.key == key)
    };
    let i_table = match idx {
        Some(i)
            if p.sq.select_cols[i].i_table != 0
                && p.sq.within_rj_subrtn <= p.sq.select_cols[i].op2 =>
        {
            p.sq.select_cols[i].i_table
        }
        _ => {
            if let Some(i) = idx {
                // The same node in C: it carries its EP_Subrtn state.
                let sh = &p.sq.select_cols[i].sub;
                left.sub.done.set(sh.done.get());
                left.sub.reg_return.set(sh.reg_return.get());
                left.sub.i_addr.set(sh.i_addr.get());
                left.sub.i_table.set(sh.i_table.get());
            }
            let r = sqlite3_code_subselect(p, left)?;
            if key != 0 {
                let sh = SelectColShared {
                    key,
                    i_table: r,
                    op2: p.sq.within_rj_subrtn,
                    sub: left.sub.clone(),
                };
                match idx {
                    Some(i) => p.sq.select_cols[i] = sh,
                    None => p.sq.select_cols.push(sh),
                }
            }
            r
        }
    };
    let n = sqlite3_expr_vector_size(left);
    if x.i_table != n {
        let msg = format!("{} columns assigned {} values", x.i_table, n);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(i_table + x.i_column as i32)
}

/// `sqlite3SubselectError` message.
pub fn subselect_error_msg(n_actual: i32, n_expect: i32) -> String {
    format!("sub-select returns {n_actual} columns - expected {n_expect}")
}

/// `sqlite3ExprCanReturnSubtype`.
pub(crate) fn expr_can_return_subtype(e: &Expr) -> bool {
    match e.op {
        TK_CASE | TK_UPLUS | TK_COLLATE | TK_CAST => {}
        TK_FUNCTION | TK_AGG_FUNCTION => {
            let n = e.x_list.as_ref().map_or(0, |l| l.n_expr());
            let name = e.u_token.as_deref().unwrap_or("");
            if super::func::sqlite3_find_function(name, n)
                .is_some_and(|d| d.func_flags & super::func::SQLITE_RESULT_SUBTYPE != 0)
            {
                return true;
            }
        }
        _ => return false,
    }
    e.p_left.as_deref().is_some_and(expr_can_return_subtype)
        || e.p_right.as_deref().is_some_and(expr_can_return_subtype)
        || e.x_list
            .as_ref()
            .is_some_and(|l| l.a.iter().any(|it| expr_can_return_subtype(&it.p_expr)))
}

/// `sqlite3CodeSubselect`: code a scalar subquery or EXISTS as a
/// subroutine (run once unless correlated); returns the register of the
/// result.
pub fn sqlite3_code_subselect(p: &mut Parse, e: &Expr) -> Result<i32> {
    // `if( pParse->nErr ) return 0;`: no subquery is coded once an error
    // is recorded.
    if p.z_err_msg.is_some() {
        return Ok(0);
    }
    let sel0 = e.x_select.as_deref().expect("subquery");
    // Already coded: invoke it as a subroutine.
    if e.sub.done.get() {
        crate::vm::planner::where_::sqlite3_vdbe_explain(
            p,
            0,
            format!("REUSE SUBQUERY {}", sel0.sel_id),
        );
        p.v.add_op2(OP_Gosub, e.sub.reg_return.get(), e.sub.i_addr.get());
        return Ok(e.sub.i_table.get());
    }
    e.sub.done.set(true);
    let reg_return = p.alloc_mem();
    e.sub.reg_return.set(reg_return);
    let i_addr = p.v.add_op2(OP_BeginSubrtn, 0, reg_return) + 1;
    e.sub.i_addr.set(i_addr);
    let mut addr_once = 0;
    if !e.has(EP_VarSelect) {
        addr_once = p.v.add_op0(OP_Once);
    }
    let addr_explain = crate::vm::planner::where_::sqlite3_vdbe_explain(
        p,
        1,
        format!(
            "{}SCALAR SUBQUERY {}",
            if addr_once != 0 { "" } else { "CORRELATED " },
            sel0.sel_id
        ),
    );
    crate::vm::planner::where_::sqlite3_vdbe_scan_status_counters(
        p,
        addr_explain,
        addr_explain,
        -1,
    );
    let mut sel = sel0.clone();
    let n_reg = if e.op == TK_SELECT {
        sel.p_e_list.n_expr()
    } else {
        1
    };
    let mut dest = sqlite3_select_dest_init(0, p.n_mem + 1);
    p.n_mem += n_reg;
    if e.op == TK_SELECT {
        dest.e_dest = SRT_Mem;
        if sel.sel_flags & SF_Distinct != 0 && sel.p_limit.as_ref().is_some_and(|l| l.1.is_some()) {
            dest.i_sdst = p.n_mem + 1;
            p.n_mem += n_reg;
        } else {
            dest.i_sdst = dest.i_sd_parm;
        }
        dest.n_sdst = n_reg;
        p.v.add_op3(OP_Null, 0, dest.i_sd_parm, p.n_mem);
        p.v.comment("Init subquery result");
    } else {
        dest.e_dest = SRT_Exists;
        p.v.add_op2(OP_Integer, 0, dest.i_sd_parm);
        p.v.comment("Init EXISTS result");
    }
    if let Some((left, _)) = &mut sel.p_limit {
        // Make a pre-existing limit X into X<>0 unless it is 0 or 1.
        if !left.has(EP_IntValue) || (left.i_value != 1 && left.i_value != 0) {
            let mut lim = Expr::int(0);
            lim.aff_expr = SQLITE_AFF_NUMERIC;
            let l = core::mem::take(left);
            *left = Expr::pexpr(TK_NE, Some(l), Some(lim));
        }
    } else {
        sel.p_limit = Some((Expr::int(1), None));
    }
    sel.i_limit = 0;
    let is_compound = sel.p_prior.is_some();
    let r = sqlite3_select(p, &mut sel, &mut dest);
    if !p.subquery_select_result(r)? {
        return Ok(0);
    }
    let r_reg = dest.i_sd_parm;
    e.sub.i_table.set(r_reg);
    if addr_once != 0 {
        p.v.jump_here(addr_once);
    }
    crate::vm::planner::where_::sqlite3_vdbe_scan_status_range(p, addr_explain, addr_explain, -1);
    if dest.e_dest == SRT_Mem && (is_compound || expr_can_return_subtype(&sel.p_e_list.a[0].p_expr))
    {
        p.v.add_op1(OP_ClrSubtype, r_reg);
    }
    p.v.add_op3(OP_Return, reg_return, i_addr, 1);
    p.clear_temp_reg_cache();
    Ok(r_reg)
}

/// `isCandidateForInOpt`: the SELECT of `x IN (SELECT ...)` when an
/// existing table or index might hold its RHS (`SELECT columns FROM
/// table`, uncorrelated, no WHERE / LIMIT / aggregate / compound).
pub fn is_candidate_for_in_opt(x: &Expr) -> Option<&Select> {
    let p = x.x_select.as_deref()?;
    if x.has(EP_VarSelect) || p.p_prior.is_some() || p.sel_flags & SF_Aggregate != 0 {
        return None;
    }
    if p.p_limit.is_some() || p.p_where.is_some() || p.p_src.a.len() != 1 {
        return None;
    }
    if p.p_src.a[0].p_select.is_some() {
        return None;
    }
    // `if( IsVirtual(pTab) ) return 0;`: a virtual table has no b-tree.
    if p.p_src.a[0].p_tab.as_ref().is_some_and(|t| t.is_virtual()) {
        return None;
    }
    if p.p_e_list.a.iter().any(|it| it.p_expr.op != TK_COLUMN) {
        return None;
    }
    Some(p)
}

/// `findCompatibleInRhsSubrtn`: reuse an already coded, complete IN RHS
/// subroutine with the same signature.
pub fn find_compatible_in_rhs_subrtn(p: &mut Parse, e: &Expr, new: Option<&SubrtnSig>) -> bool {
    let Some(new) = new else {
        return false;
    };
    if p.sq.m_subrtn_sig & (1u8 << (new.sel_id & 7)) == 0 {
        return false;
    }
    for s in &p.sq.sigs {
        if !s.b_complete || s.sel_id != new.sel_id || s.z_aff != new.z_aff {
            continue;
        }
        e.sub.i_addr.set(s.i_addr);
        e.sub.reg_return.set(s.reg_return);
        e.sub.i_table.set(s.i_table);
        e.sub.done.set(true);
        return true;
    }
    false
}

/// `pSig->bComplete = 1`: record a finished IN RHS subroutine.
pub fn subrtn_sig_complete(p: &mut Parse, mut s: SubrtnSig) {
    s.b_complete = true;
    p.sq.sigs.push(s);
}

/// The arms of `sel`, leftmost first, without consuming it.
pub fn select_arms(sel: &Select) -> Vec<&Select> {
    let mut v = Vec::new();
    let mut s = Some(sel);
    while let Some(x) = s {
        v.push(x);
        s = x.p_prior.as_deref();
    }
    v.reverse();
    v
}

/// `existsToJoin`: turn the `EXISTS (SELECT ...)` terms of the WHERE
/// clause of `sel` into joins whose loop stops at its first row
/// (`fromExists`).
pub fn exists_to_join(p: &mut Parse, sel: &mut Select) -> Result<()> {
    let Some(mut w) = sel.p_where.take() else {
        return Ok(());
    };
    let limit_ok = sel.p_limit.as_ref().is_none_or(|l| l.1.is_none());
    let mut subs: Vec<Select> = Vec::new();
    let n_src = sel.p_src.a.len();
    exists_to_join_walk(p, &mut w, n_src, limit_ok, &mut subs);
    sel.p_where = Some(w);
    for mut sub in subs {
        let mut item = core::mem::take(&mut sub.p_src.a[0]);
        item.from_exists = true;
        sel.p_src.a.push(item);
        if let Some(sw) = sub.p_where.take() {
            let pw = sel.p_where.take();
            sel.p_where = Some(Expr::pexpr(TK_AND, pw, Some(sw)));
        }
        let last = sel.p_src.a.len() - 1;
        recompute_columns_used(sel, last);
    }
    Ok(())
}

/// The recursive part of [`exists_to_join`]: detach the qualifying
/// subqueries (cursors renumbered), leaving `1` in their place.
fn exists_to_join_walk(
    p: &mut Parse,
    w: &mut Expr,
    n_src: usize,
    limit_ok: bool,
    out: &mut Vec<Select>,
) {
    if w.has(EP_OuterON | EP_InnerON) || n_src + out.len() >= 64 || !limit_ok {
        return;
    }
    if w.op == TK_AND {
        if let Some(l) = w.p_left.as_deref_mut() {
            exists_to_join_walk(p, l, n_src, limit_ok, out);
        }
        if let Some(r) = w.p_right.as_deref_mut() {
            exists_to_join_walk(p, r, n_src, limit_ok, out);
        }
    } else if w.op == TK_EXISTS
        && let Some(sub) = w.x_select.as_deref()
        && sub.p_src.a.len() == 1
        && sub.sel_flags & SF_Aggregate == 0
        && sub.p_src.a[0].p_select.is_none()
        && sub.p_limit.is_none()
        && sub.p_prior.is_none()
    {
        let mut sub = *w.x_select.take().expect("subquery");
        let mut map = alloc::vec![0i32; p.n_tab as usize + 2];
        map[0] = p.n_tab + 1;
        renumber_cursors(p, &mut sub, &mut map, None);
        *w = Expr {
            op: TK_INTEGER,
            i_value: 1,
            flags: EP_IntValue,
            ..Expr::default()
        };
        out.push(sub);
    }
}

/// `srclistRenumberCursors`.
fn srclist_renumber_cursors(
    p: &mut Parse,
    map: &mut [i32],
    src: &mut SrcList,
    i_except: Option<usize>,
) {
    for (i, it) in src.a.iter_mut().enumerate() {
        if Some(i) == i_except {
            continue;
        }
        let k = it.i_cursor as usize + 1;
        if !it.is_recursive || map[k] == 0 {
            map[k] = p.n_tab;
            p.n_tab += 1;
        }
        it.i_cursor = map[k];
        if let Some(s) = it.p_select.as_deref_mut() {
            let mut x = Some(s);
            while let Some(arm) = x {
                srclist_renumber_cursors(p, map, &mut arm.p_src, None);
                x = arm.p_prior.as_deref_mut();
            }
        }
    }
}

/// `renumberCursors`: give the FROM terms of `sel` (but `i_except`) new
/// cursors and update every reference to them.
fn renumber_cursors(p: &mut Parse, sel: &mut Select, map: &mut [i32], i_except: Option<usize>) {
    fn map_cur(map: &[i32], c: &mut i32) {
        if *c >= 0 && *c < map[0] && map[*c as usize + 1] > 0 {
            *c = map[*c as usize + 1];
        }
    }
    fn walk_e(map: &[i32], e: &mut Expr) {
        if e.op == TK_COLUMN || e.op == TK_IF_NULL_ROW {
            map_cur(map, &mut e.i_table);
        }
        if e.has(EP_OuterON | EP_InnerON) {
            map_cur(map, &mut e.w_i_join);
        }
        if let Some(l) = e.p_left.as_deref_mut() {
            walk_e(map, l);
        }
        if let Some(r) = e.p_right.as_deref_mut() {
            walk_e(map, r);
        }
        if let Some(l) = &mut e.x_list {
            for it in &mut l.a {
                walk_e(map, &mut it.p_expr);
            }
        }
        if let Some(s) = e.x_select.as_deref_mut() {
            walk_s(map, s);
        }
    }
    fn walk_s(map: &[i32], sel: &mut Select) {
        let mut x = Some(sel);
        while let Some(s) = x {
            for it in &mut s.p_e_list.a {
                walk_e(map, &mut it.p_expr);
            }
            for l in [s.p_group_by.as_mut(), s.p_order_by.as_mut()]
                .into_iter()
                .flatten()
            {
                for it in &mut l.a {
                    walk_e(map, &mut it.p_expr);
                }
            }
            for e in [s.p_where.as_mut(), s.p_having.as_mut()]
                .into_iter()
                .flatten()
            {
                walk_e(map, e);
            }
            if let Some((l, o)) = &mut s.p_limit {
                walk_e(map, l);
                if let Some(o) = o {
                    walk_e(map, o);
                }
            }
            for it in &mut s.p_src.a {
                if let Some(sub) = it.p_select.as_deref_mut() {
                    walk_s(map, sub);
                }
                // Virtual-table area: table-valued-function arguments.
                if let Some(l) = &mut it.func_args {
                    for a in &mut l.a {
                        walk_e(map, &mut a.p_expr);
                    }
                }
            }
            x = s.p_prior.as_deref_mut();
        }
    }
    srclist_renumber_cursors(p, map, &mut sel.p_src, i_except);
    walk_s(map, sel);
}

// ---------------------------------------------------------------------
// sqlite3Select: FROM-clause subqueries.
// ---------------------------------------------------------------------

/// `struct SubstContext`.
struct SubstContext<'a> {
    /// `iTable`: replace references to this table.
    i_table: i32,
    /// `iNewTable`: replace with this table.
    i_new_table: i32,
    /// `isOuterJoin`: add `TK_IF_NULL_ROW` opcodes on each replacement.
    is_outer_join: bool,
    /// `nSelDepth`: depth of sub-query recursion. Top==1.
    n_sel_depth: u8,
    /// `pEList`: replacement expressions (`None`: unwrap mode).
    p_e_list: Option<&'a ExprList>,
    /// `pCList`: collation sequences for the replacements.
    p_c_list: Option<&'a ExprList>,
}

/// `sqlite3ExprAddCollateString`.
fn add_collate_string(e: Expr, z: &str) -> Expr {
    Expr::add_collate(e, z)
}

/// `substExpr`.
fn subst_expr(p: &Parse, x: &mut SubstContext, e: &mut Expr) -> Result<()> {
    if e.has(EP_OuterON | EP_InnerON) && e.w_i_join == x.i_table {
        e.w_i_join = x.i_new_table;
    }
    if e.op == TK_COLUMN
        && e.i_table == x.i_table
        && let Some(e_list) = x.p_e_list
        && !e.has(EP_FixedCol)
    {
        let i_column = e.i_column as usize;
        let mut copy = e_list.a[i_column].p_expr.clone();
        if sqlite3_expr_is_vector(&copy) {
            // sqlite3VectorErrorMsg (no error offset).
            let msg = match copy.x_select.as_deref() {
                Some(s) if copy.op == TK_SELECT || copy.op == TK_EXISTS => {
                    subselect_error_msg(s.p_e_list.n_expr(), 1)
                }
                _ => String::from("row value misused"),
            };
            return Err(Error::Error(msg));
        }
        if x.is_outer_join && (copy.op != TK_COLUMN || copy.i_table != x.i_new_table) {
            copy = Expr {
                op: TK_IF_NULL_ROW,
                p_left: Some(Box::new(copy)),
                i_table: x.i_new_table,
                i_column: -99,
                flags: EP_IfNullRow,
                ..Expr::default()
            };
        }
        let mut new = copy;
        if x.is_outer_join {
            new.flags |= EP_CanBeNull;
        }
        if new.op == TK_TRUEFALSE {
            new.i_value = i64::from(sqlite3_expr_truth_value(&new));
            new.op = TK_INTEGER;
            new.flags |= EP_IntValue;
        }
        // Ensure that the expression now has an implicit collation sequence,
        // just as it did when it was a column of a view or sub-query.
        let nat = sqlite3_expr_coll_seq(p, &new)?;
        let c_list = x.p_c_list.expect("pCList");
        let coll = sqlite3_expr_coll_seq(p, &c_list.a[i_column].p_expr)?;
        let same = match (&nat, &coll) {
            (None, None) => true,
            (Some(a), Some(b)) => a.name.eq_ignore_ascii_case(&b.name),
            _ => false,
        };
        if !same || (new.op != TK_COLUMN && new.op != TK_COLLATE) {
            let z = coll
                .as_ref()
                .map_or("BINARY", |c| c.name.as_str())
                .to_string();
            new = add_collate_string(new, &z);
        }
        new.flags &= !EP_Collate;
        if e.has(EP_OuterON | EP_InnerON) {
            super::from::sqlite3_set_join_expr(
                &mut new,
                e.w_i_join,
                e.flags & (EP_OuterON | EP_InnerON),
            );
        }
        *e = new;
        return Ok(());
    }
    if e.op == TK_IF_NULL_ROW && e.i_table == x.i_table {
        if x.p_e_list.is_none() {
            // Unwrap mode (unwrapIfNullRow).
            let inner = *e.p_left.take().expect("IF_NULL_ROW operand");
            *e = inner;
            return subst_expr(p, x, e);
        }
        e.i_table = x.i_new_table;
    }
    if e.op == TK_AGG_FUNCTION && x.p_e_list.is_some() && e.op2 >= x.n_sel_depth {
        e.op2 -= 1;
    }
    if let Some(l) = e.p_left.as_deref_mut() {
        subst_expr(p, x, l)?;
    }
    if let Some(r) = e.p_right.as_deref_mut() {
        subst_expr(p, x, r)?;
    }
    if let Some(s) = e.x_select.as_deref_mut() {
        subst_select(p, x, s, true)?;
    } else if let Some(l) = &mut e.x_list {
        subst_expr_list(p, x, Some(l))?;
    }
    if e.has(EP_WinFunc)
        && let Some(w) = e.y_win.as_deref_mut()
    {
        if let Some(f) = w.p_filter.as_deref_mut() {
            subst_expr(p, x, f)?;
        }
        subst_expr_list(p, x, w.p_partition.as_mut())?;
        subst_expr_list(p, x, w.p_order_by.as_mut())?;
    }
    Ok(())
}

/// `substExprList`.
fn subst_expr_list(p: &Parse, x: &mut SubstContext, list: Option<&mut ExprList>) -> Result<()> {
    if let Some(l) = list {
        for it in &mut l.a {
            subst_expr(p, x, &mut it.p_expr)?;
        }
    }
    Ok(())
}

/// `substSelect`.
fn subst_select(p: &Parse, x: &mut SubstContext, sel: &mut Select, do_prior: bool) -> Result<()> {
    x.n_sel_depth += 1;
    let mut cur = Some(sel);
    while let Some(s) = cur {
        subst_expr_list(p, x, Some(&mut s.p_e_list))?;
        subst_expr_list(p, x, s.p_group_by.as_mut())?;
        subst_expr_list(p, x, s.p_order_by.as_mut())?;
        if let Some(h) = &mut s.p_having {
            subst_expr(p, x, h)?;
        }
        if let Some(w) = &mut s.p_where {
            subst_expr(p, x, w)?;
        }
        for it in &mut s.p_src.a {
            if let Some(sub) = it.p_select.as_deref_mut() {
                subst_select(p, x, sub, true)?;
            }
            // Virtual-table area: table-valued-function arguments.
            subst_expr_list(p, x, it.func_args.as_mut())?;
        }
        cur = if do_prior {
            s.p_prior.as_deref_mut()
        } else {
            None
        };
    }
    x.n_sel_depth -= 1;
    Ok(())
}

/// `unwrapIfNullRow`: drop the `TK_IF_NULL_ROW` wrappers keyed to `i_cur`.
pub fn unwrap_if_null_row(p: &Parse, sel: &mut Select, i_cur: i32) -> Result<()> {
    let mut x = SubstContext {
        i_table: i_cur,
        i_new_table: i_cur,
        is_outer_join: false,
        n_sel_depth: 0,
        p_e_list: None,
        p_c_list: None,
    };
    subst_select(p, &mut x, sel, false)
}

/// `recomputeColumnsUsed`: the `colUsed` mask of FROM term `i` of `sel`,
/// from every column reference to it in `sel` (subqueries included).
fn recompute_columns_used(sel: &mut Select, i: usize) {
    fn walk_e(e: &Expr, cur: i32, m: &mut u64) {
        if e.op == TK_COLUMN && e.i_table == cur && e.i_column >= 0 {
            *m |= 1u64 << (e.i_column as u32).min(63);
        }
        if let Some(l) = e.p_left.as_deref() {
            walk_e(l, cur, m);
        }
        if let Some(r) = e.p_right.as_deref() {
            walk_e(r, cur, m);
        }
        if let Some(l) = &e.x_list {
            for it in &l.a {
                walk_e(&it.p_expr, cur, m);
            }
        }
        if let Some(s) = e.x_select.as_deref() {
            walk_s(s, cur, m);
        }
    }
    fn walk_s(sel: &Select, cur: i32, m: &mut u64) {
        let mut s = Some(sel);
        while let Some(x) = s {
            let lists = [
                Some(&x.p_e_list),
                x.p_group_by.as_ref(),
                x.p_order_by.as_ref(),
            ];
            for l in lists.into_iter().flatten() {
                for it in &l.a {
                    walk_e(&it.p_expr, cur, m);
                }
            }
            for e in [x.p_where.as_ref(), x.p_having.as_ref()]
                .into_iter()
                .flatten()
            {
                walk_e(e, cur, m);
            }
            if let Some((l, o)) = &x.p_limit {
                walk_e(l, cur, m);
                if let Some(o) = o {
                    walk_e(o, cur, m);
                }
            }
            for it in &x.p_src.a {
                if let Some(sub) = it.p_select.as_deref() {
                    walk_s(sub, cur, m);
                }
                // sqlite3WalkSelectFrom: a table-valued function's arguments.
                for a in it.func_args.iter().flat_map(|l| l.a.iter()) {
                    walk_e(&a.p_expr, cur, m);
                }
            }
            s = x.p_prior.as_deref();
        }
    }
    let cur = sel.p_src.a[i].i_cursor;
    let mut m = 0;
    walk_s(sel, cur, &mut m);
    sel.p_src.a[i].col_used = m;
}

/// `flattenSubquery`: merge the subquery of FROM term `i_from` into `sel`
/// if all the restrictions allow it. Returns whether it did.
fn flatten_subquery(p: &mut Parse, sel: &mut Select, i_from: usize, is_agg: bool) -> Result<bool> {
    let n_src = sel.p_src.a.len();
    let item = &sel.p_src.a[i_from];
    let i_parent = item.i_cursor;
    let sub = item.p_select.as_deref().expect("subquery");
    if !sel.p_win.is_empty() || !sub.p_win.is_empty() {
        return Ok(false); // (25)
    }
    if sub.p_limit.is_some() && sel.p_limit.is_some() {
        return Ok(false); // (13)
    }
    if sub.p_limit.as_ref().is_some_and(|l| l.1.is_some()) {
        return Ok(false); // (14)
    }
    if sel.sel_flags & SF_Compound != 0 && sub.p_limit.is_some() {
        return Ok(false); // (15)
    }
    if sub.p_src.a.is_empty() {
        return Ok(false); // (7)
    }
    if sub.sel_flags & SF_Distinct != 0 {
        return Ok(false); // (4)
    }
    if sub.p_limit.is_some() && (n_src > 1 || is_agg) {
        return Ok(false); // (8)(9)
    }
    if sel.p_order_by.is_some() && sub.p_order_by.is_some() {
        return Ok(false); // (11)
    }
    if is_agg && sub.p_order_by.is_some() {
        return Ok(false); // (16)
    }
    if sub.p_limit.is_some() && sel.p_where.is_some() {
        return Ok(false); // (19)
    }
    if sub.p_limit.is_some() && sel.sel_flags & SF_Distinct != 0 {
        return Ok(false); // (21)
    }
    if sub.sel_flags & SF_Recursive != 0 {
        return Ok(false); // (22)
    }
    let mut is_outer_join = false;
    if item.jointype & (JT_OUTER | JT_LTORJ) != 0 {
        if sub.p_src.a.len() > 1
            || sel.sel_flags & SF_Distinct != 0
            || item.jointype & JT_RIGHT != 0
        {
            return Ok(false); // (3a) (3d) (26)
        }
        is_outer_join = true;
    }
    if i_from > 0 && sub.p_src.a[0].jointype & JT_LTORJ != 0 {
        return Ok(false); // (27a)
    }
    if sub.p_prior.is_some() {
        if sub.p_order_by.is_some() {
            return Ok(false); // (20)
        }
        if is_agg || sel.sel_flags & SF_Distinct != 0 || is_outer_join {
            return Ok(false); // (17d1) (17d2) (17f)
        }
        let mut s1 = Some(sub);
        while let Some(x) = s1 {
            if x.sel_flags & (SF_Distinct | SF_Aggregate) != 0
                || (x.p_prior.is_some() && x.op != TK_ALL)
                || x.p_src.a.is_empty()
                || !x.p_win.is_empty()
            {
                return Ok(false); // (17b) (17a) (17c) (17e)
            }
            if i_from > 0 && x.p_src.a[0].jointype & JT_LTORJ != 0 {
                return Ok(false); // (17g) (27b)
            }
            s1 = x.p_prior.as_deref();
        }
        if sel
            .p_order_by
            .as_ref()
            .is_some_and(|ob| ob.a.iter().any(|it| it.i_order_by_col == 0))
        {
            return Ok(false); // (18)
        }
        if sel.sel_flags & SF_Recursive != 0 {
            return Ok(false); // (23)
        }
        if compound_has_different_affinities(sub) {
            return Ok(false); // (17h)
        }
        if n_src > 1 {
            if p.vars.n_select > 500 {
                return Ok(false);
            }
            if sel.p_order_by.is_some() && src_list_has_coroutine(&sel.p_src, Some(i_from)) {
                return Ok(false);
            }
        }
    }

    // If we reach this point, flattening is permitted. Authorize the
    // subquery (its name is the context).
    super::auth::auth_flattened_subquery(p, &sel.p_src.a[i_from].z_name)?;
    // Detach the
    // subquery (`sqlite3SubqueryDetach`); the FROM term stays (its cursor
    // and join type) until replaced by the subquery's FROM terms.
    let sub1 = {
        let it = &mut sel.p_src.a[i_from];
        it.p_tab = None;
        it.z_name = String::new();
        it.z_alias = None;
        *it.p_select.take().expect("subquery")
    };
    let arms = super::select::select_unlink(sub1);
    // findLeftmostExprlist: the collations of the compound's columns.
    let c_list = arms[0].p_e_list.clone();
    if arms.len() > 1 {
        // The compound-subquery flattening: N-1 copies of the parent query
        // (without ORDER BY / LIMIT) joined to its left by UNION ALL.
        let mut map = if n_src > 1 {
            let mut m = alloc::vec![0i32; p.n_tab as usize + 1];
            m[0] = p.n_tab;
            Some(m)
        } else {
            None
        };
        for _ in 1..arms.len() {
            let order_by = sel.p_order_by.take();
            let limit = sel.p_limit.take();
            let prior = sel.p_prior.take();
            let mut new = sel.clone();
            sel.p_limit = limit;
            sel.p_order_by = order_by;
            sel.op = TK_ALL;
            new.sel_id = next_sel_id(p);
            if let Some(m) = map.as_mut() {
                renumber_cursors(p, &mut new, m, Some(i_from));
            }
            new.p_prior = prior;
            sel.p_prior = Some(Box::new(new));
        }
    }
    // Move the FROM terms of each arm into its parent (the rightmost arm
    // into `sel`, the others into the copies), substituting the arm's
    // result expressions for references to the subquery.
    let mut parent = Some(sel);
    for sub in arms.into_iter().rev() {
        let par = parent.take().expect("one parent per arm");
        flatten_into_parent(p, par, sub, i_from, i_parent, is_outer_join, &c_list)?;
        parent = par.p_prior.as_deref_mut();
    }
    Ok(true)
}

/// The per-parent loop of `flattenSubquery`: replace FROM term `i_from` of
/// `parent` by the FROM clause of `sub` and substitute.
fn flatten_into_parent(
    p: &mut Parse,
    parent: &mut Select,
    mut sub: Select,
    i_from: usize,
    i_parent: i32,
    is_outer_join: bool,
    c_list: &ExprList,
) -> Result<()> {
    let jointype = parent.p_src.a[i_from].jointype;
    let sub_src = core::mem::take(&mut sub.p_src);
    let n_sub_src = sub_src.a.len();
    let i_new_parent = sub_src.a[0].i_cursor;
    let mut moved: Vec<SrcItem> = sub_src
        .a
        .into_iter()
        .map(|mut it| {
            it.jointype |= jointype & JT_LTORJ;
            it
        })
        .collect();
    moved[0].jointype |= jointype;
    parent.p_src.a.splice(i_from..=i_from, moved);

    if let Some(mut ob) = sub.p_order_by.take() {
        for it in &mut ob.a {
            it.i_order_by_col = 0;
        }
        parent.p_order_by = Some(ob);
    }
    let mut p_where = sub.p_where.take();
    if is_outer_join && let Some(w) = &mut p_where {
        super::from::sqlite3_set_join_expr(w, i_new_parent, EP_OuterON);
    }
    if let Some(w) = p_where {
        parent.p_where = Some(match parent.p_where.take() {
            Some(pw) => Expr::pexpr(TK_AND, Some(w), Some(pw)),
            None => w,
        });
    }
    {
        let mut x = SubstContext {
            i_table: i_parent,
            i_new_table: i_new_parent,
            is_outer_join,
            n_sel_depth: 0,
            p_e_list: Some(&sub.p_e_list),
            p_c_list: Some(c_list),
        };
        subst_select(p, &mut x, parent, false)?;
    }
    parent.sel_flags |= sub.sel_flags & SF_Compound;
    if let Some(l) = sub.p_limit.take() {
        parent.p_limit = Some(l);
    }
    for i in 0..n_sub_src {
        recompute_columns_used(parent, i + i_from);
    }
    Ok(())
}

/// `compoundHasDifferentAffinities`.
fn compound_has_different_affinities(sel: &Select) -> bool {
    for (ii, it) in sel.p_e_list.a.iter().enumerate() {
        let aff = sqlite3_expr_affinity(&it.p_expr);
        let mut s1 = sel.p_prior.as_deref();
        while let Some(x) = s1 {
            if sqlite3_expr_affinity(&x.p_e_list.a[ii].p_expr) != aff {
                return true;
            }
            s1 = x.p_prior.as_deref();
        }
    }
    false
}

/// `srcListHasCoroutine`.
fn src_list_has_coroutine(src: &SrcList, i_except: Option<usize>) -> bool {
    for (i, it) in src.a.iter().enumerate() {
        if Some(i) == i_except {
            continue;
        }
        if it.via_coroutine {
            return true;
        }
        if let Some(sub) = it.p_select.as_deref() {
            let mut s = Some(sub);
            while let Some(x) = s {
                if src_list_has_coroutine(&x.p_src, None) {
                    return true;
                }
                s = x.p_prior.as_deref();
            }
        }
    }
    false
}

/// The FROM-clause loop of `sqlite3Select` before code generation
/// (tag-select-0200): OUTER JOIN strength reduction, ORDER BY elimination
/// in subqueries and query flattening.
#[inline(never)]
pub fn select_from_terms_simplify(p: &mut Parse, sel: &mut Select, is_agg: bool) -> Result<()> {
    let mut i = 0usize;
    while sel.p_prior.is_none() && i < sel.p_src.a.len() {
        super::from::sqlite3_simplify_outer_join_item(p, sel, i)?;
        let n_src = sel.p_src.a.len();
        let second_jt = sel.p_src.a.get(1).map_or(0, |it| it.jointype);
        let item = &mut sel.p_src.a[i];
        let Some(sub) = item.p_select.as_deref_mut() else {
            i += 1;
            continue;
        };
        let tab = item.p_tab.as_ref().expect("subquery table");
        if tab.a_col.len() != sub.p_e_list.a.len() {
            let msg = format!(
                "expected {} columns for '{}' but got {}",
                tab.a_col.len(),
                tab.name,
                sub.p_e_list.a.len()
            );
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
        if item
            .cte_use
            .as_ref()
            .is_some_and(|u| u.borrow().e_m10d == M10d_Yes)
        {
            i += 1;
            continue;
        }
        if sub.sel_flags & SF_Aggregate != 0 {
            i += 1;
            continue;
        }
        if sub.p_order_by.is_some()
            && (sel.p_order_by.is_some() || n_src > 1)
            && sub.p_limit.is_none()
            && sub.sel_flags & (SF_OrderByReqd | SF_Recursive) == 0
            && sel.sel_flags & SF_OrderByReqd == 0
        {
            // selectOmitOrderBy
            sub.p_order_by = None;
        }
        if sub.p_order_by.is_some()
            && i == 0
            && sel.sel_flags & SF_ComplexResult != 0
            && (n_src == 1 || second_jt & (JT_OUTER | JT_CROSS) != 0)
        {
            i += 1;
            continue;
        }
        if flatten_subquery(p, sel, i, is_agg)? {
            i = 0;
            continue;
        }
        i += 1;
    }
    Ok(())
}

/// `isSelfJoinView`: an earlier FROM term in `first..end` that is the same
/// view or CTE as term `this`, and so can share its materialization.
fn is_self_join_view(src: &SrcList, this: usize, first: usize, end: usize) -> Option<usize> {
    let t = &src.a[this];
    let sel = t.p_select.as_deref().expect("subquery");
    if sel.sel_flags & SF_PushDown != 0 {
        return None;
    }
    let has_schema = |it: &SrcItem| {
        it.p_tab
            .as_ref()
            .is_some_and(|tab| tab.tab_flags & TF_Ephemeral == 0)
    };
    for (k, it) in src.a.iter().enumerate().take(end).skip(first) {
        let Some(s1) = it.p_select.as_deref() else {
            continue;
        };
        if it.via_coroutine || it.z_name.is_empty() {
            continue;
        }
        if has_schema(it) != has_schema(t) {
            continue;
        }
        if !it.z_name.eq_ignore_ascii_case(&t.z_name) {
            continue;
        }
        if !has_schema(it) && sel.sel_id != s1.sel_id {
            continue;
        }
        if s1.sel_flags & SF_PushDown != 0 {
            continue;
        }
        return Some(k);
    }
    None
}

/// `fromClauseTermCanBeCoroutine`.
fn from_clause_term_can_be_coroutine(src: &SrcList, i: usize, sel_flags: u32) -> bool {
    let item = &src.a[i];
    if let Some(u) = &item.cte_use {
        let u = u.borrow();
        if u.e_m10d == M10d_Yes {
            return false; // (2a)
        }
        if u.n_use >= 2 && u.e_m10d != M10d_No {
            return false; // (2b)
        }
    }
    if src.a[0].jointype & JT_LTORJ != 0 {
        return false; // (3)
    }
    if is_self_join_view(src, i, i + 1, src.a.len()).is_some() {
        return false; // (5)
    }
    if i == 0 {
        if src.a.len() == 1 {
            return true; // (1a)
        }
        if src.a[1].jointype & JT_CROSS != 0 {
            return true; // (1b)
        }
        return sel_flags & SF_UpdateFrom == 0; // (1c-iii)
    }
    if sel_flags & SF_UpdateFrom != 0 {
        return false; // (1c-iii)
    }
    let mut k = i;
    loop {
        if src.a[k].jointype & (JT_OUTER | JT_CROSS) != 0 {
            return false; // (1c-ii)
        }
        if k == 0 {
            break;
        }
        k -= 1;
        if src.a[k].p_select.is_some() {
            return false; // (1c-i)
        }
    }
    true
}

/// `sqlite3ExprIsTableConstant(p, iCur, bAllowSubq=1)`: whether `e` is
/// constant for any single row of cursor `i_cur`, uncorrelated subqueries
/// counting as constants (`exprSelectWalkTableConstant`).
fn expr_is_table_constant_allow_subq(e: &Expr, i_cur: i32) -> bool {
    match e.op {
        TK_ID | TK_COLUMN | TK_AGG_FUNCTION | TK_AGG_COLUMN => {
            if !(e.has(EP_FixedCol) || (e.op == TK_COLUMN && e.i_table == i_cur)) {
                return false;
            }
        }
        TK_IF_NULL_ROW | TK_REGISTER | TK_RAISE => return false,
        TK_FUNCTION if !e.has(EP_ConstFunc) || e.has(EP_WinFunc) => return false,
        _ => {}
    }
    if let Some(sel) = &e.x_select
        && sel.sel_flags & SF_Correlated != 0
    {
        return false;
    }
    e.p_left
        .as_deref()
        .is_none_or(|l| expr_is_table_constant_allow_subq(l, i_cur))
        && e.p_right
            .as_deref()
            .is_none_or(|r| expr_is_table_constant_allow_subq(r, i_cur))
        && e.x_list.as_ref().is_none_or(|l| {
            l.a.iter()
                .all(|it| expr_is_table_constant_allow_subq(&it.p_expr, i_cur))
        })
}

/// `sqlite3ExprIsSingleTableConstraint(pExpr, pSrcList, iSrc, 1)`.
fn expr_is_single_table_constraint_allow_subq(e: &Expr, src: &SrcList, i_src: usize) -> bool {
    let item = &src.a[i_src];
    if item.jointype & JT_LTORJ != 0 {
        return false;
    }
    if item.jointype & JT_LEFT != 0 {
        if !e.has(EP_OuterON) || e.w_i_join != item.i_cursor {
            return false;
        }
    } else if e.has(EP_OuterON) {
        return false;
    }
    if e.has(EP_OuterON | EP_InnerON) && src.a[0].jointype & JT_LTORJ != 0 {
        for jj in &src.a[..i_src] {
            if e.w_i_join == jj.i_cursor {
                if jj.jointype & JT_LTORJ != 0 {
                    return false;
                }
                break;
            }
        }
    }
    expr_is_table_constant_allow_subq(e, item.i_cursor)
}

/// `pushDownIsEqualityInvariant`: whether `w` gives the same result for
/// every row of a group of rows the subquery of `item` collapses into one
/// (DISTINCT, UNION, …): its columns must be used as GROUP BY terms would.
fn push_down_is_equality_invariant(p: &Parse, w: &Expr, item: &SrcItem) -> Result<bool> {
    let tab = item.p_tab.clone().expect("table");
    let mut list = ExprList::default();
    for i in 0..tab.a_col.len() {
        let col = Expr {
            op: TK_COLUMN,
            i_agg: -1,
            i_table: item.i_cursor,
            i_column: i as i16,
            y_tab: Some(tab.clone()),
            ..Expr::default()
        };
        list.a.push(ExprListItem {
            p_expr: col,
            ..ExprListItem::default()
        });
    }
    super::aggregate::is_constant_or_group_by(p, w, &list)
}

/// `pushDownWhereTerms`: copy the WHERE terms of the outer query that
/// constrain only FROM term `i_src` into its subquery `subq`. Returns the
/// number of terms pushed down.
fn push_down_where_terms(
    p: &mut Parse,
    subq: &mut Select,
    where_: Option<&mut Expr>,
    src: &SrcList,
    i_src: usize,
) -> Result<usize> {
    let Some(mut w) = where_ else {
        return Ok(0);
    };
    let item = &src.a[i_src];
    if subq.sel_flags & (SF_Recursive | SF_MultiPart) != 0 {
        return Ok(0); // (2) (11)
    }
    if item.jointype & (JT_LTORJ | JT_RIGHT) != 0 {
        return Ok(0); // (10)
    }
    let mut b_collapse = false;
    if subq.p_prior.is_some() {
        let mut not_union_all = false;
        for x in select_arms(subq) {
            if x.sel_flags & SF_Distinct != 0 {
                b_collapse = true;
            }
            if x.op != TK_ALL && x.op != TK_SELECT {
                not_union_all = true;
                b_collapse = true;
            }
            if !x.p_win.is_empty() {
                return Ok(0); // (6b)
            }
        }
        if not_union_all {
            for x in select_arms(subq) {
                for it in &x.p_e_list.a {
                    let c = sqlite3_expr_coll_seq(p, &it.p_expr)?;
                    if !c.as_ref().is_none_or(coll_is_binary) {
                        return Ok(0); // (8)
                    }
                }
            }
        }
    } else {
        if super::window::select_head_window(subq).is_some_and(|w| w.p_partition.is_none()) {
            return Ok(0);
        }
        if subq.sel_flags & SF_Distinct != 0 {
            b_collapse = true;
        }
    }
    if subq.p_limit.is_some() {
        return Ok(0); // (3)
    }
    let mut n_chng = 0;
    while w.op == TK_AND {
        n_chng += push_down_where_terms(p, subq, w.p_right.as_deref_mut(), src, i_src)?;
        w = w.p_left.as_deref_mut().expect("AND operand");
    }
    if !expr_is_single_table_constraint_allow_subq(w, src, i_src) {
        return Ok(n_chng);
    }
    if b_collapse && !push_down_is_equality_invariant(p, w, item)? {
        return Ok(n_chng); // (13)
    }
    n_chng += 1;
    subq.sel_flags |= SF_PushDown;
    let c_list = select_arms(subq)[0].p_e_list.clone();
    let mut cur = Some(subq);
    while let Some(s) = cur {
        let mut new = w.clone();
        super::from::sqlite3_unset_join_expr(&mut new, -1, true);
        let e_list = s.p_e_list.clone();
        let mut x = SubstContext {
            i_table: item.i_cursor,
            i_new_table: item.i_cursor,
            is_outer_join: false,
            n_sel_depth: 0,
            p_e_list: Some(&e_list),
            p_c_list: Some(&c_list),
        };
        subst_expr(p, &mut x, &mut new)?;
        if new.op == TK_IN
            && let Some(ns) = new.x_select.as_deref_mut()
        {
            ns.sel_flags |= SF_ClonedRhsIn;
            if let Some(ws) = w.x_select.as_deref_mut() {
                ws.sel_flags |= SF_ClonedRhsIn;
            }
        }
        if let Some(hw) = super::window::select_head_window(s) {
            // pushDownWindowCheck: restriction (6c).
            let part = hw.p_partition.unwrap_or_default();
            if !super::aggregate::is_constant_or_group_by(p, &new, &part)? {
                n_chng -= 1;
                break;
            }
        }
        if s.sel_flags & SF_Aggregate != 0 {
            s.p_having = super::from::sqlite3_expr_and(s.p_having.take(), Some(new));
        } else {
            s.p_where = super::from::sqlite3_expr_and(s.p_where.take(), Some(new));
        }
        cur = s.p_prior.as_deref_mut();
    }
    Ok(n_chng)
}

/// `disableUnusedSubqueryResultColumns`: result columns of the subquery
/// `sub` of `item` that the outer query never reads become NULL.
fn disable_unused_subquery_result_columns(item: &SrcItem, sub: &mut Select) -> usize {
    if item.is_correlated || item.cte_use.is_some() {
        return 0;
    }
    let n_col = item.p_tab.as_ref().expect("table").a_col.len();
    for x in select_arms(sub) {
        if x.sel_flags & (SF_Distinct | SF_Aggregate) != 0 {
            return 0;
        }
        if x.p_prior.is_some() && x.op != TK_ALL {
            return 0;
        }
        if !x.p_win.is_empty() {
            return 0;
        }
    }
    let mut col_used = item.col_used;
    if let Some(ob) = &sub.p_order_by {
        for it in &ob.a {
            if it.i_order_by_col > 0 {
                let c = u32::from(it.i_order_by_col - 1).min(63);
                col_used |= 1u64 << c;
            }
        }
    }
    let mut n_chng = 0;
    for j in 0..n_col {
        let m = 1u64 << j.min(63);
        if m & col_used != 0 {
            continue;
        }
        let mut x = Some(&mut *sub);
        while let Some(arm) = x {
            let y = &mut arm.p_e_list.a[j].p_expr;
            if y.op != TK_NULL {
                y.op = TK_NULL;
                y.flags &= !(EP_Skip | EP_Unlikely);
                n_chng += 1;
            }
            x = arm.p_prior.as_deref_mut();
        }
    }
    if n_chng != 0 {
        sub.sel_flags |= SF_PushDown;
    }
    n_chng
}

/// The FROM-clause loop of `sqlite3Select` that codes the subqueries
/// (tag-select-0400): push-down, NULLing of unused columns, then a
/// co-routine, a reused CTE / view materialization, or a materialization.
pub fn select_code_from_subqueries(p: &mut Parse, sel: &mut Select) -> Result<()> {
    for i in 0..sel.p_src.a.len() {
        // Authorize unreferenced tables (tag-select-0410).
        super::auth::auth_unused_table(p, &sel.p_src.a[i])?;
        if sel.p_src.a[i].p_select.is_none() || sel.p_src.a[i].subq_addr_fill_sub != 0 {
            continue;
        }
        let z = sel.p_src.a[i].z_name.clone();
        let ctx = (!z.is_empty()).then_some(z.as_str());
        super::auth::with_auth_context(p, ctx, |p| code_one_from_subquery(p, sel, i))?;
    }
    Ok(())
}

/// One iteration of [`select_code_from_subqueries`].
fn code_one_from_subquery(p: &mut Parse, sel: &mut Select, i: usize) -> Result<()> {
    // Predicate push-down (tag-select-0420).
    let can_push = sel.p_src.a[i]
        .cte_use
        .as_ref()
        .is_none_or(|u| u.borrow().e_m10d != M10d_Yes && u.borrow().n_use < 2);
    let mut sub = sel.p_src.a[i].p_select.take().expect("subquery");
    let r = (|| -> Result<()> {
        if can_push {
            push_down_where_terms(p, &mut sub, sel.p_where.as_mut(), &sel.p_src, i)?;
        }
        // tag-select-0440
        disable_unused_subquery_result_columns(&sel.p_src.a[i], &mut sub);
        Ok(())
    })();
    sel.p_src.a[i].p_select = Some(sub);
    r?;
    let name = src_item_name_alt2(&sel.p_src.a[i]);
    // tag-select-0480
    let coroutine = from_clause_term_can_be_coroutine(&sel.p_src, i, sel.sel_flags);
    let cte_m9e = sel.p_src.a[i]
        .cte_use
        .as_ref()
        .map_or(0, |u| u.borrow().addr_m9e);
    if !coroutine && cte_m9e > 0 {
        // tag-select-0484: the CTE's materialization code is generated
        // already; run it (once) and make this cursor a copy of its table.
        let u = sel.p_src.a[i]
            .cte_use
            .as_ref()
            .expect("cte")
            .borrow()
            .clone();
        let i_cursor = sel.p_src.a[i].i_cursor;
        let addr_once = p.v.add_op0(OP_Once);
        p.v.add_op2(OP_Gosub, u.reg_rtn, u.addr_m9e);
        if i_cursor != u.i_cur {
            p.v.add_op2(OP_OpenDup, i_cursor, u.i_cur);
            p.v.comment(name.clone());
        }
        p.v.jump_here(addr_once);
        if i_cursor != u.i_cur {
            p.v.add_op1(OP_NullRow, i_cursor);
        }
        sel.p_src.a[i]
            .p_select
            .as_mut()
            .expect("subquery")
            .n_select_row = u.n_row_est;
        return Ok(());
    }
    if !coroutine && let Some(k) = is_self_join_view(&sel.p_src, i, 0, i) {
        // tag-select-0486: a view materialized by a prior entry of this
        // FROM clause.
        let prior = &sel.p_src.a[k];
        let (reg_return, addr_fill, i_prior) = (
            prior.subq_reg_return,
            prior.subq_addr_fill_sub,
            prior.i_cursor,
        );
        let n_row = prior.p_select.as_ref().expect("subquery").n_select_row;
        if addr_fill != 0 {
            p.v.add_op2(OP_Gosub, reg_return, addr_fill);
        }
        p.v.add_op2(OP_OpenDup, sel.p_src.a[i].i_cursor, i_prior);
        sel.p_src.a[i]
            .p_select
            .as_mut()
            .expect("subquery")
            .n_select_row = n_row;
        return Ok(());
    }
    let mut sub = sel.p_src.a[i].p_select.take().expect("subquery");
    let r = if coroutine {
        code_coroutine(p, &mut sel.p_src.a[i], &mut sub, &name)
    } else {
        code_materialize(p, &mut sel.p_src.a[i], &mut sub, &name)
    };
    sel.p_src.a[i].p_select = Some(sub);
    r
}

/// tag-select-0482: implement the subquery as a co-routine.
fn code_coroutine(p: &mut Parse, item: &mut SrcItem, sub: &mut Select, name: &str) -> Result<()> {
    let addr_top = p.v.current_addr() + 1;
    let reg_return = p.alloc_mem();
    p.v.add_op3(OP_InitCoroutine, reg_return, 0, addr_top);
    p.v.comment(name.to_string());
    item.subq_reg_return = reg_return;
    item.subq_addr_fill_sub = addr_top;
    let mut dest = sqlite3_select_dest_init(SRT_Coroutine, reg_return);
    crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, format!("CO-ROUTINE {name}"));
    sqlite3_select(p, sub, &mut dest)?;
    Rc::make_mut(item.p_tab.as_mut().expect("table")).n_row_log_est = sub.n_select_row;
    item.via_coroutine = true;
    item.subq_reg_result = dest.i_sdst;
    p.end_coroutine(reg_return);
    p.v.comment(format!("end {name}"));
    p.v.jump_here(addr_top - 1);
    p.clear_temp_reg_cache();
    Ok(())
}

/// tag-select-0488: materialize the subquery into the ephemeral table of
/// the FROM term, once unless it is correlated.
fn code_materialize(p: &mut Parse, item: &mut SrcItem, sub: &mut Select, name: &str) -> Result<()> {
    let reg_return = p.alloc_mem();
    let top_addr = p.v.add_op0(OP_Goto);
    item.subq_reg_return = reg_return;
    item.subq_addr_fill_sub = top_addr + 1;
    item.is_materialized = true;
    let mut once_addr = 0;
    if !item.is_correlated {
        once_addr = p.v.add_op0(OP_Once);
        p.v.comment(format!("materialize {name}"));
    } else {
        p.v.noop_comment(format!("materialize {name}"));
    }
    let mut dest = sqlite3_select_dest_init(SRT_EphemTab, item.i_cursor);
    let addr_explain =
        crate::vm::planner::where_::sqlite3_vdbe_explain(p, 1, format!("MATERIALIZE {name}"));
    let addr_start = p.v.current_addr();
    sqlite3_select(p, sub, &mut dest)?;
    // EQP: the ephemeral table of the materialization has its plan line.
    for a in addr_start..p.v.current_addr() {
        let op = p.v.get_op(a);
        if op.opcode == OP_OpenEphemeral && op.p1 == item.i_cursor {
            p.sq.eqp_ephemeral.push(a);
        }
    }
    Rc::make_mut(item.p_tab.as_mut().expect("table")).n_row_log_est = sub.n_select_row;
    if once_addr != 0 {
        p.v.jump_here(once_addr);
    }
    p.v.add_op2(OP_Return, reg_return, top_addr + 1);
    p.v.comment(format!("end {name}"));
    crate::vm::planner::where_::sqlite3_vdbe_scan_status_range(p, addr_explain, addr_explain, -1);
    p.v.jump_here(top_addr);
    p.clear_temp_reg_cache();
    if let Some(u) = &item.cte_use
        && !item.is_correlated
    {
        let mut u = u.borrow_mut();
        u.addr_m9e = top_addr + 1;
        u.reg_rtn = reg_return;
        u.i_cur = item.i_cursor;
        u.n_row_est = sub.n_select_row;
    }
    Ok(())
}

/// `countOfViewOptimization` (tag-select-0350): rewrite
///
/// ```text
/// SELECT count(*) FROM (SELECT … UNION ALL SELECT …)
/// ```
///
/// as `SELECT (SELECT count(*) FROM arm1) + (SELECT count(*) FROM arm2)
/// + …`, so each arm can use `OP_Count`. Returns whether it did.
pub fn count_of_view_optimization(sel: &mut Select) -> bool {
    if sel.sel_flags & SF_Aggregate == 0
        || sel.p_e_list.n_expr() != 1
        || sel.p_where.is_some()
        || sel.p_having.is_some()
        || sel.p_group_by.is_some()
        || sel.p_order_by.is_some()
    {
        return false;
    }
    let e = &sel.p_e_list.a[0].p_expr;
    if e.op != TK_AGG_FUNCTION
        || !e
            .u_token
            .as_deref()
            .is_some_and(|z| z.eq_ignore_ascii_case("count"))
        || e.x_list.is_some()
        || sel.p_src.a.len() != 1
        || e.has(EP_WinFunc)
        || sel.sel_flags & SF_Correlated != 0
    {
        return false;
    }
    let Some(sub) = sel.p_src.a[0].p_select.as_deref() else {
        return false;
    };
    if sub.p_prior.is_none() || sub.sel_flags & SF_CopyCte != 0 {
        return false;
    }
    let mut s1 = Some(sub);
    while let Some(x) = s1 {
        if (x.op != TK_ALL && x.p_prior.is_some())
            || x.p_where.is_some()
            || x.p_limit.is_some()
            || !x.p_win.is_empty()
            || x.sel_flags & (SF_Aggregate | SF_Distinct) != 0
        {
            return false;
        }
        s1 = x.p_prior.as_deref();
    }
    // It is OK to perform the transformation.
    let p_count = core::mem::take(&mut sel.p_e_list.a[0].p_expr);
    let sub = *sel.p_src.a[0].p_select.take().expect("subquery");
    sel.p_src = SrcList::default();
    let mut p_expr: Option<Expr> = None;
    let mut cur = Some(Box::new(sub));
    while let Some(mut s) = cur {
        cur = s.p_prior.take();
        s.sel_flags |= SF_Aggregate;
        s.sel_flags &= !SF_Compound;
        s.n_select_row = 0;
        let mut list = ExprList::default();
        list.append(p_count.clone());
        s.p_e_list = list;
        let mut term = Expr::pexpr(TK_SELECT, None, None);
        term.x_select = Some(s);
        term.flags |= EP_xIsSelect | EP_Subquery;
        term.set_height_and_flags();
        p_expr = Some(match p_expr.take() {
            None => term,
            Some(r) => Expr::pexpr(TK_PLUS, Some(term), Some(r)),
        });
    }
    sel.p_e_list.a[0].p_expr = p_expr.expect("at least one arm");
    sel.sel_flags &= !SF_Aggregate;
    true
}
