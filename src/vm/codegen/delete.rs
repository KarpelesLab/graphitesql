//! DELETE code generation (delete.c): `sqlite3DeleteFrom` for rowid tables
//! (the truncate optimization, the one-pass WHERE loop and the two-pass
//! RowSet loop), plus `sqlite3GenerateRowDelete`,
//! `sqlite3GenerateRowIndexDelete` and `sqlite3GenerateIndexKey` (partial
//! and expression indexes included), which UPDATE and INSERT share.
//!
//! The oracle is built without `SQLITE_ENABLE_UPDATE_DELETE_LIMIT`, so
//! `DELETE … ORDER BY/LIMIT` is a syntax error there; graphite's parser
//! accepts it, and the VM declines it (`Unsupported`).
//!
//! Not ported yet (`Unsupported`): triggers, foreign keys, `RETURNING`,
//! `WITH`, WITHOUT ROWID tables (the schema layer does not model them),
//! views.

use super::Parse;
use super::build::*;
use super::expr::*;
use super::insert::sqlite3_open_table_and_indices;
use super::resolve::{NC_IdxExpr, NC_PartIdx, NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::Result;
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::*;
use crate::vm::schema::*;
use crate::vm::vdbe::*;
use alloc::rc::Rc;
use alloc::vec;

/// The `PRAGMA count_changes` counter register of a DML statement
/// (`regRowCount` / `memCnt`): allocated and zeroed when the pragma is on
/// and this is neither a nested parse, a trigger program nor a RETURNING
/// statement; 0 otherwise.
pub fn change_count_reg(p: &mut Parse) -> i32 {
    if p.trig.db_flags & super::trigger::SQLITE_CountRows != 0
        && p.nested == 0
        && p.trig.p_trigger_tab.is_none()
        && p.ins.p_returning.is_none()
    {
        p.n_mem += 1;
        let r = p.n_mem;
        p.v.add_op2(OP_Integer, 0, r);
        r
    } else {
        0
    }
}

/// `sqlite3CodeChangeCount`: return the counter as the statement's one
/// result row, in column `col_name`.
pub fn sqlite3_code_change_count(p: &mut Parse, reg_counter: i32, col_name: &str) {
    p.v.add_op0(OP_FkCheck);
    p.v.add_op2(OP_ResultRow, reg_counter, 1);
    p.v.a_col_name = vec![col_name.into()];
}

/// An index expression (`pPartIdxWhere` or an `aColExpr` key term), built
/// and resolved against `tab` (`sqlite3ResolveSelfReference`).
///
/// The C code resolves these with `iCursor = -1` and codes them with
/// `pParse->iSelfTab = iCur + 1`, which turns every column reference into a
/// read of cursor `iCur`. Resolving directly against cursor `i_cur` yields
/// the same program (the `iSelfTab > 0` branch of `sqlite3ExprCodeTarget`
/// only substitutes the cursor number).
///
/// `nc_flags` is the `NC_*` context (`NC_IdxExpr`, `NC_PartIdx`): it marks
/// deterministic functions `OP_PureFunc`.
pub fn index_self_expr(
    p: &mut Parse,
    tab: &Table,
    e: &ast::Expr,
    i_cur: i32,
    nc_flags: u32,
) -> Result<Expr> {
    let mut x = expr_from_ddl_ast(e, &mut p.vars)?;
    // A parameter is "parameters prohibited in …" (resolve.c).
    let mut src = SrcList {
        a: vec![SrcItem {
            z_name: tab.name.clone(),
            p_tab: Some(Rc::new(tab.clone())),
            i_cursor: i_cur,
            ..SrcItem::default()
        }],
    };
    let mut nc = NameContext {
        p_src_list: Some(&mut src),
        nc_flags,
    };
    // Resolved when the index was created; no authorizer calls now.
    super::auth::without_auth(p, |p| sqlite3_resolve_expr_names(p, &mut nc, &mut x))?;
    Ok(x)
}

/// `sqlite3ExprCodeLoadIndexColumn`: load column `i_idx_col` of `idx` for
/// the row under cursor `i_tab_cur` into `reg_out`.
pub fn sqlite3_expr_code_load_index_column(
    p: &mut Parse,
    idx: &Index,
    tab: &Table,
    i_tab_cur: i32,
    i_idx_col: usize,
    reg_out: i32,
) -> Result<()> {
    let i_tab_col = idx.ai_column[i_idx_col];
    if i_tab_col == XN_EXPR {
        // The schema gives every XN_EXPR column its expression.
        let Some(Some(ae)) = idx.a_col_expr.get(i_idx_col) else {
            return Err(super::internal_error("expression index without expression"));
        };
        // pParse->iSelfTab = iTabCur + 1; sqlite3ExprCodeCopy(); iSelfTab = 0
        let e = index_self_expr(p, tab, ae, i_tab_cur, NC_IdxExpr)?;
        return sqlite3_expr_code_copy(p, &e, reg_out);
    }
    sqlite3_expr_code_get_column_of_table(p, tab, i_tab_cur, i_tab_col as i32, reg_out)
}

/// `XN_EXPR`: an index column that is an expression.
pub const XN_EXPR: i16 = -2;

/// `sqlite3GenerateIndexKey` without a partial-index label (`piPartIdxLabel
/// == 0`): returns the first register of the key.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_generate_index_key(
    p: &mut Parse,
    idx: &Index,
    tab: &Table,
    i_data_cur: i32,
    reg_out: i32,
    prefix_only: bool,
    p_prior: Option<&Index>,
    reg_prior: i32,
) -> Result<i32> {
    if idx.p_part_idx_where.is_some() {
        // Callers pass a label for every partial index.
        return Err(super::internal_error("partial index key without a label"));
    }
    sqlite3_generate_index_key_part(
        p,
        idx,
        tab,
        i_data_cur,
        reg_out,
        prefix_only,
        None,
        p_prior,
        reg_prior,
    )
}

/// `sqlite3GenerateIndexKey`: returns the first register of the key. When
/// `pi_part_idx_label` is given and `idx` is a partial index, code a jump to
/// a fresh label (stored there; 0 otherwise) taken when the row is not in
/// the index; resolve it with [`sqlite3_resolve_part_idx_label`].
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_generate_index_key_part(
    p: &mut Parse,
    idx: &Index,
    tab: &Table,
    i_data_cur: i32,
    reg_out: i32,
    prefix_only: bool,
    pi_part_idx_label: Option<&mut i32>,
    mut p_prior: Option<&Index>,
    reg_prior: i32,
) -> Result<i32> {
    if let Some(label) = pi_part_idx_label {
        if let Some(w) = &idx.p_part_idx_where {
            *label = p.make_label();
            let e = index_self_expr(p, tab, w, i_data_cur, NC_PartIdx)?;
            sqlite3_expr_if_false(p, &e, *label, SQLITE_JUMPIFNULL)?;
            p_prior = None;
        } else {
            *label = 0;
        }
    }
    let n_col = if prefix_only && idx.uniq_not_null {
        idx.n_key_col
    } else {
        idx.n_column
    } as i32;
    let reg_base = p.get_temp_range(n_col);
    if p_prior.is_some_and(|pr| reg_base != reg_prior || pr.p_part_idx_where.is_some()) {
        p_prior = None;
    }
    for j in 0..n_col as usize {
        if let Some(pr) = p_prior
            && pr.ai_column.get(j) == Some(&idx.ai_column[j])
            && idx.ai_column[j] != XN_EXPR
        {
            continue;
        }
        sqlite3_expr_code_load_index_column(p, idx, tab, i_data_cur, j, reg_base + j as i32)?;
        let i_tab_col = idx.ai_column[j];
        if i_tab_col >= 0 && tab.a_col[i_tab_col as usize].col_flags & COLFLAG_VIRTUAL == 0 {
            p.v.delete_prior_opcode(OP_RealAffinity);
        }
    }
    if reg_out != 0 {
        p.v.add_op3(OP_MakeRecord, reg_base, n_col, reg_out);
    }
    p.release_temp_range(reg_base, n_col);
    Ok(reg_base)
}

/// `sqlite3ResolvePartIdxLabel`.
pub fn sqlite3_resolve_part_idx_label(p: &mut Parse, i_label: i32) {
    if i_label != 0 {
        p.resolve_label(i_label);
    }
}

/// `sqlite3GenerateRowIndexDelete`.
pub fn sqlite3_generate_row_index_delete(
    p: &mut Parse,
    tab: &Table,
    i_data_cur: i32,
    i_idx_cur: i32,
    a_reg_idx: Option<&[i32]>,
    i_idx_no_seek: i32,
) -> Result<()> {
    let mut r1 = -1;
    let mut p_prior: Option<Rc<Index>> = None;
    let without_rowid = !tab.has_rowid();
    for (i, idx) in tab.p_index.iter().enumerate() {
        if let Some(a) = a_reg_idx
            && a[i] == 0
        {
            continue;
        }
        if without_rowid && idx.is_primary_key() {
            continue;
        }
        if i_idx_cur + i as i32 == i_idx_no_seek {
            continue;
        }
        let mut i_part_idx_label = 0;
        r1 = sqlite3_generate_index_key_part(
            p,
            idx,
            tab,
            i_data_cur,
            0,
            true,
            Some(&mut i_part_idx_label),
            p_prior.as_deref(),
            r1,
        )?;
        let p3 = match a_reg_idx {
            Some(a) if idx.b_has_expr => a[i],
            _ => 0,
        };
        p.v.add_op3(OP_IdxDelete, i_idx_cur + i as i32, r1, p3);
        let addr = p.v.current_addr() - 1;
        p.v.change_p4(addr, P4::Index(idx.clone()));
        let n = if idx.uniq_not_null {
            idx.n_key_col
        } else {
            idx.n_column
        };
        p.v.change_p5(n);
        sqlite3_resolve_part_idx_label(p, i_part_idx_label);
        p_prior = Some(idx.clone());
    }
    Ok(())
}

/// `sqlite3GenerateRowDelete`: delete the row the `i_data_cur` cursor
/// (or the key `i_pk..`) points at, firing the DELETE triggers of
/// `p_trigger` (the RETURNING one included) and the foreign-key processing.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_generate_row_delete(
    p: &mut Parse,
    tab: &Rc<Table>,
    p_trigger: Option<&super::trigger::TriggerList>,
    i_data_cur: i32,
    i_idx_cur: i32,
    i_pk: i32,
    n_pk: i32,
    count: bool,
    onconf: u8,
    e_mode: u8,
    mut i_idx_no_seek: i32,
) -> Result<()> {
    use super::trigger::*;
    let i_label = p.make_label();
    let op_seek = if tab.has_rowid() {
        OP_NotExists
    } else {
        OP_NotFound
    };
    if e_mode == ONEPASS_OFF {
        p.v.add_op4_int(op_seek, i_data_cur, i_label, i_pk, n_pk);
    }
    // The OLD.* registers, the BEFORE triggers and the child-side FK
    // checks.
    let mut i_old = 0;
    if super::fkey::sqlite3_fk_required(p, tab, None, false)? != 0 || p_trigger.is_some() {
        let mut mask = sqlite3_trigger_colmask(
            p,
            p_trigger,
            None,
            false,
            TRIGGER_BEFORE | TRIGGER_AFTER,
            tab,
            onconf,
        )?;
        mask |= super::fkey::sqlite3_fk_oldmask(p, tab)?;
        i_old = p.n_mem + 1;
        p.n_mem += 1 + tab.n_col();
        p.v.add_op2(OP_Copy, i_pk, i_old);
        for i_col in 0..tab.n_col() {
            if mask == 0xffff_ffff || (i_col <= 31 && mask & (1u32 << i_col) != 0) {
                let kk = tab.column_to_storage(i_col as i16) as i32;
                sqlite3_expr_code_get_column_of_table(p, tab, i_data_cur, i_col, i_old + kk + 1)?;
            }
        }
        let addr_start = p.v.current_addr();
        if let Some(list) = p_trigger {
            sqlite3_code_row_trigger(
                p,
                list,
                TK_DELETE,
                None,
                TRIGGER_BEFORE,
                tab,
                i_old,
                onconf,
                i_label,
            )?;
        }
        // The BEFORE triggers may have moved the cursor or deleted the row.
        if addr_start < p.v.current_addr() {
            p.v.add_op4_int(op_seek, i_data_cur, i_label, i_pk, n_pk);
            i_idx_no_seek = -1;
        }
        super::fkey::sqlite3_fk_check(p, tab, i_old, 0, None, false)?;
    }
    // A view has no rows to delete: only its INSTEAD OF triggers fire.
    if !is_view(tab) {
        sqlite3_generate_row_index_delete(p, tab, i_data_cur, i_idx_cur, None, i_idx_no_seek)?;
        p.v.add_op2(
            OP_Delete,
            i_data_cur,
            if count { OPFLAG_NCHANGE as i32 } else { 0 },
        );
        if p.nested == 0 || tab.name.eq_ignore_ascii_case("sqlite_stat1") {
            p.v.append_p4(P4::Table(tab.clone()));
        }
        if e_mode != ONEPASS_OFF {
            p.v.change_p5(OPFLAG_AUXDELETE);
        }
        if i_idx_no_seek >= 0 && i_idx_no_seek != i_data_cur {
            p.v.add_op1(OP_Delete, i_idx_no_seek);
        }
        let mut p5 = 0;
        if e_mode == ONEPASS_MULTI {
            p5 |= OPFLAG_SAVEPOSITION;
        }
        p.v.change_p5(p5);
    }
    // The foreign-key actions and the AFTER triggers.
    super::fkey::sqlite3_fk_actions(p, tab, None, i_old, None, false)?;
    if let Some(list) = p_trigger {
        sqlite3_code_row_trigger(
            p,
            list,
            TK_DELETE,
            None,
            TRIGGER_AFTER,
            tab,
            i_old,
            onconf,
            i_label,
        )?;
    }
    p.resolve_label(i_label);
    Ok(())
}

/// The table shapes DELETE handles: any table that the user may modify
/// (`sqlite3IsReadOnly`). Unlike INSERT/UPDATE, a DELETE does not care
/// about CHECK, NOT NULL, STRICT, AUTOINCREMENT or stored generated
/// columns.
fn check_delete_table(p: &Parse, tab: &Table) -> Result<()> {
    super::build::sqlite3_is_read_only(p, tab)
}

/// `sqlite3ResolveExprNames` of the WHERE clause `e` of a statement whose
/// parse already failed: `resolveExprStep` aborts the walk after the node
/// it handles (`pParse->nErr`), so only the root is resolved — a column
/// (its authorizer READ, or `no such column`) or a function call (its
/// FUNCTION callback or `no such function`, then the walk of its argument
/// list, which stops after the first argument likewise). Returns the last
/// error raised, the one the statement reports.
fn resolve_after_error(p: &mut Parse, src: &mut SrcList, e: &Expr) -> Option<crate::error::Error> {
    let mut resolve = |p: &mut Parse, mut x: Expr| {
        let mut nc = NameContext {
            p_src_list: Some(src),
            nc_flags: 0,
        };
        sqlite3_resolve_expr_names(p, &mut nc, &mut x).err()
    };
    match e.op {
        TK_ID => resolve(p, e.clone()),
        TK_FUNCTION => {
            // The call alone (its arguments NULL, which resolve silently).
            let mut f = e.clone();
            if let Some(l) = &mut f.x_list {
                for it in &mut l.a {
                    it.p_expr = Expr::leaf(TK_NULL);
                }
            }
            let r = resolve(p, f);
            // A denied function is pruned (TK_NULL): no argument walk.
            if r.as_ref()
                .is_some_and(|e| e.message().starts_with("not authorized to use function"))
            {
                return r;
            }
            let first = e.x_list.as_ref().and_then(|l| l.a.first());
            first
                .and_then(|a| resolve_after_error(p, src, &a.p_expr))
                .or(r)
        }
        _ => None,
    }
}

/// `sqlite3DeleteFrom`.
pub fn sqlite3_delete_from(p: &mut Parse, s: &ast::Delete) -> Result<()> {
    if !s.order_by.is_empty() || s.limit.is_some() || s.offset.is_some() {
        // A syntax error (no SQLITE_ENABLE_UPDATE_DELETE_LIMIT): the parser
        // rejects it, in a trigger body too.
        return Err(super::internal_error("DELETE … ORDER BY/LIMIT"));
    }
    // The parse actions (VALUES co-routines are coded into the statement's
    // program as the parser meets them).
    let mut p_where = super::select::sqlite3_run_parser(p, |p| {
        // Subqueries area: `cmd ::= with DELETE FROM …` pushes the WITH
        // clause for the whole statement (`sqlite3WithPush(pParse, C, 1)`).
        if let Some(w) = super::cte::with_from_ast(p, &s.ctes)? {
            p.sq.with_stack.push(w);
        }
        if !s.returning.is_empty() {
            super::returning::sqlite3_add_returning(p, &s.returning)?;
        }
        match &s.where_clause {
            Some(w) => Ok(Some(expr_from_ast(w, &mut p.vars)?)),
            None => Ok(None),
        }
    })?;
    // `sqlite3SrcListLookup` assigns no cursor (DDL area: a nested parse
    // starts with cursors already in use).
    let n_tab0 = p.n_tab;
    let vsrc = super::vtab::sqlite3_src_list_vtab(
        p,
        &s.table,
        s.schema.as_deref(),
        s.alias.as_deref(),
        s.index_hint.as_ref(),
    )?;
    // sqlite3TriggersExist records `DELETE RETURNING is not available on
    // virtual tables` and the statement carries on, up to the authorizer's
    // DELETE callback and the resolution of the WHERE clause (see
    // `resolve_after_error`), before it fails.
    let vtab_returning = vsrc.is_some() && !s.returning.is_empty();
    let mut src = if let Some(v) = vsrc {
        v
    } else if p_where.is_none() && s.returning.is_empty() {
        sqlite3_src_list_single_dml(
            p,
            &s.table,
            s.schema.as_deref(),
            s.alias.as_deref(),
            s.index_hint.as_ref(),
        )?
    } else {
        sqlite3_src_list_single(
            p,
            &s.table,
            s.schema.as_deref(),
            s.alias.as_deref(),
            s.index_hint.as_ref(),
        )?
    };
    p.n_tab = n_tab0;
    // Triggers/FK area: sqlite3TriggersExist (then sqlite3FkRequired).
    let (p_trigger, _) = super::trigger::sqlite3_triggers_exist(
        p,
        src.a[0].p_tab.as_ref().expect("table"),
        super::trigger::TK_DELETE,
        None,
    );
    // A view: sqlite3ViewGetColumnNames, then sqlite3IsReadOnly.
    sqlite3_view_get_column_names(p, &mut src)?;
    let tab = src.a[0].p_tab.clone().expect("table");
    let is_view = is_view(&tab);
    sqlite3_is_read_only_view(p, &tab, p_trigger.as_ref())?;
    let is_virtual = tab.is_virtual();
    if is_virtual {
        super::vtab::sqlite3_vtab_is_read_only(p, &tab)?;
    } else if p.nested == 0 {
        // A nested parse (DDL area) writes the schema tables.
        check_delete_table(p, &tab)?;
    }
    // SQLITE_IGNORE still deletes, row by row (no truncate optimization).
    let rcauth_ok =
        super::auth::auth_check_db(p, super::auth::action::DELETE, &tab.name, None, tab.i_db)?;
    if vtab_returning {
        let msg =
            alloc::string::String::from("DELETE RETURNING is not available on virtual tables");
        p.error_msg(msg.clone());
        let mut err = crate::error::Error::Error(msg);
        if let Some(w) = &p_where
            && let Some(e) = resolve_after_error(p, &mut src, w)
        {
            err = e;
        }
        return Err(err);
    }
    let mut b_complex =
        p_trigger.is_some() || (super::fkey::sqlite3_fk_required(p, &tab, None, false)? != 0);
    p.v.b_is_reader = false;

    // Assign cursor numbers to the table and all its indices.
    let i_tab_cur = p.n_tab;
    p.n_tab += 1;
    src.a[0].i_cursor = i_tab_cur;
    let n_idx = tab.p_index.len() as i32;
    p.n_tab += n_idx;
    // The view context (sqlite3AuthContextPush), until the end.
    let saved_ctx = is_view.then(|| super::auth::sqlite3_auth_context_push(p, Some(&tab.name)));
    p.begin_write_operation(b_complex, tab.i_db.max(0));

    // Initialize the counter of the number of rows deleted.
    let mem_cnt = change_count_reg(p);

    // A view is realized into an ephemeral table (cursor iTabCur) whose
    // rows the INSTEAD OF triggers fire for.
    if is_view {
        sqlite3_materialize_view(p, &tab, p_where.as_ref(), i_tab_cur)?;
    }

    // Resolve the column names in the WHERE clause (`sNC`, whose
    // `NC_Subquery` makes the DELETE complex below).
    let mut nc_flags = 0;
    if let Some(w) = &mut p_where {
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: 0,
        };
        sqlite3_resolve_expr_names(p, &mut nc, w)?;
        nc_flags = nc.nc_flags;
    }

    if rcauth_ok && p_where.is_none() && !b_complex && !p.pre_update_hook && !is_virtual {
        // The truncate optimization.
        super::build::sqlite3_table_lock(p, tab.i_db.max(0), tab.tnum, true, &tab.name);
        if tab.has_rowid() {
            p.v.add_op4(
                OP_Clear,
                tab.tnum as i32,
                tab.i_db.max(0),
                if mem_cnt != 0 { mem_cnt } else { -1 },
                P4::Static(""),
            );
            let addr = p.v.current_addr() - 1;
            p.v.change_p4(addr, P4::Dynamic(tab.name.as_bytes().to_vec()));
        }
        for idx in &tab.p_index {
            if idx.is_primary_key() && !tab.has_rowid() {
                let p3 = if mem_cnt != 0 { mem_cnt } else { -1 };
                p.v.add_op3(OP_Clear, idx.tnum as i32, tab.i_db.max(0), p3);
            } else {
                p.v.add_op2(OP_Clear, idx.tnum as i32, tab.i_db.max(0));
            }
        }
        super::autoinc::autoincrement_end_toplevel(p);
        if mem_cnt != 0 {
            sqlite3_code_change_count(p, mem_cnt, "rows deleted");
        }
        return Ok(());
    }

    if nc_flags & super::resolve::NC_Subquery != 0 {
        b_complex = true;
    }
    let mut wcf = WHERE_ONEPASS_DESIRED | WHERE_DUPLICATES_OK;
    if !b_complex {
        wcf |= WHERE_ONEPASS_MULTIROW;
    }
    let pk = if tab.has_rowid() {
        None
    } else {
        tab.pk_index().cloned()
    };
    let mut i_row_set = 0;
    let mut i_pk = 0;
    let mut n_pk = 1;
    let mut i_eph_cur = 0;
    let mut addr_eph_open = 0;
    match &pk {
        None => {
            // A rowid table: initialize the RowSet to an empty set.
            p.n_mem += 1;
            i_row_set = p.n_mem;
            p.v.add_op2(OP_Null, 0, i_row_set);
        }
        Some(pk) => {
            // An ephemeral table holding the PRIMARY KEY of every row to be
            // deleted.
            n_pk = pk.n_key_col as i32;
            i_pk = p.n_mem + 1;
            p.n_mem += n_pk;
            i_eph_cur = p.n_tab;
            p.n_tab += 1;
            addr_eph_open = p.v.add_op2(OP_OpenEphemeral, i_eph_cur, n_pk);
            let k = sqlite3_key_info_of_index(p, pk)?;
            p.v.append_p4(P4::KeyInfo(Rc::new(k)));
        }
    }

    let w = sqlite3_where_begin(
        p,
        &src,
        p_where.as_ref(),
        None,
        None,
        None,
        wcf,
        i_tab_cur + 1,
    )?;
    let (e_one_pass, ai_cur_one_pass) = w.ok_one_pass();
    if e_one_pass != ONEPASS_SINGLE {
        p.multi_write();
    }
    if w.uses_deferred_seek() {
        p.v.add_op1(OP_FinishSeek, i_tab_cur);
    }
    // Keep track of the number of rows to be deleted.
    if mem_cnt != 0 {
        p.v.add_op2(OP_AddImm, mem_cnt, 1);
    }

    // Extract the rowid or PRIMARY KEY of the current row.
    let mut i_key;
    match &pk {
        Some(pk) => {
            for (i, &c) in pk.ai_column.iter().take(n_pk as usize).enumerate() {
                sqlite3_expr_code_get_column_of_table(
                    p,
                    &tab,
                    i_tab_cur,
                    c as i32,
                    i_pk + i as i32,
                )?;
            }
            i_key = i_pk;
        }
        None => {
            p.n_mem += 1;
            i_key = p.n_mem;
            sqlite3_expr_code_get_column_of_table(p, &tab, i_tab_cur, -1, i_key)?;
        }
    }

    let mut n_key = n_pk;
    let mut a_to_open = vec![true; n_idx as usize + 1];
    let mut addr_bypass = 0;
    let mut w = Some(w);
    if e_one_pass != ONEPASS_OFF {
        if ai_cur_one_pass[0] >= 0 {
            a_to_open[(ai_cur_one_pass[0] - i_tab_cur) as usize] = false;
        }
        if ai_cur_one_pass[1] >= 0 {
            a_to_open[(ai_cur_one_pass[1] - i_tab_cur) as usize] = false;
        }
        if addr_eph_open != 0 {
            p.v.change_to_noop(addr_eph_open);
        }
        addr_bypass = p.make_label();
    } else {
        match &pk {
            Some(pk) => {
                // Add the PRIMARY KEY of this row to the ephemeral table.
                p.n_mem += 1;
                i_key = p.n_mem;
                n_key = 0;
                let mut aff = sqlite3_index_affinity_str(&tab, pk);
                // sqlite3VdbeAddOp4(..., zAff, nPk): the first nPk bytes.
                aff.truncate(n_pk as usize);
                p.v.add_op4(OP_MakeRecord, i_pk, n_pk, i_key, P4::Dynamic(aff));
                p.v.add_op4_int(OP_IdxInsert, i_eph_cur, i_key, i_pk, n_pk);
            }
            None => {
                // Add the rowid of the row to be deleted to the RowSet.
                p.v.add_op2(OP_RowSetAdd, i_row_set, i_key);
            }
        }
        sqlite3_where_end(p, w.take().expect("where"))?;
    }

    // Unless this is a view (whose only effect is to fire the INSTEAD OF
    // triggers), open cursors for the table and all its indices.
    let (i_data_cur, i_idx_cur) = if is_view {
        (i_tab_cur, i_tab_cur)
    } else {
        let i_addr_once = if e_one_pass == ONEPASS_MULTI {
            p.v.add_op0(OP_Once)
        } else {
            0
        };
        let (_, i_data_cur, i_idx_cur) = sqlite3_open_table_and_indices(
            p,
            &tab,
            OP_OpenWrite,
            OPFLAG_FORDELETE,
            i_tab_cur,
            if e_one_pass != ONEPASS_OFF {
                Some(&a_to_open)
            } else {
                None
            },
        )?;
        if e_one_pass == ONEPASS_MULTI {
            p.v.jump_here_or_pop_inst(i_addr_once);
        }
        (i_data_cur, i_idx_cur)
    };

    // Set up a loop over the rowids found by the WHERE loop above.
    let mut addr_loop = 0;
    if e_one_pass != ONEPASS_OFF {
        if !is_virtual && a_to_open[(i_data_cur - i_tab_cur) as usize] {
            p.v.add_op4_int(OP_NotFound, i_data_cur, addr_bypass, i_key, n_key);
        }
    } else if pk.is_some() {
        addr_loop = p.v.add_op1(OP_Rewind, i_eph_cur);
        if is_virtual {
            p.v.add_op3(OP_Column, i_eph_cur, 0, i_key);
        } else {
            p.v.add_op2(OP_RowData, i_eph_cur, i_key);
        }
    } else {
        addr_loop = p.v.add_op3(OP_RowSetRead, i_row_set, 0, i_key);
    }

    // Delete the row.
    if is_virtual {
        let vt = tab.vtab.clone().expect("virtual table");
        super::vtab::sqlite3_vtab_make_writable(p, &tab);
        p.may_abort();
        if e_one_pass == ONEPASS_SINGLE {
            p.v.add_op1(OP_Close, i_tab_cur);
            if !p.trig.is_sub {
                p.is_multi_write = false;
            }
        }
        p.v.add_op4(OP_VUpdate, 0, 1, i_key, P4::Vtab(vt));
        p.v.change_p5(OE_ABORT as u16);
    } else {
        sqlite3_generate_row_delete(
            p,
            &tab,
            p_trigger.as_ref(),
            i_data_cur,
            i_idx_cur,
            i_key,
            n_key,
            p.nested == 0,
            OE_DEFAULT,
            e_one_pass,
            ai_cur_one_pass[1],
        )?;
    }

    // End of the loop over all rowids.
    if e_one_pass != ONEPASS_OFF {
        p.resolve_label(addr_bypass);
        sqlite3_where_end(p, w.take().expect("where"))?;
    } else if pk.is_some() {
        p.v.add_op2(OP_Next, i_eph_cur, addr_loop + 1);
        p.v.jump_here(addr_loop);
    } else {
        p.v.goto(addr_loop);
        p.v.jump_here(addr_loop);
    }
    // The AUTOINCREMENT counters a trigger program updated.
    super::autoinc::autoincrement_end_toplevel(p);
    if mem_cnt != 0 {
        sqlite3_code_change_count(p, mem_cnt, "rows deleted");
    }
    if let Some(ctx) = saved_ctx {
        super::auth::sqlite3_auth_context_pop(p, ctx);
    }
    Ok(())
}

/// `sqlite3MaterializeView`: evaluate the view `view` (restricted by a copy
/// of the still unresolved `p_where`) into the ephemeral table `i_cur`.
pub fn sqlite3_materialize_view(
    p: &mut Parse,
    view: &Table,
    p_where: Option<&Expr>,
    i_cur: i32,
) -> Result<()> {
    let mut list = ExprList::default();
    list.append(Expr::leaf(TK_ASTERISK));
    let mut sel = super::tree::Select {
        op: TK_SELECT,
        p_e_list: list,
        p_src: SrcList {
            a: vec![SrcItem {
                z_name: view.name.clone(),
                z_database: Some(alloc::string::String::from(p.db_name(view.i_db))),
                i_cursor: -1,
                ..SrcItem::default()
            }],
        },
        p_where: p_where.cloned(),
        sel_flags: super::update::SF_IncludeHidden,
        ..super::tree::Select::default()
    };
    sel.sel_id = super::subquery::next_sel_id(p);
    if !super::auth::auth_select_before_prep(p)? {
        return Ok(());
    }
    super::select::sqlite3_select_prep_tree(p, &mut sel)?;
    let mut dest = super::select::sqlite3_select_dest_init(super::select::SRT_EphemTab, i_cur);
    super::select::sqlite3_select(p, &mut sel, &mut dest)
}
