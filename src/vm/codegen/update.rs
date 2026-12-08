//! UPDATE code generation (update.c): `sqlite3Update` for rowid tables —
//! the one-pass WHERE loop (single and multi-row), the two-pass loop over
//! an ephemeral table of rowids, rowid-changing updates (`chngRowid`),
//! `UPDATE OR <conflict>`, and index maintenance limited to the indexes
//! whose columns (or partial-index WHERE clause) change. The oracle is
//! built with `SQLITE_ENABLE_PREUPDATE_HOOK`, so the old row is "deleted"
//! with an `OP_Delete … OPFLAG_ISNOOP` before the new record is inserted
//! (a real delete when the rowid changes).
//!
//! The oracle has no `SQLITE_ENABLE_UPDATE_DELETE_LIMIT`, so `UPDATE …
//! ORDER BY/LIMIT` is a syntax error there; the VM declines it.
//!
//! Not ported yet (`Unsupported`): `UPDATE … FROM` (`updateFromSelect`,
//! needs joins in select.c), row-value assignments, triggers, foreign keys,
//! `RETURNING`, `WITH`, REPLACE conflict resolution (needs
//! `sqlite3GenerateConstraintChecks`' `pbMayReplace`), generated columns,
//! STRICT and CHECK tables, and changed partial/expression indexes (their
//! constraint checks live in insert.c), WITHOUT ROWID tables, views.

use super::Parse;
use super::build::*;
use super::delete::{XN_EXPR, index_self_expr, sqlite3_generate_row_index_delete};
use super::expr::*;
use super::insert::*;
use super::is_rowid_name;
use super::resolve::{NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::*;
use crate::vm::schema::*;
use crate::vm::vdbe::*;
use alloc::format;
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
    if !tab.has_rowid()
        || tab.tab_flags & (TF_STRICT | TF_HAS_GENERATED) != 0
        || !tab.checks.is_empty()
        || tab.has_fkeys
    {
        return Err(Error::Unsupported("vm: UPDATE table shape not ported"));
    }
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
    let e = index_self_expr(p, tab, ae, -1)?;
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
    let e = index_self_expr(p, tab, w, -1)?;
    Ok(sqlite3_expr_references_updated_column(
        &e, a_x_ref, chng_rowid,
    ))
}

/// `sqlite3Update`.
pub fn sqlite3_update(p: &mut Parse, s: &ast::Update) -> Result<()> {
    if !s.ctes.is_empty()
        || !s.row_assignments.is_empty()
        || s.from.is_some()
        || !s.returning.is_empty()
    {
        return Err(Error::Unsupported("vm: UPDATE clause not ported"));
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
    let mut changes: Vec<(alloc::string::String, Expr)> = Vec::new();
    for (name, e) in &s.assignments {
        changes.push((name.clone(), expr_from_ast(e, &mut p.vars)?));
    }
    let mut p_where = match &s.where_clause {
        Some(w) => Some(expr_from_ast(w, &mut p.vars)?),
        None => None,
    };
    let mut src = sqlite3_src_list_single(
        p,
        &s.table,
        s.schema.as_deref(),
        s.alias.as_deref(),
        s.index_hint.as_ref(),
    )?;
    p.n_tab = 0;
    let tab = src.a[0].p_tab.clone().expect("table");
    check_update_table(&tab)?;
    p.v.b_is_reader = false;

    // Allocate cursors for the table and for all indices.
    let i_base_cur = p.n_tab;
    let i_data_cur = i_base_cur;
    p.n_tab += 1;
    let i_idx_cur = i_data_cur + 1;
    let n_idx = tab.p_index.len();
    p.n_tab += n_idx as i32;
    src.a[0].i_cursor = i_data_cur;

    let n_col = tab.n_col() as usize;
    let mut a_x_ref: Vec<i32> = vec![-1; n_col];
    let mut a_to_open = vec![true; n_idx + 1];

    // Resolve the SET expressions; find the column each one changes.
    let mut chng_rowid = false;
    let mut i_rowid_expr: Option<usize> = None;
    for (i, (name, e)) in changes.iter_mut().enumerate() {
        {
            let mut nc = NameContext {
                p_src_list: Some(&mut src),
                nc_flags: 0,
            };
            sqlite3_resolve_expr_names(p, &mut nc, e)?;
        }
        match tab.column_index(name) {
            Some(j) => {
                if j as i16 == tab.i_pkey {
                    chng_rowid = true;
                    i_rowid_expr = Some(i);
                }
                a_x_ref[j] = i as i32;
            }
            None => {
                if is_rowid_name(name) {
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
    // No WITHOUT ROWID tables, so chngPk is always 0.
    let chng_key = chng_rowid;

    // The SET expressions are not used inside the WHERE loop.
    src.a[0].col_used = 0;

    // Registers for the indexes that change.
    let mut b_replace = on_error == OE_REPLACE;
    let mut a_reg_idx: Vec<i32> = Vec::with_capacity(n_idx + 1);
    for (n, idx) in tab.p_index.iter().enumerate() {
        let mut reg = 0;
        if chng_key || index_where_clause_might_change(p, &tab, idx, &a_x_ref, chng_rowid)? {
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
        } else if idx.p_part_idx_where.is_some() || idx.b_has_expr {
            // The constraint checks of insert.rs do not handle these yet.
            return Err(Error::Unsupported(
                "vm: UPDATE of a partial/expression index",
            ));
        }
        a_reg_idx.push(reg);
    }
    p.n_mem += 1;
    a_reg_idx.push(p.n_mem); // the register storing the table record
    if b_replace {
        // REPLACE may delete rows from any index: open them all.
        a_to_open.iter_mut().for_each(|x| *x = true);
    }

    p.begin_write_operation(false, 0);

    // Allocate the required registers. regRowSet and aRegIdx[nAllIdx] share
    // a register until the two-pass algorithm needs its own.
    let reg_row_set = a_reg_idx[n_idx];
    p.n_mem += 1;
    let reg_old_rowid = p.n_mem;
    let mut reg_new_rowid = reg_old_rowid;
    if chng_key {
        p.n_mem += 1;
        reg_new_rowid = p.n_mem;
    }
    let reg_new = p.n_mem + 1;
    p.n_mem += n_col as i32;

    // Resolve the WHERE clause.
    if let Some(w) = &mut p_where {
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: 0,
        };
        sqlite3_resolve_expr_names(p, &mut nc, w)?;
    }

    let label_break = p.make_label();
    let mut label_continue = label_break;

    p.v.add_op3(OP_Null, 0, reg_row_set, reg_old_rowid);
    let i_eph = p.n_tab;
    p.n_tab += 1;
    let addr_open = p.v.add_op3(OP_OpenEphemeral, i_eph, 0, reg_row_set);

    // Begin the database scan. A multi-row one-pass strategy is not
    // considered when something might disrupt the scan cursor: the rowid
    // changes, REPLACE handlers, or subqueries in the WHERE clause.
    let mut flags = WHERE_ONEPASS_DESIRED;
    if !chng_key && !b_replace && !p_where.as_ref().is_some_and(|w| w.has(EP_Subquery)) {
        flags |= WHERE_ONEPASS_MULTIROW;
    }
    let w = sqlite3_where_begin(
        p,
        &src,
        p_where.as_ref(),
        None,
        None,
        None,
        flags,
        i_idx_cur,
    )?;
    // A one-pass strategy that might update more than one row may not be
    // used if any column of the index used for the scan is being updated.
    let (mut e_one_pass, ai_cur_one_pass) = w.ok_one_pass();
    let mut b_finish_seek = w.uses_deferred_seek();
    if e_one_pass != ONEPASS_SINGLE {
        p.multi_write();
        if e_one_pass == ONEPASS_MULTI {
            let i_cur = ai_cur_one_pass[1];
            if i_cur >= 0 && i_cur != i_data_cur && a_to_open[(i_cur - i_base_cur) as usize] {
                e_one_pass = ONEPASS_OFF;
            }
        }
    }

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

    let mut w = Some(w);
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
    let addr_once =
        if e_one_pass == ONEPASS_MULTI && (n_idx as i32 - i32::from(ai_cur_one_pass[1] >= 0)) > 0 {
            p.v.add_op0(OP_Once)
        } else {
            0
        };
    sqlite3_open_table_and_indices(p, &tab, OP_OpenWrite, 0, i_base_cur, Some(&a_to_open))?;
    if addr_once != 0 {
        p.v.jump_here_or_pop_inst(addr_once);
    }

    // Top of the update loop.
    let mut addr_top = 0;
    if e_one_pass != ONEPASS_OFF {
        if ai_cur_one_pass[0] != i_data_cur && ai_cur_one_pass[1] != i_data_cur {
            // Only a WITHOUT ROWID table gets here (pPk != 0).
            return Err(Error::Unsupported("vm: WITHOUT ROWID UPDATE"));
        }
        if e_one_pass != ONEPASS_SINGLE {
            label_continue = p.make_label();
        }
        p.v.add_op2(OP_IsNull, reg_old_rowid, label_break);
    } else {
        p.v.add_op2(OP_Rewind, i_eph, label_break);
        label_continue = p.make_label();
        addr_top = p.v.add_op2(OP_Rowid, i_eph, reg_old_rowid);
        p.v.add_op3(OP_NotExists, i_data_cur, label_continue, reg_old_rowid);
    }

    // The new rowid, when it changes.
    if chng_rowid {
        let i = i_rowid_expr.expect("rowid assignment");
        let e = changes[i].1.clone();
        sqlite3_expr_code(p, &e, reg_new_rowid)?;
        p.v.add_op1(OP_MustBeInt, reg_new_rowid);
        p.may_abort();
    }

    // The new row's content.
    for (i, (&j, k)) in a_x_ref.iter().zip(reg_new..).enumerate() {
        if i as i16 == tab.i_pkey {
            p.v.add_op2(OP_Null, 0, k);
        } else if j >= 0 {
            let e = changes[j as usize].1.clone();
            sqlite3_expr_code(p, &e, k)?;
        } else {
            sqlite3_expr_code_get_column_of_table(p, &tab, i_data_cur, i as i32, k)?;
            b_finish_seek = false;
        }
    }

    // Constraint checks.
    if b_replace {
        // C reads back `bReplace` from sqlite3GenerateConstraintChecks'
        // pbMayReplace; the insert.rs port does not report it yet.
        return Err(Error::Unsupported("vm: REPLACE in UPDATE"));
    }
    sqlite3_generate_constraint_checks(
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
        Some(&a_x_ref),
    )?;
    // The constraint checks may have moved cursor iDataCur: reseek it.
    if b_replace || chng_key {
        p.v.add_op3(OP_NotExists, i_data_cur, label_continue, reg_old_rowid);
    }

    // Delete the index entries of the current record.
    sqlite3_generate_row_index_delete(p, &tab, i_data_cur, i_idx_cur, Some(&a_reg_idx), -1)?;
    if b_finish_seek {
        p.v.add_op1(OP_FinishSeek, i_data_cur);
    }
    // Delete the old record when the rowid changes; otherwise a no-op
    // OP_Delete invokes the pre-update hook.
    p.v.add_op3(
        OP_Delete,
        i_data_cur,
        (OPFLAG_ISUPDATE | if chng_key { 0 } else { OPFLAG_ISNOOP }) as i32,
        reg_new_rowid,
    );
    if e_one_pass == ONEPASS_MULTI {
        p.v.change_p5(OPFLAG_SAVEPOSITION);
    }
    p.v.append_p4(P4::Table(tab.clone()));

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
    Ok(())
}
