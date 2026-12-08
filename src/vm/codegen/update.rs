//! UPDATE code generation (update.c): `sqlite3Update` for rowid tables with
//! the one-pass WHERE loop. The oracle is built with
//! `SQLITE_ENABLE_PREUPDATE_HOOK`, so the row is "deleted" with an
//! `OP_Delete … OPFLAG_ISNOOP` before the new record is inserted.
//!
//! Not ported yet (`Unsupported`): `UPDATE … FROM`, row-value assignments,
//! triggers, foreign keys, `RETURNING`, `ORDER BY`/`LIMIT`, REPLACE,
//! rowid changes, and the two-pass (ephemeral table) path.

use super::Parse;
use super::build::*;
use super::delete::sqlite3_generate_row_index_delete;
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

/// `sqlite3Update`.
pub fn sqlite3_update(p: &mut Parse, s: &ast::Update) -> Result<()> {
    if !s.ctes.is_empty()
        || !s.row_assignments.is_empty()
        || s.from.is_some()
        || !s.returning.is_empty()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
        || s.on_conflict_explicit
    {
        return Err(Error::Unsupported("vm: UPDATE clause not ported"));
    }
    let on_error = OE_DEFAULT;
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
    check_dml_table(&tab)?;
    p.v.b_is_reader = false;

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
    let mut chng_rowid = false;
    for (i, (name, e)) in changes.iter_mut().enumerate() {
        {
            let mut nc = NameContext {
                p_src_list: Some(&mut src),
                nc_flags: 0,
            };
            sqlite3_resolve_expr_names(p, &mut nc, e)?;
        }
        if e.has(EP_HasFunc | EP_Subquery) {
            return Err(Error::Unsupported("vm: functions / subqueries"));
        }
        match tab.column_index(name) {
            Some(j) => {
                if j as i16 == tab.i_pkey {
                    chng_rowid = true;
                }
                a_x_ref[j] = i as i32;
            }
            None => {
                if is_rowid_name(name) {
                    chng_rowid = true;
                } else {
                    return Err(Error::Error(format!("no such column: {name}")));
                }
            }
        }
    }
    if chng_rowid {
        return Err(Error::Unsupported("vm: UPDATE of the rowid"));
    }
    let chng_key = false;
    src.a[0].col_used = 0;

    // Registers for the indexes that change.
    let mut a_reg_idx: Vec<i32> = Vec::with_capacity(n_idx + 1);
    for (n, idx) in tab.p_index.iter().enumerate() {
        let mut reg = 0;
        for i in 0..idx.n_key_col as usize {
            let c = idx.ai_column[i];
            if c < -1 {
                return Err(Error::Unsupported("vm: expression indexes"));
            }
            if c >= 0 && a_x_ref[c as usize] >= 0 {
                p.n_mem += 1;
                reg = p.n_mem;
                p.n_mem += idx.n_column as i32;
                if idx.on_error == OE_REPLACE {
                    return Err(Error::Unsupported("vm: REPLACE indexes"));
                }
                break;
            }
        }
        if reg == 0 {
            a_to_open[n + 1] = false;
        }
        a_reg_idx.push(reg);
    }
    p.n_mem += 1;
    a_reg_idx.push(p.n_mem);
    p.begin_write_operation(false, 0);
    let reg_row_set = a_reg_idx[n_idx];
    p.n_mem += 1;
    let reg_old_rowid = p.n_mem;
    let reg_new_rowid = reg_old_rowid;
    let reg_new = p.n_mem + 1;
    p.n_mem += n_col as i32;

    if let Some(w) = &mut p_where {
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: 0,
        };
        sqlite3_resolve_expr_names(p, &mut nc, w)?;
        if w.has(EP_HasFunc | EP_Subquery) {
            return Err(Error::Unsupported("vm: functions / subqueries"));
        }
    }
    let label_break = p.make_label();
    let mut label_continue = label_break;
    p.v.add_op3(OP_Null, 0, reg_row_set, reg_old_rowid);
    let i_eph = p.n_tab;
    p.n_tab += 1;
    let addr_open = p.v.add_op3(OP_OpenEphemeral, i_eph, 0, reg_row_set);

    let flags = WHERE_ONEPASS_DESIRED | WHERE_ONEPASS_MULTIROW;
    let w = sqlite3_where_begin(p, &src, p_where.as_ref(), flags, i_idx_cur)?;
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
    if e_one_pass == ONEPASS_OFF {
        return Err(Error::Unsupported("vm: two-pass UPDATE"));
    }
    p.v.add_op2(OP_Rowid, i_data_cur, reg_old_rowid);
    p.v.change_to_noop(addr_open);
    let mut w = Some(w);
    if e_one_pass != ONEPASS_MULTI {
        sqlite3_where_end(p, w.take().expect("where"))?;
    }
    if ai_cur_one_pass[0] >= 0 {
        a_to_open[(ai_cur_one_pass[0] - i_base_cur) as usize] = false;
    }
    if ai_cur_one_pass[1] >= 0 {
        a_to_open[(ai_cur_one_pass[1] - i_base_cur) as usize] = false;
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
    if ai_cur_one_pass[0] != i_data_cur && ai_cur_one_pass[1] != i_data_cur {
        p.v.add_op4_int(OP_NotFound, i_data_cur, label_break, 0, 0);
    }
    if e_one_pass != ONEPASS_SINGLE {
        label_continue = p.make_label();
    }
    p.v.add_op2(OP_IsNull, reg_old_rowid, label_break);

    // The new row.
    for (i, (&j, k)) in a_x_ref.iter().zip(reg_new..).enumerate() {
        if i as i16 == tab.i_pkey {
            p.v.add_op2(OP_Null, 0, k);
        } else {
            if j >= 0 {
                let e = changes[j as usize].1.clone();
                sqlite3_expr_code(p, &e, k)?;
            } else {
                sqlite3_expr_code_get_column_of_table(p, &tab, i_data_cur, i as i32, k)?;
                b_finish_seek = false;
            }
        }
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
    sqlite3_generate_row_index_delete(p, &tab, i_data_cur, i_idx_cur, Some(&a_reg_idx), -1)?;
    if b_finish_seek {
        p.v.add_op1(OP_FinishSeek, i_data_cur);
    }
    p.v.add_op3(
        OP_Delete,
        i_data_cur,
        (OPFLAG_ISUPDATE | OPFLAG_ISNOOP) as i32,
        reg_new_rowid,
    );
    if e_one_pass == ONEPASS_MULTI {
        p.v.change_p5(OPFLAG_SAVEPOSITION);
    }
    p.v.append_p4(P4::Table(tab.clone()));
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
    if e_one_pass == ONEPASS_MULTI {
        p.resolve_label(label_continue);
        sqlite3_where_end(p, w.take().expect("where"))?;
    }
    p.resolve_label(label_break);
    Ok(())
}
