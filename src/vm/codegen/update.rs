//! UPDATE code generation (update.c): `sqlite3Update` — the one-pass
//! WHERE loop (single and multi-row), the two-pass loop over an ephemeral
//! table of rowids or PRIMARY KEYs (WITHOUT ROWID), rowid and PRIMARY KEY
//! changes, `UPDATE OR <conflict>` including REPLACE, generated columns,
//! CHECK/STRICT/NOT NULL constraints, partial and expression indexes,
//! RETURNING, and the `DO UPDATE` of an UPSERT (`pUpsert`). The oracle is
//! built with `SQLITE_ENABLE_PREUPDATE_HOOK`, so the old row is "deleted"
//! with an `OP_Delete … OPFLAG_ISNOOP` before the new record is inserted
//! (a real delete when the key changes).
//!
//! The oracle has no `SQLITE_ENABLE_UPDATE_DELETE_LIMIT`, so `UPDATE …
//! ORDER BY/LIMIT` is a syntax error there; the VM declines it.
//!
//! `UPDATE … FROM` runs `updateFromSelect`: the joined rows (the target's
//! rowid or PRIMARY KEY plus every SET value) are written to an ephemeral
//! table by `sqlite3Select` (`SRT_Upfrom`), then the update loop walks it.
//! `SET (a, b) = (SELECT …)` is `sqlite3ExprListAppendVector`: one
//! `TK_SELECT_COLUMN` per column over the shared subquery.
//!
//! A FROM clause with joins is one `SF_NestedFrom` subquery (flattened
//! into the UPDATE's FROM query).
//!
//! Not ported yet (`Unsupported`): views (INSTEAD OF), and a row-value
//! subquery with a FROM clause.

use super::Parse;
use super::build::*;
use super::delete::{XN_EXPR, index_self_expr, sqlite3_generate_row_index_delete};
use super::expr::*;
use super::generated::{sqlite3_column_gen_expr, sqlite3_compute_generated_columns};
use super::insert::*;
use super::is_rowid_name;
use super::resolve::{NC_IdxExpr, NC_PartIdx, NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use super::upsert::{Upsert, upsert_rewrite_excluded};
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::*;
use crate::vm::schema::*;
use crate::vm::vdbe::*;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// The `OE_*` code of a written `OR <conflict>` clause.
fn on_conflict_code(oc: ast::OnConflict) -> u8 {
    match oc {
        ast::OnConflict::Abort => OE_ABORT,
        ast::OnConflict::Fail => OE_FAIL,
        ast::OnConflict::Rollback => OE_ROLLBACK,
        ast::OnConflict::Ignore => OE_IGNORE,
        ast::OnConflict::Replace => OE_REPLACE,
    }
}

/// The table shapes UPDATE handles.
fn check_update_table(p: &Parse, tab: &Table) -> Result<()> {
    super::build::sqlite3_is_read_only(p, tab)
}

/// `sqlite3ExprReferencesUpdatedColumn`: whether `e` reads a column being
/// updated (`a_x_ref[col] >= 0`), or the rowid when `chng_rowid`.
pub fn sqlite3_expr_references_updated_column(e: &Expr, a_x_ref: &[i32], chng_rowid: bool) -> bool {
    // checkConstraintExprNode: eCode |= CKCNSTRNT_COLUMN / CKCNSTRNT_ROWID.
    fn walk(e: &Expr, a_x_ref: &[i32], code: &mut u8) {
        if e.op == TK_COLUMN {
            if e.i_column >= 0 {
                if a_x_ref[e.i_column as usize] >= 0 {
                    *code |= 1;
                }
            } else {
                *code |= 2;
            }
        }
        if let Some(l) = &e.p_left {
            walk(l, a_x_ref, code);
        }
        if let Some(r) = &e.p_right {
            walk(r, a_x_ref, code);
        }
        if let Some(list) = &e.x_list {
            for it in &list.a {
                walk(&it.p_expr, a_x_ref, code);
            }
        }
    }
    let mut code = 0;
    walk(e, a_x_ref, &mut code);
    code & 1 != 0 || (chng_rowid && code & 2 != 0)
}

/// `indexColumnIsBeingUpdated`.
fn index_column_is_being_updated(
    p: &mut Parse,
    tab: &Table,
    idx: &Index,
    i_col: usize,
    a_x_ref: &[i32],
    chng_rowid: bool,
) -> Result<bool> {
    let i_idx_col = idx.ai_column[i_col];
    if i_idx_col >= 0 {
        return Ok(a_x_ref[i_idx_col as usize] >= 0);
    }
    debug_assert_eq!(i_idx_col, XN_EXPR);
    // The schema gives every XN_EXPR column its expression.
    let Some(Some(ae)) = idx.a_col_expr.get(i_col) else {
        return Err(super::internal_error("expression index without expression"));
    };
    let e = index_self_expr(p, tab, ae, -1, NC_IdxExpr)?;
    Ok(sqlite3_expr_references_updated_column(
        &e, a_x_ref, chng_rowid,
    ))
}

/// `indexWhereClauseMightChange`.
fn index_where_clause_might_change(
    p: &mut Parse,
    tab: &Table,
    idx: &Index,
    a_x_ref: &[i32],
    chng_rowid: bool,
) -> Result<bool> {
    let Some(w) = &idx.p_part_idx_where else {
        return Ok(false);
    };
    let e = index_self_expr(p, tab, w, -1, NC_PartIdx)?;
    Ok(sqlite3_expr_references_updated_column(
        &e, a_x_ref, chng_rowid,
    ))
}

/// `TK_ROW` (parse.h): the rowid of the first FROM term (resolve.c turns
/// it into a `TK_COLUMN`); only built by the code generators.
pub const TK_ROW: u8 = 76;

/// UPDATE state of a [`Parse`]: the subqueries of `SET (a, b) = (SELECT …)`
/// row assignments.
#[derive(Debug, Default)]
pub struct UpdateParse {
    /// By `Expr::i_row_vector - 1`: the resolved `TK_SELECT` all the
    /// `TK_SELECT_COLUMN` nodes of one row assignment read (C shares it as
    /// their `pLeft`), and the first register of its result once coded
    /// (`pLeft->iTable`, 0 = not coded yet).
    pub row_vectors: Vec<(Option<Expr>, i32)>,
}

/// `sqlite3ExprListAppendVector` with a `TK_SELECT` right-hand side: append
/// one `TK_SELECT_COLUMN` per column of `cols`; the first owns the
/// subquery (its `pLeft`; the others find it through `i_row_vector`).
pub(super) fn expr_list_append_vector(
    p: &mut Parse,
    changes: &mut Vec<(String, Expr)>,
    cols: &[String],
    sel: &ast::Select,
) -> Result<()> {
    let sub = expr_subquery_from_ast(&mut p.vars, sel)?;
    p.upd.row_vectors.push((None, 0));
    let id = p.upd.row_vectors.len() as u32;
    let mut sub = Some(sub);
    for (i, c) in cols.iter().enumerate() {
        // sqlite3ExprForVectorField
        let mut e = Expr::pexpr(TK_SELECT_COLUMN, None, None);
        e.i_table = cols.len() as i32;
        e.i_column = i as i16;
        e.i_row_vector = id;
        if let Some(s) = sub.take() {
            e.p_left = Some(alloc::boxed::Box::new(s));
        }
        changes.push((c.clone(), e));
    }
    Ok(())
}

/// The `TK_SELECT_COLUMN` case of `sqlite3ExprCodeTarget`: code the shared
/// subquery the first time (`pLeft->iTable`), then the column's register.
pub fn code_select_column(p: &mut Parse, e: &Expr) -> Result<i32> {
    // Every TK_SELECT_COLUMN of an UPDATE names one of its row vectors,
    // whose subquery is put back after each use.
    let Some(k) = (e.i_row_vector as usize).checked_sub(1) else {
        return Err(super::internal_error("vector subquery column"));
    };
    let Some((Some(sel), reg)) = p.upd.row_vectors.get_mut(k).map(|v| (v.0.take(), v.1)) else {
        return Err(super::internal_error("vector subquery column"));
    };
    let r = if reg == 0 {
        super::subquery::sqlite3_code_subselect(p, &sel)
    } else {
        Ok(reg)
    };
    let n = super::expr::sqlite3_expr_vector_size(&sel);
    p.upd.row_vectors[k] = (Some(sel), *r.as_ref().unwrap_or(&0));
    let reg = r?;
    if e.i_table != n {
        let msg = format!("{} columns assigned {} values", e.i_table, n);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(reg + e.i_column as i32)
}

/// `sqlite3Update` for an UPDATE statement: build the arguments (the
/// `cmd ::= with UPDATE …` parse action) and run [`sqlite3_update_impl`].
pub fn sqlite3_update(p: &mut Parse, s: &ast::Update) -> Result<()> {
    if s.row_assignment_at.len() != s.row_assignments.len() {
        // The parser records the position of every row assignment.
        return Err(super::internal_error("UPDATE SET list order"));
    }
    if !s.order_by.is_empty() || s.limit.is_some() || s.offset.is_some() {
        // A syntax error (no SQLITE_ENABLE_UPDATE_DELETE_LIMIT): the parser
        // rejects it, in a trigger body too.
        return Err(super::internal_error("UPDATE … ORDER BY/LIMIT"));
    }
    let on_error = if s.on_conflict_explicit {
        on_conflict_code(s.on_conflict)
    } else {
        OE_DEFAULT
    };
    // The parse actions (VALUES co-routines are coded into the statement's
    // program as the parser meets them).
    let (changes, from_src, p_where) =
        super::select::sqlite3_run_parser(p, |p| update_parse_actions(p, s))?;
    // `sqlite3SrcListLookup` assigns no cursor (DDL area: a nested parse
    // starts with cursors already in use).
    let n_tab0 = p.n_tab;
    let mut src = match super::vtab::sqlite3_src_list_vtab(
        p,
        &s.table,
        s.schema.as_deref(),
        s.alias.as_deref(),
        s.index_hint.as_ref(),
    )? {
        Some(src) => {
            if !s.returning.is_empty() {
                super::vtab::returning_on_vtab_error(p, &src, "UPDATE")?;
            }
            src
        }
        None => sqlite3_src_list_single(
            p,
            &s.table,
            s.schema.as_deref(),
            s.alias.as_deref(),
            s.index_hint.as_ref(),
        )?,
    };
    p.n_tab = n_tab0;
    if let Some(f) = from_src {
        // sqlite3SrcListAppendList
        src.a[0].not_cte = true;
        src.a[0].jointype |= JT_LTORJ & f.a[0].jointype;
        src.a.extend(f.a);
    }
    sqlite3_update_impl(p, src, changes, p_where, on_error, None)
}

/// The SET list, FROM terms and WHERE clause of an UPDATE, as the parse
/// actions build them (`with`, `setlist`, `from`, `where_opt_ret`).
#[allow(clippy::type_complexity)]
fn update_parse_actions(
    p: &mut Parse,
    s: &ast::Update,
) -> Result<(Vec<(String, Expr)>, Option<SrcList>, Option<Expr>)> {
    // Subqueries area: `cmd ::= with UPDATE …` pushes the WITH clause for
    // the whole statement (`sqlite3WithPush(pParse, C, 1)`).
    if let Some(w) = super::cte::with_from_ast(p, &s.ctes)? {
        p.sq.with_stack.push(w);
    }
    if !s.returning.is_empty() {
        super::returning::sqlite3_add_returning(p, &s.returning)?;
    }
    // The SET list in source order (setlist), the row assignments at their
    // place.
    let mut changes: Vec<(String, Expr)> = Vec::new();
    let mut ri = 0;
    for (i, (name, e)) in s.assignments.iter().enumerate() {
        while ri < s.row_assignments.len() && s.row_assignment_at[ri] == i {
            let (cols, sel) = &s.row_assignments[ri];
            expr_list_append_vector(p, &mut changes, cols, sel)?;
            ri += 1;
        }
        changes.push((name.clone(), expr_from_ast(e, &mut p.vars)?));
    }
    while ri < s.row_assignments.len() {
        let (cols, sel) = &s.row_assignments[ri];
        expr_list_append_vector(p, &mut changes, cols, sel)?;
        ri += 1;
    }
    // from(F): the FROM terms (cursors are assigned by selectExpander).
    let from_src = match &s.from {
        Some(f) => {
            let n_tab = p.n_tab;
            let mut l = super::from::sqlite3_src_list_from_ast(p, f)?;
            p.n_tab = n_tab;
            super::from::sqlite3_from_on_clauses(p, f, &mut l)?;
            Some(l)
        }
        None => None,
    };
    let p_where = match &s.where_clause {
        Some(w) => Some(expr_from_ast(w, &mut p.vars)?),
        None => None,
    };
    // `pFromClause->nSrc>1`: the FROM terms become one SF_NestedFrom
    // subquery (`SELECT * FROM <terms>`), a FROM term without an alias.
    let from_src = from_src.map(|f| {
        if f.a.len() <= 1 {
            return f;
        }
        let mut sub = Select {
            op: TK_SELECT,
            p_src: f,
            sel_flags: SF_NestedFrom,
            ..Select::default()
        };
        sub.p_e_list.append(Expr::leaf(TK_ASTERISK));
        sub.sel_id = super::subquery::next_sel_id(p);
        let mut l = SrcList::default();
        l.a.push(SrcItem {
            p_select: Some(alloc::boxed::Box::new(sub)),
            i_cursor: -1,
            ..SrcItem::default()
        });
        l
    });
    Ok((changes, from_src, p_where))
}

/// `exprRowColumn`: a `TK_ROW` reading column `i_col` of the first FROM
/// term (-1 = the rowid).
pub(super) fn expr_row_column(i_col: i32) -> Expr {
    let mut e = Expr::pexpr(TK_ROW, None, None);
    e.i_column = (i_col + 1) as i16;
    e
}

/// `sameSrcAlias`: whether the target `p0` (table + alias) appears again in
/// `src` (or in an SF_NestedFrom subquery of it).
fn same_src_alias(p0: &SrcItem, src: &SrcList) -> bool {
    same_src_alias_items(p0, &src.a[1..])
}

/// [`same_src_alias`] over the FROM terms `items` (`p0` excluded).
fn same_src_alias_items(p0: &SrcItem, items: &[SrcItem]) -> bool {
    let Some(t0) = p0.p_tab.as_ref() else {
        return false;
    };
    let a0 = p0.z_alias.as_deref();
    items.iter().any(|p1| {
        if let Some(s) = p1.p_select.as_deref()
            && s.sel_flags & SF_NestedFrom != 0
            && same_src_alias_items(p0, &s.p_src.a)
        {
            return true;
        }
        let same_tab = p1.p_tab.as_ref().is_some_and(|t1| {
            Rc::ptr_eq(t0, t1) || (p1.p_select.is_none() && t0.name.eq_ignore_ascii_case(&t1.name))
        });
        let same_alias = match (a0, p1.z_alias.as_deref()) {
            (None, None) => true,
            (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
            _ => false,
        };
        same_tab && same_alias
    })
}

/// `updateFromSelect`: code `SELECT <rowid or PRIMARY KEY>, <SET values>
/// FROM <target, FROM terms> WHERE <where>` into the ephemeral table
/// `i_eph` (`SRT_Upfrom`).
pub(super) fn update_from_select(
    p: &mut Parse,
    i_eph: i32,
    pk: Option<&Index>,
    changes: &[(String, Expr)],
    src: &SrcList,
    p_where: Option<&Expr>,
) -> Result<()> {
    let mut p_src = src.clone();
    let view_cols = src.a[0]
        .p_tab
        .as_ref()
        .filter(|t| super::build::is_view(t))
        .map(|t| t.n_col());
    p_src.a[0].i_cursor = -1;
    // (sqlite3LocateTableItem finds a virtual table again: the port's
    // FROM-term lookup of a table-shaped item does not model one, so it is
    // kept.)
    if !src.a[0].p_tab.as_ref().is_some_and(|t| t.is_virtual()) {
        p_src.a[0].p_tab = None;
    }
    let mut list = ExprList::default();
    let mut e_dest = super::select::SRT_Upfrom;
    match (pk, view_cols) {
        (Some(k), _) => {
            for &c in k.ai_column.iter().take(k.n_key_col as usize) {
                list.append(expr_row_column(c as i32));
            }
        }
        // A view: every column, into records with automatic keys.
        (None, Some(n)) => {
            for i in 0..n {
                list.append(expr_row_column(i));
            }
            e_dest = super::select::SRT_Table;
        }
        (None, None) => list.append(Expr::pexpr(TK_ROW, None, None)),
    }
    // A virtual table: records with automatic keys.
    if src.a[0].p_tab.as_ref().is_some_and(|t| t.is_virtual()) {
        e_dest = super::select::SRT_Table;
    }
    for (_, e) in changes {
        list.append(e.clone());
    }
    let mut sel = Select {
        op: TK_SELECT,
        p_e_list: list,
        p_src,
        p_where: p_where.cloned(),
        sel_flags: SF_UFSrcCheck | SF_IncludeHidden | SF_UpdateFrom | SF_OrderByReqd,
        ..Select::default()
    };
    sel.sel_id = super::subquery::next_sel_id(p);
    // The row-value subqueries (moved to `p.upd.row_vectors`) are resolved
    // by the FROM query, through the first column of each assignment.
    let mut seen: Vec<u32> = Vec::new();
    for it in &mut sel.p_e_list.a {
        let e = &mut it.p_expr;
        if e.op == TK_SELECT_COLUMN && e.i_row_vector != 0 && !seen.contains(&e.i_row_vector) {
            seen.push(e.i_row_vector);
            let k = e.i_row_vector as usize - 1;
            e.p_left = p.upd.row_vectors[k].0.clone().map(alloc::boxed::Box::new);
            // exprDup copies the subquery the first column owns (its
            // `pRight`), which the expander and resolver walk too.
            e.p_right = e.p_left.clone();
        }
    }
    if !super::auth::auth_select_before_prep(p)? {
        return Ok(());
    }
    super::select::sqlite3_select_prep_tree(p, &mut sel)?;
    share_row_vector_subqueries(p, &mut sel.p_e_list);
    // sqlite3Select: the SF_UFSrcCheck check, after sqlite3SelectPrep.
    if same_src_alias(&sel.p_src.a[0], &sel.p_src) {
        let p0 = &sel.p_src.a[0];
        let name = match &p0.z_alias {
            Some(a) => a.clone(),
            None => p0
                .p_tab
                .as_ref()
                .map(|t| t.name.clone())
                .unwrap_or_default(),
        };
        let msg = format!("target object/alias may not appear in FROM clause: {name}");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    sel.sel_flags &= !SF_UFSrcCheck;
    let mut dest = super::select::sqlite3_select_dest_init(e_dest, i_eph);
    dest.i_sd_parm2 = pk.map_or(-1, |k| k.n_key_col as i32);
    super::select::sqlite3_select(p, &mut sel, &mut dest)
}

/// The `SET (a, b) = (SELECT …)` columns copied into the FROM query
/// (`sqlite3ExprDup` keeps the shared `pLeft` of a `TK_SELECT_COLUMN`):
/// once the subquery is resolved (through the column that owns it), every
/// column of the assignment gets a copy, sharing its coding through a
/// `TK_SELECT_COLUMN` key (subqueries area).
fn share_row_vector_subqueries(p: &mut Parse, list: &mut ExprList) {
    let mut shared: Vec<(u32, Expr, u32)> = Vec::new();
    for it in &mut list.a {
        let e = &mut it.p_expr;
        if e.op == TK_SELECT_COLUMN
            && e.i_row_vector != 0
            && let Some(l) = e.p_left.take()
        {
            e.p_right = None;
            p.sq.n_select_col_key += 1;
            shared.push((e.i_row_vector, *l, p.sq.n_select_col_key));
        }
    }
    for it in &mut list.a {
        let e = &mut it.p_expr;
        if e.op == TK_SELECT_COLUMN
            && e.i_row_vector != 0
            && let Some((_, sub, key)) = shared.iter().find(|s| s.0 == e.i_row_vector)
        {
            e.p_left = Some(alloc::boxed::Box::new(sub.clone()));
            e.sel_col_key = *key;
            e.i_row_vector = 0;
        }
    }
}

/// `SF_IncludeHidden`: include hidden columns in `*` expansions.
pub(crate) const SF_IncludeHidden: u32 = 0x0020000;
/// `SF_UFSrcCheck`: check the FROM clause as required by UPDATE … FROM.
const SF_UFSrcCheck: u32 = 0x0800000;

/// `sqlite3Update` (update.c). `p_upsert` is the ON CONFLICT clause whose
/// `DO UPDATE` is being coded (`sqlite3UpsertDoUpdate`): the cursors are
/// already open and positioned on the conflicting row.
pub fn sqlite3_update_impl(
    p: &mut Parse,
    mut src: SrcList,
    mut changes: Vec<(String, Expr)>,
    mut p_where: Option<Expr>,
    on_error: u8,
    p_upsert: Option<&Upsert>,
) -> Result<()> {
    // `if( pParse->nErr ) goto update_cleanup;`: an error recorded while
    // coding goes on (a BEFORE trigger's program, before an upsert's DO
    // UPDATE) stands; nothing more is resolved.
    if p.z_err_msg.is_some() {
        return Ok(());
    }
    let tab0 = src.a[0].p_tab.clone().expect("table");
    // `nChangeFrom`: with a FROM clause, the number of SET expressions
    // (they are resolved and computed by the FROM query).
    let n_change_from = if src.a.len() > 1 {
        changes.len() as i32
    } else {
        0
    };
    p.v.b_is_reader = false;
    // Triggers/FK area: sqlite3TriggersExist (the RETURNING trigger
    // included, also for an UPSERT's DO UPDATE). `change_names` is the
    // pChanges column list checkColumnOverlap compares.
    let change_names: Vec<String> = changes.iter().map(|c| c.0.clone()).collect();
    let (p_trigger, tmask) = super::trigger::sqlite3_triggers_exist(
        p,
        &tab0,
        super::trigger::TK_UPDATE,
        Some(&change_names),
    );
    // A view: sqlite3ViewGetColumnNames, then sqlite3IsReadOnly.
    super::build::sqlite3_view_get_column_names(p, &mut src)?;
    let tab = src.a[0].p_tab.clone().expect("table");
    let is_view = super::build::is_view(&tab);
    super::build::sqlite3_is_read_only_view(p, &tab, p_trigger.as_ref())?;
    let is_virtual = tab.is_virtual();
    if is_virtual {
        if p_upsert.is_some() {
            // sqlite3Insert rejects an UPSERT on a virtual table (`UPSERT
            // not implemented for virtual table`) before any DO UPDATE is
            // coded.
            return Err(super::internal_error("UPSERT on a virtual table"));
        }
        super::vtab::sqlite3_vtab_is_read_only(p, &tab)?;
    } else if p.nested == 0 {
        // A nested parse (DDL area) writes the schema tables.
        check_update_table(p, &tab)?;
    }

    // Allocate cursors for the table and for all indices.
    let i_base_cur = p.n_tab;
    let mut i_data_cur = i_base_cur;
    p.n_tab += 1;
    let mut i_idx_cur = i_data_cur + 1;
    let pk: Option<Rc<Index>> = if tab.has_rowid() {
        None
    } else {
        tab.pk_index().cloned()
    };
    let n_idx = tab.p_index.len();
    for idx in &tab.p_index {
        if pk.as_ref().is_some_and(|k| Rc::ptr_eq(k, idx)) {
            i_data_cur = p.n_tab;
        }
        p.n_tab += 1;
    }
    if let Some(u) = p_upsert {
        i_data_cur = u.i_data_cur;
        i_idx_cur = u.i_idx_cur;
        p.n_tab = i_base_cur;
    }
    src.a[0].i_cursor = i_data_cur;

    let n_col = tab.n_col() as usize;
    let mut a_x_ref: Vec<i32> = vec![-1; n_col];
    let mut a_to_open = vec![true; n_idx + 1];

    // Resolve the SET expressions; find the column each one changes.
    let excluded_ok = p_upsert.is_some()
        && !src.a[0]
            .z_alias
            .as_deref()
            .unwrap_or(&src.a[0].z_name)
            .eq_ignore_ascii_case("excluded");
    let mut chng_rowid = false;
    let mut chng_pk = false;
    let mut i_rowid_expr: Option<usize> = None;
    for (i, (name, e)) in changes.iter_mut().enumerate() {
        if excluded_ok {
            let u = p_upsert.expect("upsert");
            upsert_rewrite_excluded(e, &tab, u.reg_data);
        }
        if n_change_from == 0 {
            let mut nc = NameContext {
                p_src_list: Some(&mut src),
                nc_flags: 0,
            };
            sqlite3_resolve_expr_names(p, &mut nc, e)?;
        }
        let j_col = tab.column_index(name);
        match j_col {
            Some(j) => {
                let col = &tab.a_col[j];
                if j as i16 == tab.i_pkey {
                    chng_rowid = true;
                    i_rowid_expr = Some(i);
                } else if pk.is_some() && col.col_flags & COLFLAG_PRIMKEY != 0 {
                    chng_pk = true;
                } else if col.col_flags & COLFLAG_GENERATED != 0 {
                    let msg = format!("cannot UPDATE generated column \"{}\"", col.name);
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
                a_x_ref[j] = i as i32;
            }
            None => {
                if pk.is_none() && is_rowid_name(name) {
                    chng_rowid = true;
                    i_rowid_expr = Some(i);
                } else {
                    // sqlite3ErrorMsg with no offset: no caret.
                    let msg = format!("no such column: {name}");
                    p.z_err_msg = Some(msg.clone());
                    p.err_offset = super::resolve::ErrOffset::None;
                    return Err(Error::Error(msg));
                }
            }
        }
        // May this column be changed? (SQLITE_IGNORE: leave it unchanged.)
        let z_col = j_col.map_or("ROWID", |j| tab.a_col[j].name.as_str());
        if !super::auth::auth_check_db(
            p,
            super::auth::action::UPDATE,
            &tab.name,
            Some(z_col),
            tab.i_db,
        )? {
            match j_col {
                Some(j) if j as i16 != tab.i_pkey => a_x_ref[j] = -1,
                _ => chng_rowid = false,
            }
        }
    }
    let chng_key = chng_rowid || chng_pk;
    // The row-value subqueries, resolved with their first column, are read
    // by every column of their assignment (C shares them as `pLeft`).
    for (_, e) in changes.iter_mut() {
        if e.op == TK_SELECT_COLUMN
            && let Some(sel) = e.p_left.take()
        {
            let k = e.i_row_vector as usize - 1;
            p.upd.row_vectors[k].0 = Some(*sel);
        }
    }
    for (_, e) in changes.iter_mut() {
        if e.op == TK_SELECT_COLUMN {
            // sqlite3ExprAffinity(TK_SELECT_COLUMN): the field's affinity.
            let k = e.i_row_vector as usize - 1;
            if let Some(sel) = p.upd.row_vectors[k]
                .0
                .as_ref()
                .and_then(|s| s.x_select.as_deref())
                && let Some(it) = sel.p_e_list.a.get(e.i_column as usize)
            {
                e.aff_expr = sqlite3_expr_affinity(&it.p_expr);
            }
        }
    }

    // Mark generated columns as changing if their generator expressions
    // reference changing columns.
    if tab.tab_flags & TF_HAS_GENERATED != 0 {
        loop {
            let mut b_progress = false;
            for i in 0..n_col {
                if a_x_ref[i] >= 0 || tab.a_col[i].col_flags & COLFLAG_GENERATED == 0 {
                    continue;
                }
                let e = sqlite3_column_gen_expr(p, &tab, i)?;
                if sqlite3_expr_references_updated_column(&e, &a_x_ref, chng_rowid) {
                    a_x_ref[i] = 99999;
                    b_progress = true;
                }
            }
            if !b_progress {
                break;
            }
        }
    }

    // The SET expressions are not used inside the WHERE loop (a virtual
    // table makes every column available).
    src.a[0].col_used = if is_virtual { ALLBITS } else { 0 };

    // Triggers/FK area: sqlite3FkRequired.
    let has_fk = super::fkey::sqlite3_fk_required(p, &tab, Some(&a_x_ref), chng_key)?;

    // Registers for the indexes that change.
    let mut b_replace = on_error == OE_REPLACE;
    let mut a_reg_idx: Vec<i32> = Vec::with_capacity(n_idx + 1);
    for (n, idx) in tab.p_index.iter().enumerate() {
        let mut reg = 0;
        let is_pk = pk.as_ref().is_some_and(|k| Rc::ptr_eq(k, idx));
        if chng_key
            || has_fk > 1
            || is_pk
            || index_where_clause_might_change(p, &tab, idx, &a_x_ref, chng_rowid)?
        {
            p.n_mem += 1;
            reg = p.n_mem;
            p.n_mem += idx.n_column as i32;
        } else {
            for i in 0..idx.n_key_col as usize {
                if index_column_is_being_updated(p, &tab, idx, i, &a_x_ref, chng_rowid)? {
                    p.n_mem += 1;
                    reg = p.n_mem;
                    p.n_mem += idx.n_column as i32;
                    if on_error == OE_DEFAULT && idx.on_error == OE_REPLACE {
                        b_replace = true;
                    }
                    break;
                }
            }
        }
        if reg == 0 {
            a_to_open[n + 1] = false;
        }
        a_reg_idx.push(reg);
    }
    p.n_mem += 1;
    a_reg_idx.push(p.n_mem); // the register storing the table record
    if b_replace {
        // REPLACE may delete rows from any index: open them all.
        a_to_open.iter_mut().for_each(|x| *x = true);
    }

    p.begin_write_operation(p_trigger.is_some() || has_fk != 0, tab.i_db.max(0));

    // Allocate the required registers. regRowSet and aRegIdx[nAllIdx] share
    // a register until the two-pass algorithm needs its own.
    let reg_row_set = a_reg_idx[n_idx];
    let mut reg_old_rowid = 0;
    let mut reg_new_rowid = 0;
    let mut reg_old = 0;
    let mut reg_new = 0;
    if !is_virtual {
        p.n_mem += 1;
        reg_old_rowid = p.n_mem;
        reg_new_rowid = reg_old_rowid;
        if chng_pk || p_trigger.is_some() || has_fk != 0 {
            reg_old = p.n_mem + 1;
            p.n_mem += n_col as i32;
        }
        if chng_key || p_trigger.is_some() || has_fk != 0 {
            p.n_mem += 1;
            reg_new_rowid = p.n_mem;
        }
        reg_new = p.n_mem + 1;
        p.n_mem += n_col as i32;
    }

    // The view context (sqlite3AuthContextPush), until the end; a view
    // (without FROM clause) is realized into an ephemeral table on the
    // data cursor.
    let saved_ctx = is_view.then(|| super::auth::sqlite3_auth_context_push(p, Some(&tab.name)));
    if n_change_from == 0 && is_view {
        super::delete::sqlite3_materialize_view(p, &tab, p_where.as_ref(), i_data_cur)?;
    }

    // Resolve the WHERE clause.
    if n_change_from == 0
        && let Some(w) = &mut p_where
    {
        if excluded_ok {
            let u = p_upsert.expect("upsert");
            upsert_rewrite_excluded(w, &tab, u.reg_data);
        }
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: 0,
        };
        sqlite3_resolve_expr_names(p, &mut nc, w)?;
    }

    // Virtual tables are handled separately.
    if is_virtual {
        let rowid = i_rowid_expr.map(|i| changes[i].1.clone());
        return super::vtab::update_virtual_table(
            p,
            &src,
            &tab,
            &changes,
            rowid.as_ref(),
            &a_x_ref,
            p_where.as_ref(),
            on_error,
        );
    }

    let label_break = p.make_label();
    let mut label_continue = label_break;

    // Not an UPSERT: initialize the count of updated rows.
    let reg_row_count = if p_upsert.is_none() {
        super::delete::change_count_reg(p)
    } else {
        0
    };

    let mut i_eph = 0;
    let mut addr_open = 0;
    let mut i_pk = 0;
    let mut n_pk = 0;
    let mut reg_key = 0;
    let mut n_key = 0;
    if n_change_from == 0 && tab.has_rowid() {
        p.v.add_op3(OP_Null, 0, reg_row_set, reg_old_rowid);
        i_eph = p.n_tab;
        p.n_tab += 1;
        addr_open = p.v.add_op3(OP_OpenEphemeral, i_eph, 0, reg_row_set);
    } else {
        n_pk = pk.as_ref().map_or(0, |k| k.n_key_col as i32);
        i_pk = p.n_mem + 1;
        p.n_mem += n_pk;
        p.n_mem += n_change_from;
        p.n_mem += 1;
        reg_key = p.n_mem;
        if p_upsert.is_none() {
            let n_eph_col = n_pk + n_change_from + if is_view { n_col as i32 } else { 0 };
            i_eph = p.n_tab;
            p.n_tab += 1;
            if pk.is_some() {
                p.v.add_op3(OP_Null, 0, i_pk, i_pk + n_pk - 1);
            }
            addr_open = p.v.add_op2(OP_OpenEphemeral, i_eph, n_eph_col);
            if let Some(k) = pk.as_ref() {
                let mut ki = sqlite3_key_info_of_index(p, k)?;
                ki.n_all_field = n_eph_col as u16;
                p.v.append_p4(P4::KeyInfo(Rc::new(ki)));
            }
            if n_change_from != 0 {
                // updateFromSelect: an error of the FROM query stands while
                // the UPDATE goes on coding (its triggers drop the error
                // position).
                match update_from_select(p, i_eph, pk.as_deref(), &changes, &src, p_where.as_ref())
                {
                    Err(Error::Error(m)) => {
                        p.select_abort = false;
                        if p.z_err_msg.is_none() {
                            p.z_err_msg = Some(m);
                        }
                    }
                    r => r?,
                }
                if is_view {
                    i_data_cur = i_eph;
                }
            }
        }
    }

    let mut w = None;
    let mut e_one_pass;
    let mut ai_cur_one_pass = [-1, -1];
    let mut b_finish_seek;
    if n_change_from != 0 {
        p.multi_write();
        e_one_pass = ONEPASS_OFF;
        n_key = n_pk;
        reg_key = i_pk;
        b_finish_seek = true;
    } else if p_upsert.is_some() {
        // The cursors are already open and positioned on the row.
        e_one_pass = ONEPASS_SINGLE;
        if let Some(wh) = &p_where {
            sqlite3_expr_if_false(p, wh, label_break, SQLITE_JUMPIFNULL)?;
        }
        b_finish_seek = false;
    } else {
        // Begin the database scan. A multi-row one-pass strategy is not
        // considered when something might disrupt the scan cursor.
        let mut flags = WHERE_ONEPASS_DESIRED;
        if p.nested == 0
            && p_trigger.is_none()
            && has_fk == 0
            && !chng_key
            && !b_replace
            && !p_where.as_ref().is_some_and(|w| w.has(EP_Subquery))
        {
            flags |= WHERE_ONEPASS_MULTIROW;
        }
        let wi = sqlite3_where_begin(
            p,
            &src,
            p_where.as_ref(),
            None,
            None,
            None,
            flags,
            i_idx_cur,
        )?;
        // A one-pass strategy that might update more than one row may not
        // be used if any column of the index used for the scan changes.
        let (e, ai) = wi.ok_one_pass();
        e_one_pass = e;
        ai_cur_one_pass = ai;
        b_finish_seek = wi.uses_deferred_seek();
        if e_one_pass != ONEPASS_SINGLE {
            p.multi_write();
            if e_one_pass == ONEPASS_MULTI {
                let i_cur = ai_cur_one_pass[1];
                if i_cur >= 0 && i_cur != i_data_cur && a_to_open[(i_cur - i_base_cur) as usize] {
                    e_one_pass = ONEPASS_OFF;
                }
            }
        }
        w = Some(wi);
    }

    if n_change_from != 0 {
        // The FROM query filled the ephemeral table.
    } else if tab.has_rowid() {
        // Read the rowid of the current row of the WHERE scan: into the
        // ephemeral table (two-pass) or left in regOldRowid (one-pass).
        p.v.add_op2(OP_Rowid, i_data_cur, reg_old_rowid);
        if e_one_pass == ONEPASS_OFF {
            p.n_mem += 1;
            a_reg_idx[n_idx] = p.n_mem;
            p.v.add_op3(OP_Insert, i_eph, reg_row_set, reg_old_rowid);
        } else {
            p.v.change_to_noop(addr_open);
        }
    } else {
        // Read the PRIMARY KEY of the current row.
        let k = pk.as_ref().expect("PRIMARY KEY");
        for (i, &c) in k.ai_column.iter().take(n_pk as usize).enumerate() {
            sqlite3_expr_code_get_column_of_table(p, &tab, i_data_cur, c as i32, i_pk + i as i32)?;
        }
        if e_one_pass != ONEPASS_OFF {
            if addr_open != 0 {
                p.v.change_to_noop(addr_open);
            }
            n_key = n_pk;
            reg_key = i_pk;
        } else {
            // P4 length nPk: only the PRIMARY KEY columns' affinities.
            let mut aff = sqlite3_index_affinity_str(&tab, k);
            aff.truncate(n_pk as usize);
            p.v.add_op4(OP_MakeRecord, i_pk, n_pk, reg_key, P4::Dynamic(aff));
            p.v.add_op4_int(OP_IdxInsert, i_eph, reg_key, i_pk, n_pk);
        }
    }

    let mut addr_top = 0;
    if p_upsert.is_none() {
        if n_change_from == 0 && e_one_pass != ONEPASS_MULTI {
            sqlite3_where_end(p, w.take().expect("where"))?;
        }

        // Open every index that needs updating (a view has nothing to
        // open).
        if !is_view {
            if e_one_pass != ONEPASS_OFF {
                if ai_cur_one_pass[0] >= 0 {
                    a_to_open[(ai_cur_one_pass[0] - i_base_cur) as usize] = false;
                }
                if ai_cur_one_pass[1] >= 0 {
                    a_to_open[(ai_cur_one_pass[1] - i_base_cur) as usize] = false;
                }
            }
            let addr_once = if e_one_pass == ONEPASS_MULTI
                && (n_idx as i32 - i32::from(ai_cur_one_pass[1] >= 0)) > 0
            {
                p.v.add_op0(OP_Once)
            } else {
                0
            };
            sqlite3_open_table_and_indices(p, &tab, OP_OpenWrite, 0, i_base_cur, Some(&a_to_open))?;
            if addr_once != 0 {
                p.v.jump_here_or_pop_inst(addr_once);
            }
        }

        // Top of the update loop.
        if e_one_pass != ONEPASS_OFF {
            if ai_cur_one_pass[0] != i_data_cur && ai_cur_one_pass[1] != i_data_cur {
                p.v.add_op4_int(OP_NotFound, i_data_cur, label_break, reg_key, n_key);
            }
            if e_one_pass != ONEPASS_SINGLE {
                label_continue = p.make_label();
            }
            let r = if pk.is_some() { reg_key } else { reg_old_rowid };
            p.v.add_op2(OP_IsNull, r, label_break);
        } else if pk.is_some() || n_change_from != 0 {
            label_continue = p.make_label();
            p.v.add_op2(OP_Rewind, i_eph, label_break);
            addr_top = p.v.current_addr();
            if n_change_from != 0 {
                if is_view {
                    // The FROM query's rows are the view's.
                } else if pk.is_some() {
                    for i in 0..n_pk {
                        p.v.add_op3(OP_Column, i_eph, i, i_pk + i);
                    }
                    p.v.add_op4_int(OP_NotFound, i_data_cur, label_continue, i_pk, n_pk);
                } else {
                    p.v.add_op2(OP_Rowid, i_eph, reg_old_rowid);
                    p.v.add_op3(OP_NotExists, i_data_cur, label_continue, reg_old_rowid);
                }
            } else {
                p.v.add_op2(OP_RowData, i_eph, reg_key);
                p.v.add_op4_int(OP_NotFound, i_data_cur, label_continue, reg_key, 0);
            }
        } else {
            p.v.add_op2(OP_Rewind, i_eph, label_break);
            label_continue = p.make_label();
            addr_top = p.v.add_op2(OP_Rowid, i_eph, reg_old_rowid);
            p.v.add_op3(OP_NotExists, i_data_cur, label_continue, reg_old_rowid);
        }
    }

    // The new rowid, when it changes.
    if chng_rowid {
        let i = i_rowid_expr.expect("rowid assignment");
        if n_change_from == 0 {
            let e = changes[i].1.clone();
            sqlite3_expr_code(p, &e, reg_new_rowid)?;
        } else {
            let n_off = if is_view { n_col as i32 } else { 0 };
            p.v.add_op3(OP_Column, i_eph, n_off + i as i32, reg_new_rowid);
        }
        p.v.add_op1(OP_MustBeInt, reg_new_rowid);
        p.may_abort();
    }

    // The old content of the row, when the PRIMARY KEY changes, a trigger
    // reads OLD.* or the foreign keys need it.
    if chng_pk || has_fk != 0 || p_trigger.is_some() {
        let mut oldmask = if has_fk != 0 {
            super::fkey::sqlite3_fk_oldmask(p, &tab)?
        } else {
            0
        };
        oldmask |= super::trigger::sqlite3_trigger_colmask(
            p,
            p_trigger.as_ref(),
            Some(&change_names),
            false,
            TRIGGER_BEFORE | TRIGGER_AFTER,
            &tab,
            on_error,
        )?;
        for i in 0..n_col {
            let k = tab.column_to_storage(i as i16) as i32 + reg_old;
            if oldmask == 0xffff_ffff
                || (i < 32 && oldmask & (1u32 << i) != 0)
                || tab.a_col[i].col_flags & COLFLAG_PRIMKEY != 0
            {
                sqlite3_expr_code_get_column_of_table(p, &tab, i_data_cur, i as i32, k)?;
            } else {
                p.v.add_op2(OP_Null, 0, k);
            }
        }
        if !chng_rowid && pk.is_none() {
            p.v.add_op2(OP_Copy, reg_old_rowid, reg_new_rowid);
        }
    }

    // The new row's content. With BEFORE triggers, unchanged columns not
    // read through NEW.* are left NULL (they are reloaded after the
    // triggers).
    let mut newmask = super::trigger::sqlite3_trigger_colmask(
        p,
        p_trigger.as_ref(),
        Some(&change_names),
        true,
        TRIGGER_BEFORE,
        &tab,
        on_error,
    )?;
    if newmask != 0 && tab.tab_flags & TF_HAS_GENERATED != 0 {
        // A BEFORE trigger reading a generated column through new.* may
        // need any column.
        for (i, col) in tab.a_col.iter().enumerate() {
            if col.col_flags & COLFLAG_GENERATED != 0 && newmask & (1u32 << i.min(31)) != 0 {
                newmask = 0xffff_ffff;
                break;
            }
        }
    }
    let mut k = reg_new;
    for i in 0..n_col {
        let col_flags = tab.a_col[i].col_flags;
        if i as i16 == tab.i_pkey {
            p.v.add_op2(OP_Null, 0, k);
        } else if col_flags & COLFLAG_GENERATED != 0 {
            if col_flags & COLFLAG_VIRTUAL != 0 {
                k -= 1;
            }
        } else {
            let j = a_x_ref[i];
            if j >= 0 {
                if n_change_from != 0 {
                    let n_off = if is_view { n_col as i32 } else { n_pk };
                    p.v.add_op3(OP_Column, i_eph, n_off + j, k);
                } else {
                    let e = changes[j as usize].1.clone();
                    sqlite3_expr_code(p, &e, k)?;
                }
            } else if tmask & TRIGGER_BEFORE == 0 || i > 31 || newmask & (1u32 << i) != 0 {
                sqlite3_expr_code_get_column_of_table(p, &tab, i_data_cur, i as i32, k)?;
                b_finish_seek = false;
            } else {
                p.v.add_op2(OP_Null, 0, k);
            }
        }
        k += 1;
    }
    if tab.tab_flags & TF_HAS_GENERATED != 0 {
        sqlite3_compute_generated_columns(p, reg_new, &tab)?;
    }

    // Triggers area: fire the BEFORE UPDATE triggers.
    if tmask & TRIGGER_BEFORE != 0 {
        sqlite3_table_affinity(p, &tab, reg_new);
        super::trigger::sqlite3_code_row_trigger(
            p,
            p_trigger.as_ref().expect("triggers"),
            super::trigger::TK_UPDATE,
            Some(&change_names),
            TRIGGER_BEFORE,
            &tab,
            reg_old_rowid,
            on_error,
            label_continue,
        )?;
        if !is_view {
            // The trigger may have deleted the row: go to the next one.
            if pk.is_some() {
                p.v.add_op4_int(OP_NotFound, i_data_cur, label_continue, reg_key, n_key);
            } else {
                p.v.add_op3(OP_NotExists, i_data_cur, label_continue, reg_old_rowid);
            }
            // Or modified it: reload the columns the UPDATE does not set.
            let mut k = reg_new;
            for i in 0..n_col {
                let col_flags = tab.a_col[i].col_flags;
                if col_flags & COLFLAG_GENERATED != 0 {
                    if col_flags & COLFLAG_VIRTUAL != 0 {
                        k -= 1;
                    }
                } else if a_x_ref[i] < 0 && i as i16 != tab.i_pkey {
                    sqlite3_expr_code_get_column_of_table(p, &tab, i_data_cur, i as i32, k)?;
                }
                k += 1;
            }
            if tab.tab_flags & TF_HAS_GENERATED != 0 {
                sqlite3_compute_generated_columns(p, reg_new, &tab)?;
            }
        }
    }

    // A view has no row to write: only its INSTEAD OF triggers fire.
    if !is_view {
        // Constraint checks.
        sqlite3_generate_constraint_checks_full(
            p,
            &tab,
            &a_reg_idx,
            i_data_cur,
            i_idx_cur,
            reg_new_rowid,
            reg_old_rowid,
            chng_key,
            on_error,
            label_continue,
            &mut b_replace,
            Some(&a_x_ref),
            None,
        )?;
        // REPLACE handling or a changed key may have moved cursor iDataCur:
        // reseek it.
        if b_replace || chng_key {
            if pk.is_some() {
                p.v.add_op4_int(OP_NotFound, i_data_cur, label_continue, reg_key, n_key);
            } else {
                p.v.add_op3(OP_NotExists, i_data_cur, label_continue, reg_old_rowid);
            }
        }

        // Triggers/FK area: the foreign-key checks of the old row.
        if has_fk != 0 {
            super::fkey::sqlite3_fk_check(p, &tab, reg_old_rowid, 0, Some(&a_x_ref), chng_key)?;
        }

        // Delete the index entries of the current record.
        sqlite3_generate_row_index_delete(p, &tab, i_data_cur, i_idx_cur, Some(&a_reg_idx), -1)?;
        if b_finish_seek {
            p.v.add_op1(OP_FinishSeek, i_data_cur);
        }
        // Delete the old record when the key changes; otherwise a no-op
        // OP_Delete invokes the pre-update hook.
        p.v.add_op3(
            OP_Delete,
            i_data_cur,
            (OPFLAG_ISUPDATE
                | if has_fk > 1 || chng_key {
                    0
                } else {
                    OPFLAG_ISNOOP
                }) as i32,
            reg_new_rowid,
        );
        if e_one_pass == ONEPASS_MULTI {
            p.v.change_p5(OPFLAG_SAVEPOSITION);
        }
        if p.nested == 0 {
            p.v.append_p4(P4::Table(tab.clone()));
        }

        // Triggers/FK area: the foreign-key checks of the new row.
        if has_fk != 0 {
            super::fkey::sqlite3_fk_check(p, &tab, 0, reg_new_rowid, Some(&a_x_ref), chng_key)?;
        }

        // Insert the new index entries and the new record.
        let update_flags = OPFLAG_ISUPDATE
            | if e_one_pass == ONEPASS_MULTI {
                OPFLAG_SAVEPOSITION
            } else {
                0
            };
        sqlite3_complete_insertion(
            p,
            &tab,
            i_data_cur,
            i_idx_cur,
            reg_new_rowid,
            &a_reg_idx,
            update_flags,
            false,
            false,
        );

        // Triggers/FK area: the ON UPDATE actions of the keys referring to the
        // row, then the AFTER triggers (the RETURNING trigger included).
        if has_fk != 0 {
            super::fkey::sqlite3_fk_actions(
                p,
                &tab,
                Some(&change_names),
                reg_old_rowid,
                Some(&a_x_ref),
                chng_key,
            )?;
        }
    }
    // Increment the row counter.
    if reg_row_count != 0 {
        p.v.add_op2(OP_AddImm, reg_row_count, 1);
    }
    if let Some(list) = &p_trigger {
        super::trigger::sqlite3_code_row_trigger(
            p,
            list,
            super::trigger::TK_UPDATE,
            Some(&change_names),
            TRIGGER_AFTER,
            &tab,
            reg_old_rowid,
            on_error,
            label_continue,
        )?;
    }

    // Repeat with the next record to update.
    if e_one_pass == ONEPASS_SINGLE {
        // Nothing to do at end-of-loop for a single-pass.
    } else if e_one_pass == ONEPASS_MULTI {
        p.resolve_label(label_continue);
        sqlite3_where_end(p, w.take().expect("where"))?;
    } else {
        p.resolve_label(label_continue);
        p.v.add_op2(OP_Next, i_eph, addr_top);
    }
    p.resolve_label(label_break);

    if p_upsert.is_none() {
        super::autoinc::autoincrement_end_toplevel(p);
    }
    if reg_row_count != 0 {
        super::delete::sqlite3_code_change_count(p, reg_row_count, "rows updated");
    }
    if let Some(ctx) = saved_ctx {
        super::auth::sqlite3_auth_context_pop(p, ctx);
    }
    Ok(())
}
