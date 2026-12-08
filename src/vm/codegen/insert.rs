//! INSERT code generation (insert.c): `sqlite3Insert` for a single-row
//! `VALUES` list (or `DEFAULT VALUES`) into a rowid table, with
//! `sqlite3GenerateConstraintChecks` and `sqlite3CompleteInsertion`.
//!
//! Not ported yet (`Unsupported`): `INSERT … SELECT`, multi-row `VALUES`
//! (SQLite's `sqlite3MultiValues` co-routine), UPSERT, `RETURNING`, explicit
//! `OR <conflict>` clauses, REPLACE resolution, triggers, foreign keys,
//! AUTOINCREMENT, CHECK constraints, STRICT tables.

use super::Parse;
use super::build::*;
use super::expr::*;
use super::is_rowid_name;
use super::resolve::{NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::*;
use alloc::format;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

/// `SQLITE_CONSTRAINT_CHECK`.
pub const SQLITE_CONSTRAINT_CHECK: i32 = 19 | (1 << 8);
/// `SQLITE_CONSTRAINT_NOTNULL`.
pub const SQLITE_CONSTRAINT_NOTNULL: i32 = 19 | (5 << 8);
/// `SQLITE_CONSTRAINT_PRIMARYKEY`.
pub const SQLITE_CONSTRAINT_PRIMARYKEY: i32 = 19 | (6 << 8);
/// `SQLITE_CONSTRAINT_UNIQUE`.
pub const SQLITE_CONSTRAINT_UNIQUE: i32 = 19 | (8 << 8);
/// `SQLITE_CONSTRAINT_ROWID`.
pub const SQLITE_CONSTRAINT_ROWID: i32 = 19 | (10 << 8);
/// `P5_ConstraintNotNull`.
pub const P5_ConstraintNotNull: u16 = 1;
/// `P5_ConstraintUnique`.
pub const P5_ConstraintUnique: u16 = 2;

/// The table shapes the DML compilers handle.
pub fn check_dml_table(tab: &Table) -> Result<()> {
    if !tab.has_rowid()
        || tab.tab_flags & (TF_STRICT | TF_AUTOINCREMENT | TF_HAS_GENERATED) != 0
        || !tab.checks.is_empty()
        || tab.has_fkeys
        || tab
            .p_index
            .iter()
            .any(|i| i.p_part_idx_where.is_some() || i.b_has_expr)
    {
        return Err(Error::Unsupported("vm: DML table shape not ported"));
    }
    if tab.name.len() >= 7 && tab.name[..7].eq_ignore_ascii_case("sqlite_") {
        return Err(Error::Unsupported("vm: DML on internal tables"));
    }
    Ok(())
}

/// `sqlite3HaltConstraint`.
pub fn sqlite3_halt_constraint(p: &mut Parse, err_code: i32, on_error: u8, msg: &str, p5: u16) {
    if on_error == OE_ABORT {
        p.may_abort();
    }
    p.v.add_op4(
        OP_Halt,
        err_code,
        on_error as i32,
        0,
        P4::Dynamic(msg.as_bytes().to_vec()),
    );
    p.v.change_p5(p5);
}

/// `sqlite3UniqueConstraint`.
pub fn sqlite3_unique_constraint(p: &mut Parse, on_error: u8, tab: &Table, idx: &Index) {
    let mut msg = alloc::string::String::new();
    for j in 0..idx.n_key_col as usize {
        if j > 0 {
            msg.push_str(", ");
        }
        msg.push_str(&tab.name);
        msg.push('.');
        msg.push_str(&tab.a_col[idx.ai_column[j] as usize].name);
    }
    let code = if idx.is_primary_key() {
        SQLITE_CONSTRAINT_PRIMARYKEY
    } else {
        SQLITE_CONSTRAINT_UNIQUE
    };
    sqlite3_halt_constraint(p, code, on_error, &msg, P5_ConstraintUnique);
}

/// `sqlite3RowidConstraint`.
pub fn sqlite3_rowid_constraint(p: &mut Parse, on_error: u8, tab: &Table) {
    let (msg, rc) = if tab.i_pkey >= 0 {
        (
            format!("{}.{}", tab.name, tab.a_col[tab.i_pkey as usize].name),
            SQLITE_CONSTRAINT_PRIMARYKEY,
        )
    } else {
        (format!("{}.rowid", tab.name), SQLITE_CONSTRAINT_ROWID)
    };
    sqlite3_halt_constraint(p, rc, on_error, &msg, P5_ConstraintUnique);
}

/// `sqlite3TableAffinity`: `i_reg == 0` sets the P4 of the preceding
/// `OP_MakeRecord`.
pub fn sqlite3_table_affinity(p: &mut Parse, tab: &Table, i_reg: i32) {
    let z = sqlite3_table_affinity_str(tab);
    if z.is_empty() {
        return;
    }
    if i_reg != 0 {
        let n = z.len() as i32;
        add_affinity_op(p, OP_Affinity, i_reg, n, 0, &z);
        p.v.change_p5(1);
    } else {
        let addr = p.v.current_addr() - 1;
        p.v.change_p4(addr, P4::Dynamic(z));
    }
}

/// `sqlite3OpenTableAndIndices` (`a_to_open[0]` is the table, then one
/// entry per index; `None` opens all): returns
/// `(nIdx, iDataCur, iIdxCur)`.
pub fn sqlite3_open_table_and_indices(
    p: &mut Parse,
    tab: &Table,
    op: u8,
    p5: u16,
    i_base: i32,
    a_to_open: Option<&[bool]>,
) -> Result<(i32, i32, i32)> {
    let mut i_base = if i_base < 0 { p.n_tab } else { i_base };
    let i_data_cur = i_base;
    i_base += 1;
    if a_to_open.is_none_or(|a| a[0]) {
        sqlite3_open_table(p, i_data_cur, 0, tab, op);
    }
    let i_idx_cur = i_base;
    let mut n = 0;
    for (i, ix) in tab.p_index.iter().enumerate() {
        let c = i_base;
        i_base += 1;
        if a_to_open.is_none_or(|a| a[i + 1]) {
            p.v.add_op3(op, c, ix.tnum as i32, 0);
            sqlite3_vdbe_set_p4_key_info(p, ix)?;
            p.v.change_p5(p5);
            p.v.comment(ix.name.clone());
        }
        n += 1;
    }
    if i_base > p.n_tab {
        p.n_tab = i_base;
    }
    Ok((n, i_data_cur, i_idx_cur))
}

/// `sqlite3GenerateConstraintChecks` for the ported subset (no REPLACE, no
/// upsert, no CHECK, no triggers). `a_reg_idx[i] == 0` skips index `i`;
/// `a_reg_idx[nIdx]` receives the table record. `ai_chng` (UPDATE) marks
/// unchanged columns with a negative entry.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_generate_constraint_checks(
    p: &mut Parse,
    tab: &Table,
    a_reg_idx: &[i32],
    i_data_cur: i32,
    i_idx_cur: i32,
    reg_new_data: i32,
    reg_old_data: i32,
    pk_chng: bool,
    override_error: u8,
    ignore_dest: i32,
    ai_chng: Option<&[i32]>,
) -> Result<()> {
    let is_update = reg_old_data != 0;
    let mut b_affinity_done = false;
    // NOT NULL constraints.
    for (i, col) in tab.a_col.iter().enumerate() {
        let mut on_error = col.not_null;
        if on_error == OE_NONE || i as i16 == tab.i_pkey {
            continue;
        }
        if let Some(ch) = ai_chng
            && ch[i] < 0
        {
            continue;
        }
        if override_error != OE_DEFAULT {
            on_error = override_error;
        } else if on_error == OE_DEFAULT {
            on_error = OE_ABORT;
        }
        let i_reg = i as i32 + reg_new_data + 1;
        match on_error {
            OE_ABORT | OE_ROLLBACK | OE_FAIL => {
                if on_error == OE_ABORT {
                    p.may_abort();
                }
                p.v.add_op3(
                    OP_HaltIfNull,
                    SQLITE_CONSTRAINT_NOTNULL,
                    on_error as i32,
                    i_reg,
                );
                p.v.append_p4(P4::Dynamic(
                    format!("{}.{}", tab.name, col.name).into_bytes(),
                ));
                p.v.change_p5(P5_ConstraintNotNull);
            }
            OE_IGNORE => {
                p.v.add_op2(OP_IsNull, i_reg, ignore_dest);
            }
            _ => return Err(Error::Unsupported("vm: NOT NULL ON CONFLICT REPLACE")),
        }
    }
    // The rowid uniqueness check.
    if pk_chng {
        let addr_rowid_ok = p.make_label();
        let mut on_error = tab.key_conf;
        if override_error != OE_DEFAULT {
            on_error = override_error;
        } else if on_error == OE_DEFAULT {
            on_error = OE_ABORT;
        }
        if is_update {
            p.v.add_op3(OP_Eq, reg_new_data, addr_rowid_ok, reg_old_data);
            p.v.change_p5(SQLITE_NOTNULL as u16);
        }
        p.v.noop_comment("uniqueness check for ROWID");
        p.v.add_op3(OP_NotExists, i_data_cur, addr_rowid_ok, reg_new_data);
        match on_error {
            OE_ROLLBACK | OE_ABORT | OE_FAIL => sqlite3_rowid_constraint(p, on_error, tab),
            OE_IGNORE => {
                p.v.goto(ignore_dest);
            }
            OE_REPLACE => return Err(Error::Unsupported("vm: REPLACE conflict resolution")),
            _ => sqlite3_rowid_constraint(p, OE_ABORT, tab),
        }
        p.resolve_label(addr_rowid_ok);
    }
    // UNIQUE and index constraints.
    let mut ix = 0usize;
    while ix < tab.p_index.len() {
        let idx = tab.p_index[ix].clone();
        if a_reg_idx[ix] == 0 {
            ix += 1;
            continue;
        }
        let addr_unique_ok = p.make_label();
        if !b_affinity_done {
            sqlite3_table_affinity(p, tab, reg_new_data + 1);
            b_affinity_done = true;
        }
        p.v.noop_comment(format!("prep index {}", idx.name));
        let i_this_cur = i_idx_cur + ix as i32;
        let reg_idx = a_reg_idx[ix] + 1;
        for (i, &i_field) in idx.ai_column.iter().enumerate().take(idx.n_column as usize) {
            if i_field == -1 || i_field == tab.i_pkey {
                p.v.add_op2(OP_IntCopy, reg_new_data, reg_idx + i as i32);
                p.v.comment("rowid");
            } else if i_field >= 0 {
                let x = i_field as i32 + reg_new_data + 1;
                p.v.add_op2(OP_SCopy, x, reg_idx + i as i32);
                p.v.comment(tab.a_col[i_field as usize].name.clone());
            } else {
                return Err(Error::Unsupported("vm: expression indexes"));
            }
        }
        p.v.add_op3(OP_MakeRecord, reg_idx, idx.n_column as i32, a_reg_idx[ix]);
        p.v.comment(format!("for {}", idx.name));
        let mut on_error = idx.on_error;
        if on_error == OE_NONE {
            p.resolve_label(addr_unique_ok);
            ix += 1;
            continue;
        }
        if override_error != OE_DEFAULT {
            on_error = override_error;
        } else if on_error == OE_DEFAULT {
            on_error = OE_ABORT;
        }
        p.v.add_op4_int(
            OP_NoConflict,
            i_this_cur,
            addr_unique_ok,
            reg_idx,
            idx.n_key_col as i32,
        );
        let reg_r = p.get_temp_range(1);
        if is_update || on_error == OE_REPLACE {
            p.v.add_op2(OP_IdxRowid, i_this_cur, reg_r);
            if is_update {
                p.v.add_op3(OP_Eq, reg_r, addr_unique_ok, reg_old_data);
                p.v.change_p5(SQLITE_NOTNULL as u16);
            }
        }
        match on_error {
            OE_ROLLBACK | OE_ABORT | OE_FAIL => sqlite3_unique_constraint(p, on_error, tab, &idx),
            OE_IGNORE => {
                p.v.goto(ignore_dest);
            }
            _ => return Err(Error::Unsupported("vm: REPLACE conflict resolution")),
        }
        p.resolve_label(addr_unique_ok);
        p.release_temp_range(reg_r, 1);
        ix += 1;
    }
    let reg_rec = a_reg_idx[tab.p_index.len()];
    p.v.add_op3(OP_MakeRecord, reg_new_data + 1, tab.n_col(), reg_rec);
    if !b_affinity_done {
        sqlite3_table_affinity(p, tab, 0);
    }
    Ok(())
}

/// `sqlite3CompleteInsertion`.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_complete_insertion(
    p: &mut Parse,
    tab: &Rc<Table>,
    i_data_cur: i32,
    i_idx_cur: i32,
    reg_new_data: i32,
    a_reg_idx: &[i32],
    update_flags: u16,
    append_bias: bool,
    use_seek_result: bool,
) {
    let mut i = 0;
    for idx in &tab.p_index {
        if a_reg_idx[i] != 0 {
            let pik_flags = if use_seek_result {
                OPFLAG_USESEEKRESULT
            } else {
                0
            };
            let n = if idx.uniq_not_null {
                idx.n_key_col
            } else {
                idx.n_column
            };
            p.v.add_op4_int(
                OP_IdxInsert,
                i_idx_cur + i as i32,
                a_reg_idx[i],
                a_reg_idx[i] + 1,
                n as i32,
            );
            p.v.change_p5(pik_flags);
        }
        i += 1;
    }
    let mut pik_flags = OPFLAG_NCHANGE;
    pik_flags |= if update_flags != 0 {
        update_flags
    } else {
        OPFLAG_LASTROWID
    };
    if append_bias {
        pik_flags |= OPFLAG_APPEND;
    }
    if use_seek_result {
        pik_flags |= OPFLAG_USESEEKRESULT;
    }
    p.v.add_op3(OP_Insert, i_data_cur, a_reg_idx[i], reg_new_data);
    p.v.append_p4(P4::Table(tab.clone()));
    p.v.change_p5(pik_flags);
}

/// `sqlite3ColumnExpr`: the column's DEFAULT expression, if any.
pub fn sqlite3_column_expr(p: &mut Parse, tab: &Table, i: usize) -> Result<Option<Expr>> {
    match &tab.a_col[i].default {
        None => Ok(None),
        Some(d) => {
            let n_var = p.vars.n_var;
            let e = expr_from_ast(d, &mut p.vars)?;
            if p.vars.n_var != n_var {
                return Err(Error::Unsupported("vm: parameters in DEFAULT"));
            }
            if e.has(EP_HasFunc | EP_Subquery) {
                return Err(Error::Unsupported("vm: non-constant DEFAULT"));
            }
            Ok(Some(e))
        }
    }
}

/// `sqlite3ExprCodeFactorable` of an optional expression (NULL when absent).
fn code_factorable_opt(p: &mut Parse, e: Option<&Expr>, target: i32) -> Result<()> {
    match e {
        Some(e) => sqlite3_expr_code_factorable(p, e, target),
        // A NULL `pExpr` is constant, so it is factored out too.
        None => sqlite3_expr_code_factorable(p, &Expr::leaf(TK_NULL), target),
    }
}

/// `sqlite3Insert`.
pub fn sqlite3_insert(p: &mut Parse, s: &ast::Insert) -> Result<()> {
    if !s.ctes.is_empty()
        || !s.upsert.is_empty()
        || !s.returning.is_empty()
        || s.on_conflict_explicit
    {
        return Err(Error::Unsupported("vm: INSERT clause not ported"));
    }
    let mut p_list: Option<Vec<Expr>> = match &s.source {
        ast::InsertSource::Values(rows) if rows.len() == 1 => {
            let mut v = Vec::new();
            for e in &rows[0] {
                v.push(expr_from_ast(e, &mut p.vars)?);
            }
            Some(v)
        }
        ast::InsertSource::DefaultValues => None,
        _ => return Err(Error::Unsupported("vm: INSERT source not ported")),
    };
    let src = sqlite3_src_list_single(p, &s.table, s.schema.as_deref(), None, None)?;
    // sqlite3SrcListLookup allocates no cursor for INSERT; undo it.
    p.n_tab = 0;
    let tab = src.a[0].p_tab.clone().expect("table");
    check_dml_table(&tab)?;
    let on_error = OE_DEFAULT;
    p.v.b_is_reader = false;
    p.begin_write_operation(false, 0);

    let reg_ins = p.n_mem + 1;
    let reg_rowid = reg_ins;
    p.n_mem += tab.n_col() + 1;
    let reg_data = reg_rowid + 1;

    let mut ipk_column: i32 = -1;
    let mut a_tab_col_map: Vec<i32> = Vec::new();
    let n_col = tab.n_col() as usize;
    if !s.columns.is_empty() {
        a_tab_col_map = vec![0; n_col];
        for (i, name) in s.columns.iter().enumerate() {
            match tab.column_index(name) {
                Some(j) => {
                    if a_tab_col_map[j] == 0 {
                        a_tab_col_map[j] = i as i32 + 1;
                    }
                    if j as i16 == tab.i_pkey {
                        ipk_column = i as i32;
                    }
                }
                None => {
                    if is_rowid_name(name) {
                        ipk_column = i as i32;
                    } else {
                        return Err(Error::Error(format!(
                            "table {} has no column named {}",
                            tab.name, name
                        )));
                    }
                }
            }
        }
    }
    // Resolve the VALUES expressions (no table context).
    let n_column = match &mut p_list {
        Some(list) => {
            let mut nc = NameContext {
                p_src_list: None,
                nc_flags: 0,
            };
            for e in list.iter_mut() {
                sqlite3_resolve_expr_names(p, &mut nc, e)?;
                if e.has(EP_HasFunc | EP_Subquery) {
                    return Err(Error::Unsupported("vm: functions / subqueries"));
                }
            }
            list.len()
        }
        None => 0,
    };
    if s.columns.is_empty() && n_column > 0 {
        ipk_column = tab.i_pkey as i32;
        if n_column != n_col {
            return Err(Error::Error(format!(
                "table {} has {} columns but {} values were supplied",
                tab.name, n_col, n_column
            )));
        }
    }
    if !s.columns.is_empty() && n_column != s.columns.len() {
        return Err(Error::Error(format!(
            "{} values for {} columns",
            n_column,
            s.columns.len()
        )));
    }

    let (n_idx, i_data_cur, i_idx_cur) =
        sqlite3_open_table_and_indices(p, &tab, OP_OpenWrite, 0, -1, None)?;
    let mut a_reg_idx = Vec::with_capacity(n_idx as usize + 1);
    for idx in &tab.p_index {
        p.n_mem += 1;
        a_reg_idx.push(p.n_mem);
        p.n_mem += idx.n_column as i32;
    }
    p.n_mem += 1;
    a_reg_idx.push(p.n_mem);

    // Compute the new row's column values.
    let mut i_reg_store = reg_data;
    #[allow(clippy::needless_range_loop)] // mirrors insert.c's column loop
    for i in 0..n_col {
        if i as i16 == tab.i_pkey {
            p.v.add_op1(OP_SoftNull, i_reg_store);
            i_reg_store += 1;
            continue;
        }
        let k: usize = if !s.columns.is_empty() {
            let j = a_tab_col_map[i];
            if j == 0 {
                let d = sqlite3_column_expr(p, &tab, i)?;
                code_factorable_opt(p, d.as_ref(), i_reg_store)?;
                i_reg_store += 1;
                continue;
            }
            (j - 1) as usize
        } else if n_column == 0 {
            let d = sqlite3_column_expr(p, &tab, i)?;
            code_factorable_opt(p, d.as_ref(), i_reg_store)?;
            i_reg_store += 1;
            continue;
        } else {
            i
        };
        let x = p_list.as_ref().expect("values")[k].clone();
        let y = sqlite3_expr_code_target(p, Some(&x), i_reg_store)?;
        if y != i_reg_store {
            p.v.add_op2(OP_SCopy, y, i_reg_store);
        }
        i_reg_store += 1;
    }

    let end_of_loop = p.make_label();
    let mut append_flag = false;
    if ipk_column >= 0 {
        let ipk = p_list.as_ref().expect("values")[ipk_column as usize].clone();
        if ipk.op == TK_NULL {
            p.v.add_op3(OP_NewRowid, i_data_cur, reg_rowid, 0);
            append_flag = true;
        } else {
            sqlite3_expr_code(p, &ipk, reg_rowid)?;
        }
        if !append_flag {
            let addr1 = p.v.add_op1(OP_NotNull, reg_rowid);
            p.v.add_op3(OP_NewRowid, i_data_cur, reg_rowid, 0);
            p.v.jump_here(addr1);
            p.v.add_op1(OP_MustBeInt, reg_rowid);
            p.may_abort();
        }
    } else {
        p.v.add_op3(OP_NewRowid, i_data_cur, reg_rowid, 0);
        append_flag = true;
    }
    sqlite3_generate_constraint_checks(
        p,
        &tab,
        &a_reg_idx,
        i_data_cur,
        i_idx_cur,
        reg_ins,
        0,
        ipk_column >= 0,
        on_error,
        end_of_loop,
        None,
    )?;
    sqlite3_complete_insertion(
        p,
        &tab,
        i_data_cur,
        i_idx_cur,
        reg_ins,
        &a_reg_idx,
        0,
        append_flag,
        true,
    );
    p.resolve_label(end_of_loop);
    Ok(())
}
