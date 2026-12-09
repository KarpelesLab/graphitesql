//! Virtual tables (vtab.c, the `sqlite3_module` interface of sqlite3.h, and
//! the virtual-table parts of build.c / select.c / whereexpr.c).
//!
//! A virtual table is a [`Table`] whose [`Table::vtab`] is set
//! (`eTabType == TABTYP_VTAB`). Its rows come from a module: the planner asks
//! the module how it would scan the table for a set of WHERE constraints
//! ([`VtabModule::best_index`], `xBestIndex`, over an [`IndexInfo`] —
//! `sqlite3_index_info`), and the program drives a cursor
//! ([`VtabCursor`]) with `OP_VOpen` / `OP_VFilter` / `OP_VColumn` /
//! `OP_VNext` (`vdbe::exec_vtab`).
//!
//! The built-in modules are eponymous (they exist without a
//! `CREATE VIRTUAL TABLE`): `generate_series` (series.c), `json_each` /
//! `json_tree` / `jsonb_each` / `jsonb_tree` (json.c) and the `pragma_*`
//! table-valued functions (pragma.c `pragmaVtab`). Their implementations
//! live in `crate::vtab::vm_modules`, as adapters over the legacy engine's
//! code.
//!
//! | Rust | C |
//! |------|---|
//! | [`VtabModule`] | `sqlite3_module` + `sqlite3_vtab` (one connected instance) |
//! | [`VtabCursor`] | `sqlite3_vtab_cursor` |
//! | [`IndexInfo`] | `sqlite3_index_info` + `HiddenIndexInfo` |
//! | [`VTable`] | `VTable` (`pTab->u.vtab.p`) |
//! | [`sqlite3_vtab_eponymous_table`] | `sqlite3VtabEponymousTableInit` (+ `vtabCallConstructor`, `sqlite3_declare_vtab`) |
//! | [`src_item_vtab`] | the eponymous branch of `sqlite3LocateTable` for a FROM term |
//! | [`sqlite3_where_tab_func_args`] | `sqlite3WhereTabFuncArgs` (whereexpr.c) |
//! | [`sqlite3_where_add_limit`] | `sqlite3WhereAddLimit` (whereexpr.c) |

use super::Parse;
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::schema::{COLFLAG_HIDDEN, TF_NO_VISIBLE_ROWID, TF_WITHOUT_ROWID, Table};
use crate::vm::vdbe::exec::VdbeEnv;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

// sqlite3.h: SQLITE_INDEX_CONSTRAINT_*.
/// `SQLITE_INDEX_CONSTRAINT_EQ`.
pub const SQLITE_INDEX_CONSTRAINT_EQ: u8 = 2;
/// `SQLITE_INDEX_CONSTRAINT_GT`.
pub const SQLITE_INDEX_CONSTRAINT_GT: u8 = 4;
/// `SQLITE_INDEX_CONSTRAINT_LE`.
pub const SQLITE_INDEX_CONSTRAINT_LE: u8 = 8;
/// `SQLITE_INDEX_CONSTRAINT_LT`.
pub const SQLITE_INDEX_CONSTRAINT_LT: u8 = 16;
/// `SQLITE_INDEX_CONSTRAINT_GE`.
pub const SQLITE_INDEX_CONSTRAINT_GE: u8 = 32;
/// `SQLITE_INDEX_CONSTRAINT_MATCH`.
pub const SQLITE_INDEX_CONSTRAINT_MATCH: u8 = 64;
/// `SQLITE_INDEX_CONSTRAINT_LIKE`.
pub const SQLITE_INDEX_CONSTRAINT_LIKE: u8 = 65;
/// `SQLITE_INDEX_CONSTRAINT_GLOB`.
pub const SQLITE_INDEX_CONSTRAINT_GLOB: u8 = 66;
/// `SQLITE_INDEX_CONSTRAINT_REGEXP`.
pub const SQLITE_INDEX_CONSTRAINT_REGEXP: u8 = 67;
/// `SQLITE_INDEX_CONSTRAINT_NE`.
pub const SQLITE_INDEX_CONSTRAINT_NE: u8 = 68;
/// `SQLITE_INDEX_CONSTRAINT_ISNOT`.
pub const SQLITE_INDEX_CONSTRAINT_ISNOT: u8 = 69;
/// `SQLITE_INDEX_CONSTRAINT_ISNOTNULL`.
pub const SQLITE_INDEX_CONSTRAINT_ISNOTNULL: u8 = 70;
/// `SQLITE_INDEX_CONSTRAINT_ISNULL`.
pub const SQLITE_INDEX_CONSTRAINT_ISNULL: u8 = 71;
/// `SQLITE_INDEX_CONSTRAINT_IS`.
pub const SQLITE_INDEX_CONSTRAINT_IS: u8 = 72;
/// `SQLITE_INDEX_CONSTRAINT_LIMIT`.
pub const SQLITE_INDEX_CONSTRAINT_LIMIT: u8 = 73;
/// `SQLITE_INDEX_CONSTRAINT_OFFSET`.
pub const SQLITE_INDEX_CONSTRAINT_OFFSET: u8 = 74;
/// `SQLITE_INDEX_CONSTRAINT_FUNCTION`.
pub const SQLITE_INDEX_CONSTRAINT_FUNCTION: u8 = 150;
/// `SQLITE_INDEX_SCAN_UNIQUE`: the scan visits at most one row.
pub const SQLITE_INDEX_SCAN_UNIQUE: i32 = 0x0000_0001;
/// `SQLITE_INDEX_SCAN_HEX`: display `idxNum` as hex in EXPLAIN QUERY PLAN.
pub const SQLITE_INDEX_SCAN_HEX: i32 = 0x0000_0002;
/// `SQLITE_BIG_DBL`.
pub const SQLITE_BIG_DBL: f64 = 1e99;
/// `TF_HasHidden`.
pub const TF_HAS_HIDDEN: u32 = 0x0000_0002;
/// `TF_OOOHidden`: out-of-order hidden columns.
pub const TF_OOO_HIDDEN: u32 = 0x0000_0400;
/// `TF_Eponymous`.
pub const TF_EPONYMOUS: u32 = 0x0000_8000;

/// `struct sqlite3_index_constraint`.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexConstraint {
    /// `iColumn`: the constrained column (-1 for the rowid).
    pub i_column: i32,
    /// `op`: an `SQLITE_INDEX_CONSTRAINT_*` code.
    pub op: u8,
    /// `usable`.
    pub usable: bool,
    /// `iTermOffset`: the WHERE term (numbered across the clause chain).
    pub i_term_offset: i32,
}

/// `struct sqlite3_index_orderby`.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexOrderBy {
    /// `iColumn`.
    pub i_column: i32,
    /// `desc`.
    pub desc: bool,
}

/// `struct sqlite3_index_constraint_usage`.
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexConstraintUsage {
    /// `argvIndex`: if > 0, the constraint's value is argument
    /// `argvIndex - 1` of `xFilter`.
    pub argv_index: i32,
    /// `omit`: do not code a test for this constraint.
    pub omit: bool,
}

/// `sqlite3_index_info` together with its `HiddenIndexInfo`.
#[derive(Debug, Clone, Default)]
pub struct IndexInfo {
    /// `aConstraint[]` (inputs).
    pub a_constraint: Vec<IndexConstraint>,
    /// `aOrderBy[]` (inputs).
    pub a_order_by: Vec<IndexOrderBy>,
    /// `aConstraintUsage[]` (outputs).
    pub a_constraint_usage: Vec<IndexConstraintUsage>,
    /// `idxNum`.
    pub idx_num: i32,
    /// `idxStr`.
    pub idx_str: Option<String>,
    /// `orderByConsumed`.
    pub order_by_consumed: bool,
    /// `estimatedCost`.
    pub estimated_cost: f64,
    /// `estimatedRows`.
    pub estimated_rows: i64,
    /// `idxFlags` (`SQLITE_INDEX_SCAN_*`).
    pub idx_flags: i32,
    /// `colUsed`.
    pub col_used: u64,
    /// `HiddenIndexInfo.eDistinct` (`sqlite3_vtab_distinct`).
    pub e_distinct: i32,
    /// `HiddenIndexInfo.mIn`: constraints that are `IN (...)` operators.
    pub m_in: u32,
    /// `HiddenIndexInfo.mHandleIn`: IN constraints handled by the module
    /// (`sqlite3_vtab_in`).
    pub m_handle_in: u32,
}

/// `xBestIndex` result: `SQLITE_OK`.
pub const BEST_INDEX_OK: bool = true;
/// `xBestIndex` result: `SQLITE_CONSTRAINT` (the plan is unusable).
pub const BEST_INDEX_CONSTRAINT: bool = false;

/// One connected virtual table (`sqlite3_vtab` with its `sqlite3_module`).
///
/// The methods are the module's; the cursor ones are on [`VtabCursor`].
/// `best_index` returns `Ok(true)` for `SQLITE_OK`, `Ok(false)` for
/// `SQLITE_CONSTRAINT` and an error (with the module's `zErrMsg`)
/// otherwise.
pub trait VtabModule: core::fmt::Debug {
    /// `xBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool>;
    /// `xOpen`.
    fn open(&self) -> Result<Box<dyn VtabCursor>>;
}

/// An open cursor (`sqlite3_vtab_cursor`). `env` is the running program's
/// environment (the connection the module may query: `pragma_*`).
pub trait VtabCursor {
    /// `xFilter`: start a scan with plan `idx_num` / `idx_str` and the
    /// constraint values `argv`.
    fn filter(
        &mut self,
        env: &mut VdbeEnv<'_>,
        idx_num: i32,
        idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()>;
    /// `xNext`.
    fn next(&mut self, env: &mut VdbeEnv<'_>) -> Result<()>;
    /// `xEof`.
    fn eof(&self) -> bool;
    /// `xColumn`: column `i` of the current row into `out` (which arrives
    /// NULL).
    fn column(&mut self, i: i32, out: &mut Mem) -> Result<()>;
    /// `xRowid`.
    fn rowid(&mut self) -> Result<i64>;
}

/// `struct VTable` (`pTab->u.vtab.p`): a connected instance of a module.
#[derive(Debug)]
pub struct VTable {
    /// `pMod->zName`: the module name.
    pub z_mod_name: String,
    /// `pVtab` (+ `pVtab->pModule`).
    pub module: Box<dyn VtabModule>,
    /// `bAllSchemas`: the module reads every schema (`sqlite_dbpage`).
    pub b_all_schemas: bool,
}

/// What a module's `xConnect` produces: the declared schema
/// (`sqlite3_declare_vtab`) and the instance.
pub struct VtabConnect {
    /// The `CREATE TABLE x(...)` text given to `sqlite3_declare_vtab`.
    pub decl: String,
    /// The connected instance.
    pub module: Box<dyn VtabModule>,
    /// `sqlite3VtabUsesAllSchemas`.
    pub b_all_schemas: bool,
}

/// `sqlite3_declare_vtab` + the hidden-column scan of `vtabCallConstructor`:
/// the columns of the virtual table `z_name` from the module's declaration.
/// Column affinities come from the full declared type (`HIDDEN` included),
/// which is then stripped of the `hidden` word.
pub fn declare_vtab(z_name: &str, decl: &str) -> Result<Table> {
    let stmt = crate::sql::parse_one(decl)?;
    let ast::Statement::CreateTable(ct) = stmt else {
        return Err(Error::Error(format!("vtable constructor failed: {z_name}")));
    };
    let Some(new) = crate::vm::schema::start_table(&ct, 0) else {
        return Err(Error::Error(format!("vtable constructor failed: {z_name}")));
    };
    let mut tab = new;
    tab.name = z_name.to_string();
    tab.tnum = 0;
    tab.i_pkey = -1;
    tab.tab_flags &= TF_WITHOUT_ROWID | TF_NO_VISIBLE_ROWID;
    if tab.tab_flags & TF_WITHOUT_ROWID == 0 {
        tab.p_index.clear();
    }
    tab.checks.clear();
    tab.check_names.clear();
    tab.n_row_log_est = 0;
    let mut ooo_hidden = 0;
    for col in &mut tab.a_col {
        let Some(ty) = col.z_type.clone() else {
            tab.tab_flags |= ooo_hidden;
            continue;
        };
        let b = ty.as_bytes();
        let n = b.len();
        let mut i = 0;
        while i < n {
            if b.len() >= i + 6
                && b[i..i + 6].eq_ignore_ascii_case(b"hidden")
                && (i == 0 || b[i - 1] == b' ')
                && (i + 6 == n || b[i + 6] == b' ')
            {
                break;
            }
            i += 1;
        }
        if i < n {
            let n_del = 6 + usize::from(i + 6 < n);
            let mut z: Vec<u8> = b[..i].to_vec();
            z.extend_from_slice(&b[(i + n_del).min(n)..]);
            if i == z.len() && i > 0 {
                z.pop();
            }
            col.z_type = Some(String::from_utf8_lossy(&z).into_owned());
            col.col_flags |= COLFLAG_HIDDEN;
            tab.tab_flags |= TF_HAS_HIDDEN;
            ooo_hidden = TF_OOO_HIDDEN;
        } else {
            tab.tab_flags |= ooo_hidden;
        }
    }
    Ok(tab)
}

/// `sqlite3VtabEponymousTableInit`: the table of the eponymous virtual table
/// `z_name` (a built-in module or a `pragma_*` function), or `None` when no
/// such module exists.
pub fn sqlite3_vtab_eponymous_table(z_name: &str) -> Result<Option<Rc<Table>>> {
    let Some(c) = crate::vtab::vm_modules::connect_eponymous(z_name) else {
        return Ok(None);
    };
    let mut tab = declare_vtab(z_name, &c.decl)?;
    tab.tab_flags |= TF_EPONYMOUS;
    tab.i_db = 0;
    tab.vtab = Some(Rc::new(VTable {
        z_mod_name: z_name.to_ascii_lowercase(),
        module: c.module,
        b_all_schemas: c.b_all_schemas,
    }));
    Ok(Some(Rc::new(tab)))
}

/// The eponymous-virtual-table branch of `sqlite3LocateTable` for one FROM
/// term (`FROM json_each(x)`, `FROM pragma_table_info`): `Some(item)` when
/// `t` names a built-in eponymous module and no table or view of that name
/// shadows it. The function arguments are attached later, in source order,
/// by [`src_item_func_args`].
pub fn src_item_vtab(p: &mut Parse, t: &ast::TableRef) -> Result<Option<SrcItem>> {
    if t.subquery.is_some() {
        return Ok(None);
    }
    // An eponymous table lives in the main schema.
    if t.schema
        .as_deref()
        .is_some_and(|s| !s.eq_ignore_ascii_case("main"))
    {
        return Ok(None);
    }
    match super::build::sqlite3_locate_db(p, t.schema.as_deref(), &t.name) {
        Ok(super::build::Located::Missing(_)) => {}
        _ => return Ok(None),
    }
    let Some(tab) = sqlite3_vtab_eponymous_table(&t.name)? else {
        return Ok(None);
    };
    if t.index_hint.is_some() {
        return Err(Error::Unsupported("vm: index hint on a virtual table"));
    }
    if let Some(args) = &t.tvf_args
        && args.iter().any(tvf_arg_unsupported)
    {
        return Err(Error::Unsupported(
            "vm: subquery in table-valued function arguments",
        ));
    }
    Ok(Some(SrcItem {
        z_name: t.name.clone(),
        z_alias: t.alias.clone(),
        z_database: t.schema.clone(),
        p_tab: Some(tab),
        i_cursor: -1,
        // The arguments are converted by src_item_func_args.
        func_args: t.tvf_args.as_ref().map(|_| ExprList::default()),
        ..SrcItem::default()
    }))
}

/// Whether a table-valued-function argument has a shape the port does not
/// carry through the FROM-clause walkers (subqueries, aggregate and window
/// functions).
fn tvf_arg_unsupported(e: &ast::Expr) -> bool {
    let mut bad = false;
    crate::sql::ast::walk_shallow(e, &mut |x| match x {
        ast::Expr::Subquery(_) | ast::Expr::Exists { .. } | ast::Expr::InSelect { .. } => {
            bad = true;
        }
        ast::Expr::Function {
            over,
            filter,
            order_by,
            ..
        } if over.is_some() || filter.is_some() || !order_by.is_empty() => bad = true,
        _ => {}
    });
    bad
}

/// `sqlite3SrcListFuncArgs`: convert the table-valued-function arguments of
/// FROM term `item` (parsed as `t`), in source order.
pub fn src_item_func_args(p: &mut Parse, t: &ast::TableRef, item: &mut SrcItem) -> Result<()> {
    if item.func_args.is_none() {
        return Ok(());
    }
    let mut l = ExprList::default();
    for a in t.tvf_args.as_deref().unwrap_or(&[]) {
        l.append(expr_from_ast(a, &mut p.vars)?);
    }
    item.func_args = Some(l);
    Ok(())
}

/// `sqlite3WhereTabFuncArgs`: each table-valued-function argument becomes a
/// `hidden_column = +arg` WHERE term.
pub fn sqlite3_where_tab_func_args(
    p: &mut Parse,
    item: &SrcItem,
    wc: &mut crate::vm::planner::WhereClause,
    n_uid: &mut u32,
) -> Result<()> {
    let Some(args) = item.func_args.clone() else {
        return Ok(());
    };
    let tab = item.p_tab.clone().expect("table");
    if !tab.is_virtual() {
        let msg = format!("'{}' is not a function", item.z_name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    let mut k = 0usize;
    for (j, arg) in args.a.iter().enumerate() {
        while k < tab.a_col.len() && tab.a_col[k].col_flags & COLFLAG_HIDDEN == 0 {
            k += 1;
        }
        if k >= tab.a_col.len() {
            let msg = format!("too many arguments on {}() - max {j}", tab.name);
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
        let mut col = Expr::leaf(TK_COLUMN);
        col.i_table = item.i_cursor;
        col.i_column = k as i16;
        col.y_tab = Some(Rc::clone(&tab));
        col.aff_expr = tab.a_col[k].affinity;
        k += 1;
        let rhs = Expr::pexpr(TK_UPLUS, Some(arg.p_expr.clone()), None);
        let mut term = Expr::pexpr(TK_EQ, Some(col), Some(rhs));
        let join_type = if item.jointype & (JT_LEFT | JT_RIGHT) != 0 {
            EP_OuterON
        } else {
            EP_InnerON
        };
        super::from::sqlite3_set_join_expr(&mut term, item.i_cursor, join_type);
        crate::vm::planner::whereexpr::where_clause_insert(wc, n_uid, term, 0x0001);
    }
    Ok(())
}

/// `whereAddLimitExpr`.
fn where_add_limit_expr(
    p: &mut Parse,
    wc: &mut crate::vm::planner::WhereClause,
    n_uid: &mut u32,
    i_reg: i32,
    e: &Expr,
    i_csr: i32,
    e_match_op: u8,
) {
    let val = match super::select::expr_is_integer(e, false) {
        Some(v) if v >= 0 => Expr::int(v),
        _ => {
            let mut r = Expr::leaf(TK_REGISTER);
            r.i_table = i_reg;
            r
        }
    };
    let _ = p;
    let new = Expr::pexpr(TK_MATCH, None, Some(val));
    let idx = crate::vm::planner::whereexpr::where_clause_insert(
        wc,
        n_uid,
        new,
        crate::vm::planner::TERM_DYNAMIC | crate::vm::planner::TERM_VIRTUAL,
    );
    let t = &mut wc.a[idx];
    t.left_cursor = i_csr;
    t.e_operator = crate::vm::planner::WO_AUX;
    t.e_match_op = e_match_op;
}

/// `TK_MATCH`.
pub const TK_MATCH: u8 = 47;

/// `sqlite3WhereAddLimit`: pass the LIMIT / OFFSET of a single-virtual-table
/// SELECT to `xBestIndex` as `WO_AUX` terms. `src` is the SELECT's FROM
/// clause (`p->pSrc`).
pub fn sqlite3_where_add_limit(
    p: &mut Parse,
    wc: &mut crate::vm::planner::WhereClause,
    n_uid: &mut u32,
    sel: &Select,
    src: &SrcList,
) {
    use crate::vm::planner::{KEYINFO_ORDER_BIGNULL, TERM_CODED};
    let Some((l, o)) = &sel.p_limit else { return };
    let (i_limit, i_offset) = (sel.i_limit, sel.i_offset);
    let order_by = sel.p_order_by.as_ref();
    if sel.p_group_by.is_some()
        || sel.sel_flags & (SF_Distinct | SF_Aggregate) != 0
        || src.a.len() != 1
        || !src.a[0].p_tab.as_ref().is_some_and(|t| t.is_virtual())
    {
        return;
    }
    let i_csr = src.a[0].i_cursor;
    for ii in 0..wc.a.len() {
        let t = &wc.a[ii];
        if t.wt_flags & TERM_CODED != 0 {
            continue;
        }
        if t.n_child != 0 {
            continue;
        }
        if t.left_cursor == i_csr && t.prereq_right == 0 {
            continue;
        }
        if t.i_parent >= 0 {
            let parent = &wc.a[t.i_parent as usize];
            if parent.left_cursor == i_csr && parent.prereq_right == 0 && parent.n_child == 1 {
                continue;
            }
        }
        return;
    }
    if let Some(ob) = order_by {
        for it in &ob.a {
            let e = &it.p_expr;
            if e.op != TK_COLUMN || e.i_table != i_csr {
                return;
            }
            if it.sort_flags & KEYINFO_ORDER_BIGNULL != 0 {
                return;
            }
        }
    }
    let compound = sel.sel_flags & super::select::SF_Compound != 0;
    if i_offset != 0
        && !compound
        && let Some(o) = o
    {
        where_add_limit_expr(
            p,
            wc,
            n_uid,
            i_offset,
            o,
            i_csr,
            SQLITE_INDEX_CONSTRAINT_OFFSET,
        );
    }
    if i_offset == 0 || !compound {
        where_add_limit_expr(
            p,
            wc,
            n_uid,
            i_limit,
            l,
            i_csr,
            SQLITE_INDEX_CONSTRAINT_LIMIT,
        );
    }
}
