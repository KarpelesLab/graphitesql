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
//! Not ported yet (`Unsupported`): `UPDATE … FROM` (`updateFromSelect`,
//! needs sqlite3Select into an ephemeral table), `SET (a, b) = (SELECT …)`,
//! `WITH`, views.

use super::Parse;
use super::autoinc::sqlite3_autoincrement_end;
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
fn check_update_table(tab: &Table) -> Result<()> {
    if tab.name.len() >= 7 && tab.name[..7].eq_ignore_ascii_case("sqlite_") {
        return Err(Error::Unsupported("vm: DML on internal tables"));
    }
    Ok(())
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
    let Some(Some(ae)) = idx.a_col_expr.get(i_col) else {
        return Err(Error::Unsupported(
            "vm: expression index without expression",
        ));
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

/// `sqlite3Update` for an UPDATE statement: build the arguments and run
/// [`sqlite3_update_impl`].
pub fn sqlite3_update(p: &mut Parse, s: &ast::Update) -> Result<()> {
    if !s.row_assignments.is_empty() || s.from.is_some() {
        // `UPDATE … FROM` (updateFromSelect) and `SET (a, b) = (SELECT …)`
        // need sqlite3Select into an ephemeral table / subquery codegen.
        return Err(Error::Unsupported("vm: UPDATE clause not ported"));
    }
    // Subqueries area: `cmd ::= with UPDATE …` pushes the WITH clause for
    // the whole statement (`sqlite3WithPush(pParse, C, 1)`).
    if let Some(w) = super::cte::with_from_ast(p, &s.ctes)? {
        p.sq.with_stack.push(w);
    }
    if !s.order_by.is_empty() || s.limit.is_some() || s.offset.is_some() {
        // A syntax error in the oracle (no SQLITE_ENABLE_UPDATE_DELETE_LIMIT).
        return Err(Error::Unsupported("vm: UPDATE ... ORDER BY/LIMIT"));
    }
    let on_error = if s.on_conflict_explicit {
        on_conflict_code(s.on_conflict)
    } else {
        OE_DEFAULT
    };
    if !s.returning.is_empty() {
        super::returning::sqlite3_add_returning(p, &s.returning)?;
    }
    let mut changes: Vec<(String, Expr)> = Vec::new();
    for (name, e) in &s.assignments {
        changes.push((name.clone(), expr_from_ast(e, &mut p.vars)?));
    }
    let p_where = match &s.where_clause {
        Some(w) => Some(expr_from_ast(w, &mut p.vars)?),
        None => None,
    };
    // `sqlite3SrcListLookup` assigns no cursor (DDL area: a nested parse
    // starts with cursors already in use).
    let n_tab0 = p.n_tab;
    let src = sqlite3_src_list_single(
        p,
        &s.table,
        s.schema.as_deref(),
        s.alias.as_deref(),
        s.index_hint.as_ref(),
    )?;
    p.n_tab = n_tab0;
    sqlite3_update_impl(p, src, changes, p_where, on_error, None)
}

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
    let tab = src.a[0].p_tab.clone().expect("table");
    // A nested parse (DDL area) writes the schema tables.
    if p.nested == 0 {
        check_update_table(&tab)?;
    }
    if !tab.has_rowid() {
        // The program is ported (and matches EXPLAIN when compiled), but the
        // VM's OP_IdxInsert compares whole records, so the new PRIMARY KEY
        // entry would not replace the old one with the same key: keep
        // WITHOUT ROWID updates on the legacy engine until it compares the
        // nKeyField prefix like sqlite3BtreeInsert.
        return Err(Error::Unsupported("vm: UPDATE of a WITHOUT ROWID table"));
    }
    p.v.b_is_reader = false;
    // Triggers/FK area: sqlite3TriggersExist (the RETURNING trigger
    // included, also for an UPSERT's DO UPDATE). `change_names` is the
    // pChanges column list checkColumnOverlap compares.
    let change_names: Vec<String> = changes.iter().map(|c| c.0.clone()).collect();
    let (p_trigger, tmask) = super::trigger::sqlite3_triggers_exist(
        p,
        &tab,
        super::trigger::TK_UPDATE,
        Some(&change_names),
    );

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
        {
            let mut nc = NameContext {
                p_src_list: Some(&mut src),
                nc_flags: 0,
            };
            sqlite3_resolve_expr_names(p, &mut nc, e)?;
        }
        match tab.column_index(name) {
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
                    let msg = format!("no such column: {name}");
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
            }
        }
    }
    let chng_key = chng_rowid || chng_pk;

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

    // The SET expressions are not used inside the WHERE loop.
    src.a[0].col_used = 0;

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

    p.begin_write_operation(p_trigger.is_some() || has_fk != 0, 0);

    // Allocate the required registers. regRowSet and aRegIdx[nAllIdx] share
    // a register until the two-pass algorithm needs its own.
    let reg_row_set = a_reg_idx[n_idx];
    p.n_mem += 1;
    let reg_old_rowid = p.n_mem;
    let mut reg_new_rowid = reg_old_rowid;
    let mut reg_old = 0;
    if chng_pk || p_trigger.is_some() || has_fk != 0 {
        reg_old = p.n_mem + 1;
        p.n_mem += n_col as i32;
    }
    if chng_key || p_trigger.is_some() || has_fk != 0 {
        p.n_mem += 1;
        reg_new_rowid = p.n_mem;
    }
    let reg_new = p.n_mem + 1;
    p.n_mem += n_col as i32;

    // Resolve the WHERE clause.
    if let Some(w) = &mut p_where {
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

    let label_break = p.make_label();
    let mut label_continue = label_break;

    let mut i_eph = 0;
    let mut addr_open = 0;
    let mut i_pk = 0;
    let mut n_pk = 0;
    let mut reg_key = 0;
    let mut n_key = 0;
    if tab.has_rowid() {
        p.v.add_op3(OP_Null, 0, reg_row_set, reg_old_rowid);
        i_eph = p.n_tab;
        p.n_tab += 1;
        addr_open = p.v.add_op3(OP_OpenEphemeral, i_eph, 0, reg_row_set);
    } else {
        let k = pk.as_ref().expect("PRIMARY KEY");
        n_pk = k.n_key_col as i32;
        i_pk = p.n_mem + 1;
        p.n_mem += n_pk;
        p.n_mem += 1;
        reg_key = p.n_mem;
        if p_upsert.is_none() {
            let n_eph_col = n_pk;
            i_eph = p.n_tab;
            p.n_tab += 1;
            p.v.add_op3(OP_Null, 0, i_pk, i_pk + n_pk - 1);
            addr_open = p.v.add_op2(OP_OpenEphemeral, i_eph, n_eph_col);
            let mut ki = sqlite3_key_info_of_index(k)?;
            ki.n_all_field = n_eph_col as u16;
            p.v.append_p4(P4::KeyInfo(Rc::new(ki)));
        }
    }

    let mut w = None;
    let mut e_one_pass;
    let mut ai_cur_one_pass = [-1, -1];
    let mut b_finish_seek;
    if p_upsert.is_some() {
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

    if tab.has_rowid() {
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
            let aff = sqlite3_index_affinity_str(&tab, k);
            p.v.add_op4(OP_MakeRecord, i_pk, n_pk, reg_key, P4::Dynamic(aff));
            p.v.add_op4_int(OP_IdxInsert, i_eph, reg_key, i_pk, n_pk);
        }
    }

    let mut addr_top = 0;
    if p_upsert.is_none() {
        if e_one_pass != ONEPASS_MULTI {
            sqlite3_where_end(p, w.take().expect("where"))?;
        }

        // Open every index that needs updating.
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
        } else if pk.is_some() {
            label_continue = p.make_label();
            p.v.add_op2(OP_Rewind, i_eph, label_break);
            addr_top = p.v.current_addr();
            p.v.add_op2(OP_RowData, i_eph, reg_key);
            p.v.add_op4_int(OP_NotFound, i_data_cur, label_continue, reg_key, 0);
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
        let e = changes[i].1.clone();
        sqlite3_expr_code(p, &e, reg_new_rowid)?;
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
                let e = changes[j as usize].1.clone();
                sqlite3_expr_code(p, &e, k)?;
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
        sqlite3_autoincrement_end(p);
    }
    Ok(())
}
