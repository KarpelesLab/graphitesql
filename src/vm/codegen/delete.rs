//! DELETE code generation (delete.c): `sqlite3DeleteFrom` for rowid tables
//! (truncate optimization and the one-pass WHERE loop), plus
//! `sqlite3GenerateRowDelete`, `sqlite3GenerateRowIndexDelete` and
//! `sqlite3GenerateIndexKey`, which UPDATE shares.
//!
//! Not ported yet (`Unsupported`): triggers, foreign keys, `RETURNING`,
//! `ORDER BY`/`LIMIT`, the two-pass (RowSet) path, WITHOUT ROWID tables.

use super::Parse;
use super::build::*;
use super::expr::*;
use super::insert::{check_dml_table, sqlite3_open_table_and_indices};
use super::resolve::{NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::*;
use crate::vm::schema::*;
use crate::vm::vdbe::*;
use alloc::rc::Rc;
use alloc::vec;

/// `sqlite3ExprCodeLoadIndexColumn` (no expression columns).
fn expr_code_load_index_column(
    p: &mut Parse,
    idx: &Index,
    tab: &Table,
    i_tab_cur: i32,
    i_idx_col: usize,
    reg_out: i32,
) -> Result<()> {
    let i_tab_col = idx.ai_column[i_idx_col];
    if i_tab_col < -1 {
        return Err(Error::Unsupported("vm: expression indexes"));
    }
    sqlite3_expr_code_get_column_of_table(p, tab, i_tab_cur, i_tab_col as i32, reg_out)
}

/// `sqlite3GenerateIndexKey`: returns the first register of the key.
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
        return Err(Error::Unsupported("vm: partial indexes"));
    }
    let n_col = if prefix_only && idx.uniq_not_null {
        idx.n_key_col
    } else {
        idx.n_column
    } as i32;
    let reg_base = p.get_temp_range(n_col);
    let p_prior = p_prior.filter(|_| reg_base == reg_prior);
    for j in 0..n_col as usize {
        if let Some(pr) = p_prior
            && pr.ai_column.get(j) == Some(&idx.ai_column[j])
            && idx.ai_column[j] != -2
        {
            continue;
        }
        expr_code_load_index_column(p, idx, tab, i_data_cur, j, reg_base + j as i32)?;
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
    for (i, idx) in tab.p_index.iter().enumerate() {
        if let Some(a) = a_reg_idx
            && a[i] == 0
        {
            continue;
        }
        if i_idx_cur + i as i32 == i_idx_no_seek {
            continue;
        }
        r1 = sqlite3_generate_index_key(p, idx, tab, i_data_cur, 0, true, p_prior.as_deref(), r1)?;
        p.v.add_op3(OP_IdxDelete, i_idx_cur + i as i32, r1, 0);
        let addr = p.v.current_addr() - 1;
        p.v.change_p4(addr, P4::Index(idx.clone()));
        let n = if idx.uniq_not_null {
            idx.n_key_col
        } else {
            idx.n_column
        };
        p.v.change_p5(n);
        p_prior = Some(idx.clone());
    }
    Ok(())
}

/// `sqlite3GenerateRowDelete` (no triggers, no foreign keys).
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_generate_row_delete(
    p: &mut Parse,
    tab: &Rc<Table>,
    i_data_cur: i32,
    i_idx_cur: i32,
    i_pk: i32,
    n_pk: i32,
    count: bool,
    e_mode: u8,
    i_idx_no_seek: i32,
) -> Result<()> {
    let i_label = p.make_label();
    if e_mode == ONEPASS_OFF {
        p.v.add_op4_int(OP_NotExists, i_data_cur, i_label, i_pk, n_pk);
    }
    sqlite3_generate_row_index_delete(p, tab, i_data_cur, i_idx_cur, None, i_idx_no_seek)?;
    p.v.add_op2(
        OP_Delete,
        i_data_cur,
        if count { OPFLAG_NCHANGE as i32 } else { 0 },
    );
    p.v.append_p4(P4::Table(tab.clone()));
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
    p.resolve_label(i_label);
    Ok(())
}

/// `sqlite3DeleteFrom`.
pub fn sqlite3_delete_from(p: &mut Parse, s: &ast::Delete) -> Result<()> {
    if !s.ctes.is_empty()
        || !s.returning.is_empty()
        || !s.order_by.is_empty()
        || s.limit.is_some()
        || s.offset.is_some()
    {
        return Err(Error::Unsupported("vm: DELETE clause not ported"));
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

    let i_tab_cur = p.n_tab;
    p.n_tab += 1;
    src.a[0].i_cursor = i_tab_cur;
    let n_idx = tab.p_index.len() as i32;
    p.n_tab += n_idx;
    p.begin_write_operation(false, 0);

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

    if p_where.is_none() {
        // The truncate optimization.
        p.v.add_op4(OP_Clear, tab.tnum as i32, 0, -1, P4::Static(""));
        let addr = p.v.current_addr() - 1;
        p.v.change_p4(addr, P4::Dynamic(tab.name.as_bytes().to_vec()));
        for idx in &tab.p_index {
            p.v.add_op2(OP_Clear, idx.tnum as i32, 0);
        }
        return Ok(());
    }

    let wcf = WHERE_ONEPASS_DESIRED | WHERE_DUPLICATES_OK | WHERE_ONEPASS_MULTIROW;
    p.n_mem += 1;
    let i_row_set = p.n_mem;
    p.v.add_op2(OP_Null, 0, i_row_set);
    let w = sqlite3_where_begin(p, &src, p_where.as_ref(), wcf, i_tab_cur + 1)?;
    let (e_one_pass, ai_cur_one_pass) = w.ok_one_pass();
    if e_one_pass == ONEPASS_OFF {
        return Err(Error::Unsupported("vm: two-pass DELETE"));
    }
    if e_one_pass != ONEPASS_SINGLE {
        p.multi_write();
    }
    if w.uses_deferred_seek() {
        p.v.add_op1(OP_FinishSeek, i_tab_cur);
    }
    p.n_mem += 1;
    let i_key = p.n_mem;
    sqlite3_expr_code_get_column_of_table(p, &tab, i_tab_cur, -1, i_key)?;
    let n_key = 1;
    let mut a_to_open = vec![true; n_idx as usize + 1];
    if ai_cur_one_pass[0] >= 0 {
        a_to_open[(ai_cur_one_pass[0] - i_tab_cur) as usize] = false;
    }
    if ai_cur_one_pass[1] >= 0 {
        a_to_open[(ai_cur_one_pass[1] - i_tab_cur) as usize] = false;
    }
    let addr_bypass = p.make_label();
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
        Some(&a_to_open),
    )?;
    if e_one_pass == ONEPASS_MULTI {
        p.v.jump_here_or_pop_inst(i_addr_once);
    }
    if a_to_open[(i_data_cur - i_tab_cur) as usize] {
        p.v.add_op4_int(OP_NotFound, i_data_cur, addr_bypass, i_key, n_key);
    }
    sqlite3_generate_row_delete(
        p,
        &tab,
        i_data_cur,
        i_idx_cur,
        i_key,
        n_key,
        true,
        e_one_pass,
        ai_cur_one_pass[1],
    )?;
    p.resolve_label(addr_bypass);
    sqlite3_where_end(p, w)?;
    Ok(())
}
