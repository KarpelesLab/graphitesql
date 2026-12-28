//! INSERT code generation (insert.c): `sqlite3Insert` with its four
//! templates (single-row `VALUES` / `DEFAULT VALUES`, the multi-row `VALUES`
//! co-routine of `sqlite3MultiValues`, the intermediate-table template 4 used
//! with RETURNING, and the `xferOptimization` transfer of
//! `INSERT INTO t1 SELECT * FROM t2`), `sqlite3GenerateConstraintChecks`
//! (NOT NULL with every conflict mode, CHECK constraints, the rowid and
//! UNIQUE checks with ABORT/FAIL/ROLLBACK/IGNORE/REPLACE and upsert), STRICT
//! type checks, `sqlite3CompleteInsertion` and `sqlite3OpenTableAndIndices`.
//! AUTOINCREMENT lives in `autoinc.rs`, RETURNING in `returning.rs`, the
//! UPSERT helpers in `upsert.rs`.
//!
//! `INSERT … SELECT` runs the SELECT as a co-routine (subqueries area).
//!
//! Not ported yet (`Unsupported`): multi-row `VALUES` that SQLite compiles as a `UNION ALL`
//! compound (non-constant rows, CAST / COLLATE in the first row), `WITH`,
//! triggers (the schema refuses tables with triggers), foreign-key actions,
//! generated columns, partial / expression indexes and WITHOUT ROWID tables
//! (the VM schema does not model them yet), the `DO UPDATE` arm of an upsert.

use super::Parse;
use super::autoinc::{auto_inc_begin, auto_inc_step, sqlite3_autoincrement_end};
use super::build::*;
use super::delete::{
    index_self_expr, sqlite3_generate_row_delete, sqlite3_generate_row_index_delete,
};
use super::expr::*;
use super::generated::sqlite3_compute_generated_columns;
use super::is_rowid_name;
use super::resolve::{NC_IdxExpr, NC_IsCheck, NC_PartIdx, NameContext, sqlite3_resolve_expr_names};
use super::returning::Returning;
use super::tree::*;
use super::upsert::{
    Upsert, sqlite3_upsert_analyze_target, sqlite3_upsert_do_update, sqlite3_upsert_next_is_ipk,
    sqlite3_upsert_of_index,
};
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::{ONEPASS_OFF, ONEPASS_SINGLE};
use crate::vm::schema::*;
use crate::vm::vdbe::*;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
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
/// `P5_ConstraintCheck`.
pub const P5_ConstraintCheck: u16 = 3;

/// The INSERT-package state of a [`Parse`] (`Parse.pAinc` / `usesAinc`,
/// `Parse.bReturning` / `u1.d.pReturning`).
#[derive(Debug, Default)]
pub struct InsertParse {
    /// `pAinc`: one entry per AUTOINCREMENT table written (`usesAinc` is
    /// `!a_ainc.is_empty()`).
    pub a_ainc: Vec<super::autoinc::AutoincInfo>,
    /// `u1.d.pReturning` (`bReturning` is `is_some()`).
    pub p_returning: Option<Returning>,
    /// While RETURNING's second resolution (`NC_UBaseReg`) runs: the cursor
    /// standing for the modified table, whose columns SQLite reads as
    /// `TK_REGISTER` nodes — no column reference for
    /// `sqlite3ReferencesSrcList`.
    pub base_reg_cursor: Option<i32>,
}

/// The table shapes [`sqlite3_insert`] handles: every ordinary table.
fn check_insert_table(p: &Parse, tab: &Table) -> Result<()> {
    super::build::sqlite3_is_read_only(p, tab)
}

/// The `OE_*` code of an `OR <conflict>` clause.
pub fn on_conflict_code(oc: ast::OnConflict) -> u8 {
    match oc {
        ast::OnConflict::Rollback => OE_ROLLBACK,
        ast::OnConflict::Abort => OE_ABORT,
        ast::OnConflict::Fail => OE_FAIL,
        ast::OnConflict::Ignore => OE_IGNORE,
        ast::OnConflict::Replace => OE_REPLACE,
    }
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
    let mut msg = String::new();
    if !idx.a_col_expr.is_empty() {
        msg = format!("index '{}'", idx.name);
    } else {
        for j in 0..idx.n_key_col as usize {
            if j > 0 {
                msg.push_str(", ");
            }
            msg.push_str(&tab.name);
            msg.push('.');
            msg.push_str(&tab.a_col[idx.ai_column[j] as usize].name);
        }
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
/// `OP_MakeRecord` (or, for a STRICT table, inserts an `OP_TypeCheck`
/// before it).
pub fn sqlite3_table_affinity(p: &mut Parse, tab: &Rc<Table>, i_reg: i32) {
    if tab.tab_flags & TF_STRICT != 0 {
        p.may_abort();
        if i_reg == 0 {
            // Turn the previous OP_MakeRecord into an OP_TypeCheck and
            // re-add the OP_MakeRecord after it.
            p.v.append_p4(P4::Table(tab.clone()));
            let prev = p.v.get_last_op();
            prev.opcode = OP_TypeCheck;
            let p3 = prev.p3;
            prev.p3 = 0;
            let (p1, p2) = (prev.p1, prev.p2);
            p.v.add_op3(OP_MakeRecord, p1, p2, p3);
        } else {
            p.v.add_op2(OP_TypeCheck, i_reg, tab.n_nv_col());
            p.v.append_p4(P4::Table(tab.clone()));
        }
        return;
    }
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
    let mut i_data_cur = i_base;
    i_base += 1;
    // iDb: the main database (the TEMP schema table for ALTER TABLE).
    let i_db = tab.i_db.max(0);
    if tab.is_virtual() {
        // A no-op for virtual tables (illegal cursor numbers).
        return Ok((0, -999, -999));
    }
    if tab.has_rowid() && a_to_open.is_none_or(|a| a[0]) {
        sqlite3_open_table(p, i_data_cur, i_db, tab, op);
    } else {
        super::build::sqlite3_table_lock(p, i_db, tab.tnum, op == OP_OpenWrite, &tab.name);
    }
    let i_idx_cur = i_base;
    let mut n = 0;
    let mut p5 = p5;
    for (i, ix) in tab.p_index.iter().enumerate() {
        let c = i_base;
        i_base += 1;
        if ix.is_primary_key() && !tab.has_rowid() {
            i_data_cur = c;
            p5 = 0;
        }
        if a_to_open.is_none_or(|a| a[i + 1]) {
            p.v.add_op3(op, c, ix.tnum as i32, i_db);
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

/// `sqlite3GenerateConstraintChecks` without upsert, for callers that do
/// not need `*pbMayReplace` (UPDATE). `a_reg_idx[i] == 0` skips index `i`;
/// `a_reg_idx[nIdx]` receives the table record. `ai_chng` (UPDATE) marks
/// unchanged columns with a negative entry.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_generate_constraint_checks(
    p: &mut Parse,
    tab: &Rc<Table>,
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
    let mut may_replace = false;
    sqlite3_generate_constraint_checks_full(
        p,
        tab,
        a_reg_idx,
        i_data_cur,
        i_idx_cur,
        reg_new_data,
        reg_old_data,
        pk_chng,
        override_error,
        ignore_dest,
        &mut may_replace,
        ai_chng,
        None,
    )
}

/// `sqlite3ExprReferencesUpdatedColumn`: whether `e` uses a column changed
/// by the UPDATE (`ai_chng[i] >= 0`), or the rowid when `chng_rowid`.
pub fn sqlite3_expr_references_updated_column(e: &Expr, ai_chng: &[i32], chng_rowid: bool) -> bool {
    fn walk(e: &Expr, ai_chng: &[i32], code: &mut u8) {
        if e.op == TK_COLUMN {
            if e.i_column >= 0 {
                if ai_chng[e.i_column as usize] >= 0 {
                    *code |= 1;
                }
            } else {
                *code |= 2;
            }
        }
        if let Some(l) = &e.p_left {
            walk(l, ai_chng, code);
        }
        if let Some(r) = &e.p_right {
            walk(r, ai_chng, code);
        }
        if let Some(list) = &e.x_list {
            for it in &list.a {
                walk(&it.p_expr, ai_chng, code);
            }
        }
    }
    let mut code = 0u8;
    walk(e, ai_chng, &mut code);
    if !chng_rowid {
        code &= !2;
    }
    code != 0
}

/// A CHECK constraint of `tab`, resolved against the table itself
/// (`sqlite3ResolveSelfReference` with `NC_IsCheck`: the table's cursor is
/// -1, so columns are read through `Parse.iSelfTab`).
pub fn resolve_check_expr(p: &mut Parse, tab: &Rc<Table>, i: usize) -> Result<Expr> {
    let mut e = expr_from_ddl_ast(&tab.checks[i], &mut p.vars)?;
    // A parameter is "parameters prohibited in …" (resolve.c).
    let mut src = SrcList {
        a: vec![SrcItem {
            z_name: tab.name.clone(),
            p_tab: Some(tab.clone()),
            i_cursor: -1,
            ..SrcItem::default()
        }],
    };
    let mut nc = NameContext {
        p_src_list: Some(&mut src),
        nc_flags: NC_IsCheck,
    };
    // Resolved when the table was created; no authorizer calls now.
    super::auth::without_auth(p, |p| sqlite3_resolve_expr_names(p, &mut nc, &mut e))?;
    // CREATE TABLE rejects them ("subqueries prohibited in CHECK
    // constraints"), and so does the schema load.
    if e.has(EP_Subquery) {
        return Err(super::internal_error("subqueries in CHECK"));
    }
    Ok(e)
}

/// `sqlite3GenerateConstraintChecks` (insert.c). See the C comment for the
/// meaning of every argument; `pb_may_replace` receives `seenReplace`.
///
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_generate_constraint_checks_full(
    p: &mut Parse,
    tab: &Rc<Table>,
    a_reg_idx: &[i32],
    i_data_cur: i32,
    i_idx_cur: i32,
    reg_new_data: i32,
    reg_old_data: i32,
    pk_chng: bool,
    mut override_error: u8,
    ignore_dest: i32,
    pb_may_replace: &mut bool,
    ai_chng: Option<&[i32]>,
    mut p_upsert: Option<&mut [Upsert]>,
) -> Result<()> {
    let is_update = reg_old_data != 0;
    let n_col = tab.n_col() as usize;
    let mut b_affinity_done = false;
    let mut seen_replace = false;
    let mut upsert_ipk_return = 0;
    let mut upsert_ipk_delay = 0;
    let mut ipk_top = 0;
    let mut ipk_bottom = 0;
    // The ON CONFLICT clause that applies to the current constraint
    // (`pUpsertClause`), as an index into the upsert list.
    let mut p_upsert_clause: Option<usize> = None;

    // pPk is the PRIMARY KEY index of a WITHOUT ROWID table; nPkField the
    // number of fields of the true primary key.
    let pk_pos = if tab.has_rowid() {
        None
    } else {
        tab.p_index.iter().position(|i| i.is_primary_key())
    };
    let n_pk_field = match pk_pos {
        Some(k) => tab.p_index[k].n_key_col as i32,
        None => 1,
    };

    // Test all NOT NULL constraints.
    if tab.a_col.iter().any(|c| c.not_null != OE_NONE) {
        let mut b2nd_pass = false;
        let mut n_seen_replace = 0;
        let mut n_generated = 0;
        loop {
            for i in 0..n_col {
                let col = &tab.a_col[i];
                let mut on_error = col.not_null;
                if on_error == OE_NONE {
                    continue;
                }
                if i as i16 == tab.i_pkey {
                    continue;
                }
                let is_generated = col.col_flags & COLFLAG_GENERATED != 0;
                if is_generated && !b2nd_pass {
                    n_generated += 1;
                    continue; // generated columns are checked on the 2nd pass
                }
                if let Some(ch) = ai_chng
                    && ch[i] < 0
                    && !is_generated
                {
                    continue;
                }
                if override_error != OE_DEFAULT {
                    on_error = override_error;
                } else if on_error == OE_DEFAULT {
                    on_error = OE_ABORT;
                }
                if on_error == OE_REPLACE {
                    if b2nd_pass || col.default.is_none() {
                        on_error = OE_ABORT;
                    }
                } else if b2nd_pass && !is_generated {
                    continue;
                }
                let i_reg = tab.column_to_storage(i as i16) as i32 + reg_new_data + 1;
                match on_error {
                    OE_REPLACE => {
                        let addr1 = p.v.add_op1(OP_NotNull, i_reg);
                        n_seen_replace += 1;
                        let d = sqlite3_column_expr(p, tab, i)?;
                        match d {
                            Some(d) => sqlite3_expr_code_copy(p, &d, i_reg)?,
                            None => {
                                p.v.add_op2(OP_Null, 0, i_reg);
                            }
                        }
                        p.v.jump_here(addr1);
                    }
                    OE_ABORT | OE_ROLLBACK | OE_FAIL => {
                        if on_error == OE_ABORT {
                            p.may_abort();
                        }
                        let col = &tab.a_col[i];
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
                    _ => {
                        p.v.add_op2(OP_IsNull, i_reg, ignore_dest);
                    }
                }
            }
            if n_generated == 0 && n_seen_replace == 0 {
                break;
            }
            if b2nd_pass {
                break;
            }
            b2nd_pass = true;
            if n_seen_replace > 0 && tab.tab_flags & TF_HAS_GENERATED != 0 {
                // The REPLACE defaults may change the generated columns.
                sqlite3_compute_generated_columns(p, reg_new_data + 1, tab)?;
            }
        }
    }

    // Test all CHECK constraints.
    if !tab.checks.is_empty() && !p.ignore_checks {
        p.i_self_tab = -(reg_new_data + 1);
        let mut on_error = if override_error != OE_DEFAULT {
            override_error
        } else {
            OE_ABORT
        };
        for i in 0..tab.checks.len() {
            let e = resolve_check_expr(p, tab, i)?;
            if let Some(ch) = ai_chng
                && !sqlite3_expr_references_updated_column(&e, ch, pk_chng)
            {
                continue;
            }
            if !b_affinity_done {
                sqlite3_table_affinity(p, tab, reg_new_data + 1);
                b_affinity_done = true;
            }
            let all_ok = p.make_label();
            sqlite3_expr_if_true(p, &e, all_ok, SQLITE_JUMPIFNULL)?;
            if on_error == OE_IGNORE {
                p.v.goto(ignore_dest);
            } else {
                let z_name = tab.check_names.get(i).cloned().unwrap_or_default();
                if on_error == OE_REPLACE {
                    on_error = OE_ABORT;
                }
                sqlite3_halt_constraint(
                    p,
                    SQLITE_CONSTRAINT_CHECK,
                    on_error,
                    &z_name,
                    P5_ConstraintCheck,
                );
            }
            p.resolve_label(all_ok);
        }
        p.i_self_tab = 0;
    }

    // The order in which the indexes are visited (`sIdxIter`).
    let mut idx_iter: Vec<usize> = (0..tab.p_index.len()).collect();
    if let Some(ups) = p_upsert.as_deref() {
        if ups[0].p_upsert_target.is_none() {
            // A single ON CONFLICT clause without a conflict target.
            if !ups[0].is_do_update {
                // DO NOTHING: every uniqueness resolution becomes IGNORE.
                override_error = OE_IGNORE;
                p_upsert = None;
            } else {
                override_error = OE_UPDATE;
            }
        } else if !tab.p_index.is_empty() {
            // Visit the indexes named by ON CONFLICT clauses first, in
            // clause order.
            let n_idx = tab.p_index.len();
            let mut b_used = vec![false; n_idx];
            idx_iter.clear();
            for term in ups {
                if term.p_upsert_target.is_none() {
                    break;
                }
                let Some(jj) = term.p_upsert_idx else {
                    continue; // ON CONFLICT for the IPK
                };
                if b_used[jj] {
                    continue;
                }
                b_used[jj] = true;
                idx_iter.push(jj);
            }
            for (jj, used) in b_used.iter().enumerate() {
                if !used {
                    idx_iter.push(jj);
                }
            }
        }
    }

    // Triggers/FK area: the "replace triggers" recheck. A REPLACE conflict
    // that deletes a row through DELETE triggers (recursive_triggers) or
    // foreign-key actions may change the table behind the checks already
    // done, so `reg_trig_cnt` counts those deletes and every uniqueness
    // check is run again after them.
    let mut p_trigger: Option<super::trigger::TriggerList> = None;
    let mut reg_trig_cnt = 0;
    let mut lbl_recheck_ok = 0;
    let mut addr_recheck = 0;
    let mut n_replace_trig = 0;
    {
        use super::trigger::{SQLITE_ForeignKeys, SQLITE_RecTriggers, TK_DELETE};
        let flags = p.trig.db_flags;
        if flags & (SQLITE_RecTriggers | SQLITE_ForeignKeys) != 0 {
            let fk = super::fkey::sqlite3_fk_required(p, tab, None, false)? != 0;
            let mut need = if flags & SQLITE_RecTriggers != 0 {
                p_trigger = super::trigger::sqlite3_triggers_exist(p, tab, TK_DELETE, None).0;
                p_trigger.is_some() || fk
            } else {
                fk
            };
            // Only a possible ON CONFLICT REPLACE deletion matters.
            if need
                && override_error != OE_REPLACE
                && (override_error != OE_DEFAULT
                    || ((!pk_chng || pk_pos.is_some() || tab.key_conf != OE_REPLACE)
                        && !tab.p_index.iter().any(|i| i.on_error == OE_REPLACE)))
            {
                need = false;
            }
            if need {
                p.n_mem += 1;
                reg_trig_cnt = p.n_mem;
                p.v.add_op2(OP_Integer, 0, reg_trig_cnt);
                p.v.comment("trigger count");
                lbl_recheck_ok = p.make_label();
                addr_recheck = lbl_recheck_ok;
            }
        }
    }

    // If the rowid is changing, make sure the new rowid does not already
    // exist in the table.
    if pk_chng && pk_pos.is_none() {
        let addr_rowid_ok = p.make_label();
        let mut on_error = tab.key_conf;
        if override_error != OE_DEFAULT {
            on_error = override_error;
        } else if on_error == OE_DEFAULT {
            on_error = OE_ABORT;
        }
        if let Some(ups) = p_upsert.as_deref() {
            p_upsert_clause = sqlite3_upsert_of_index(ups, None);
            if let Some(c) = p_upsert_clause {
                if !ups[c].is_do_update {
                    on_error = OE_IGNORE;
                } else {
                    on_error = OE_UPDATE;
                    if !b_affinity_done {
                        sqlite3_table_affinity(p, tab, reg_new_data + 1);
                        b_affinity_done = true;
                    }
                }
            }
            if p_upsert_clause != Some(0) {
                // The first ON CONFLICT clause targets something other than
                // the IPK: jump ahead to it and come back here afterwards.
                upsert_ipk_delay = p.v.add_op0(OP_Goto);
            }
        }
        if on_error == OE_REPLACE && on_error != override_error && !tab.p_index.is_empty() {
            if upsert_ipk_delay != 0 {
                ipk_top = upsert_ipk_delay + 1;
                upsert_ipk_delay = 0;
            } else {
                ipk_top = p.v.add_op0(OP_Goto) + 1;
            }
            p.v.comment("defer IPK REPLACE until last");
        }
        if is_update {
            p.v.add_op3(OP_Eq, reg_new_data, addr_rowid_ok, reg_old_data);
            p.v.change_p5(SQLITE_NOTNULL as u16);
        }
        p.v.noop_comment("uniqueness check for ROWID");
        p.v.add_op3(OP_NotExists, i_data_cur, addr_rowid_ok, reg_new_data);
        match on_error {
            OE_ROLLBACK | OE_ABORT | OE_FAIL => sqlite3_rowid_constraint(p, on_error, tab),
            OE_REPLACE => {
                if reg_trig_cnt != 0 {
                    // Delete the row through its triggers / FK actions.
                    p.multi_write();
                    sqlite3_generate_row_delete(
                        p,
                        tab,
                        p_trigger.as_ref(),
                        i_data_cur,
                        i_idx_cur,
                        reg_new_data,
                        1,
                        false,
                        OE_REPLACE,
                        ONEPASS_SINGLE,
                        -1,
                    )?;
                    p.v.add_op2(OP_AddImm, reg_trig_cnt, 1);
                    n_replace_trig += 1;
                } else {
                    // Let the coming OP_Insert overwrite the row; the
                    // OP_Delete only fires the pre-update hook.
                    p.v.add_op2(OP_Delete, i_data_cur, OPFLAG_ISNOOP as i32);
                    p.v.append_p4(P4::Table(tab.clone()));
                    if !tab.p_index.is_empty() {
                        p.multi_write();
                        sqlite3_generate_row_index_delete(p, tab, i_data_cur, i_idx_cur, None, -1)?;
                    }
                }
                seen_replace = true;
            }
            OE_UPDATE | OE_IGNORE => {
                if on_error == OE_UPDATE {
                    let ups = p_upsert.as_deref_mut().expect("upsert");
                    sqlite3_upsert_do_update(p, ups, tab, None, i_data_cur)?;
                }
                p.v.goto(ignore_dest);
            }
            _ => sqlite3_rowid_constraint(p, OE_ABORT, tab),
        }
        p.resolve_label(addr_rowid_ok);
        if ipk_top != 0 {
            ipk_bottom = p.v.add_op0(OP_Goto);
            p.v.jump_here(ipk_top - 1);
        } else if p_upsert.is_some() && p_upsert_clause != Some(0) {
            upsert_ipk_return = p.v.add_op0(OP_Goto);
        }
    }

    // Test all UNIQUE constraints, computing the new index records as we go
    // (this includes the PRIMARY KEY of a WITHOUT ROWID table).
    for &ix in &idx_iter {
        let idx = tab.p_index[ix].clone();
        if a_reg_idx[ix] == 0 {
            continue;
        }
        if let Some(ups) = p_upsert.as_deref() {
            p_upsert_clause = sqlite3_upsert_of_index(ups, Some(ix));
            if upsert_ipk_delay != 0 && p_upsert_clause == Some(0) {
                p.v.jump_here(upsert_ipk_delay);
            }
        }
        let addr_unique_ok = p.make_label();
        if !b_affinity_done {
            sqlite3_table_affinity(p, tab, reg_new_data + 1);
            b_affinity_done = true;
        }
        p.v.noop_comment(format!("prep index {}", idx.name));
        let i_this_cur = i_idx_cur + ix as i32;

        // A REPLACE may already have deleted a row: evaluating a partial
        // index WHERE clause or an indexed expression may raise an error.
        if seen_replace && (idx.p_part_idx_where.is_some() || !idx.a_col_expr.is_empty()) {
            p.multi_write();
        }

        // Skip partial indices for which the WHERE clause is not true.
        if let Some(w) = &idx.p_part_idx_where {
            p.v.add_op2(OP_Null, 0, a_reg_idx[ix]);
            p.i_self_tab = -(reg_new_data + 1);
            let e = index_self_expr(p, tab, w, -1, NC_PartIdx)?;
            sqlite3_expr_if_false(p, &e, addr_unique_ok, SQLITE_JUMPIFNULL)?;
            p.i_self_tab = 0;
        }

        // The record of this index entry as it should appear after the
        // insert or update.
        let reg_idx = a_reg_idx[ix] + 1;
        for (i, &i_field) in idx.ai_column.iter().enumerate().take(idx.n_column as usize) {
            if i_field == XN_EXPR {
                p.i_self_tab = -(reg_new_data + 1);
                let ae = idx
                    .a_col_expr
                    .get(i)
                    .and_then(|x| x.as_ref())
                    // The schema gives every XN_EXPR column its expression.
                    .ok_or_else(|| super::internal_error("expression index term"))?;
                let e = index_self_expr(p, tab, ae, -1, NC_IdxExpr)?;
                sqlite3_expr_code_copy(p, &e, reg_idx + i as i32)?;
                p.i_self_tab = 0;
                p.v.comment(format!("{} column {}", idx.name, i));
            } else if i_field == XN_ROWID || i_field == tab.i_pkey {
                p.v.add_op2(OP_IntCopy, reg_new_data, reg_idx + i as i32);
                p.v.comment("rowid");
            } else {
                let x = tab.column_to_storage(i_field) as i32 + reg_new_data + 1;
                p.v.add_op2(OP_SCopy, x, reg_idx + i as i32);
                p.v.comment(tab.a_col[i_field as usize].name.clone());
            }
        }
        p.v.add_op3(OP_MakeRecord, reg_idx, idx.n_column as i32, a_reg_idx[ix]);
        p.v.comment(format!("for {}", idx.name));

        // In an UPDATE of a WITHOUT ROWID table whose PRIMARY KEY does not
        // change, no collision is possible on the PRIMARY KEY.
        if is_update && pk_pos == Some(ix) && !pk_chng {
            p.resolve_label(addr_unique_ok);
            continue;
        }

        let mut on_error = idx.on_error;
        if on_error == OE_NONE {
            p.resolve_label(addr_unique_ok);
            continue;
        }
        if override_error != OE_DEFAULT {
            on_error = override_error;
        } else if on_error == OE_DEFAULT {
            on_error = OE_ABORT;
        }
        if let (Some(c), Some(ups)) = (p_upsert_clause, p_upsert.as_deref()) {
            on_error = if ups[c].is_do_update {
                OE_UPDATE
            } else {
                OE_IGNORE
            };
        }

        // Check to see if the new index entry will be unique.
        let addr_conflict_ck = p.v.add_op4_int(
            OP_NoConflict,
            i_this_cur,
            addr_unique_ok,
            reg_idx,
            idx.n_key_col as i32,
        );

        // Generate code to handle collisions.
        let reg_r = if pk_pos == Some(ix) {
            reg_idx
        } else {
            p.get_temp_range(n_pk_field)
        };
        if is_update || on_error == OE_REPLACE {
            match pk_pos {
                None => {
                    p.v.add_op2(OP_IdxRowid, i_this_cur, reg_r);
                    // Conflict only if the rowid of the existing index entry
                    // is different from the old rowid.
                    if is_update {
                        p.v.add_op3(OP_Eq, reg_r, addr_unique_ok, reg_old_data);
                        p.v.change_p5(SQLITE_NOTNULL as u16);
                    }
                }
                Some(k) => {
                    let pk = tab.p_index[k].clone();
                    // Extract the PRIMARY KEY from the end of the index entry.
                    if k != ix {
                        for i in 0..pk.n_key_col as usize {
                            let x = idx.table_column_to_index(pk.ai_column[i]);
                            p.v.add_op3(OP_Column, i_this_cur, x, reg_r + i as i32);
                            p.v.comment(format!(
                                "{}.{}",
                                tab.name, tab.a_col[pk.ai_column[i] as usize].name
                            ));
                        }
                    }
                    if is_update {
                        // Only conflict if the PRIMARY KEY values differ from
                        // the old ones.
                        let n_key = pk.n_key_col as usize;
                        let mut addr_jump = p.v.current_addr() + n_key as i32;
                        let mut op = OP_Ne;
                        let reg_cmp = if idx.is_primary_key() { reg_idx } else { reg_r };
                        for i in 0..n_key {
                            let coll = p.locate_coll_seq(pk.coll_name(i)).ok_or_else(|| {
                                Error::Error(format!(
                                    "no such collation sequence: {}",
                                    pk.coll_name(i)
                                ))
                            })?;
                            if i == n_key - 1 {
                                addr_jump = addr_unique_ok;
                                op = OP_Eq;
                            }
                            let x = tab.column_to_storage(pk.ai_column[i]) as i32;
                            p.v.add_op4(
                                op,
                                reg_old_data + 1 + x,
                                addr_jump,
                                reg_cmp + i as i32,
                                P4::CollSeq(coll),
                            );
                            p.v.change_p5(SQLITE_NOTNULL as u16);
                        }
                    }
                }
            }
        }

        let n_conflict_ck = p.v.current_addr() - addr_conflict_ck;

        // Generate code that executes if the new index entry is not unique.
        match on_error {
            OE_ROLLBACK | OE_ABORT | OE_FAIL => sqlite3_unique_constraint(p, on_error, tab, &idx),
            OE_UPDATE | OE_IGNORE => {
                if on_error == OE_UPDATE {
                    let ups = p_upsert.as_deref_mut().expect("upsert");
                    sqlite3_upsert_do_update(p, ups, tab, Some(ix), i_idx_cur + ix as i32)?;
                }
                p.v.goto(ignore_dest);
            }
            _ => {
                if reg_trig_cnt != 0 {
                    p.multi_write();
                    n_replace_trig += 1;
                }
                if p_trigger.is_some() && is_update {
                    p.v.add_op1(OP_CursorLock, i_data_cur);
                }
                sqlite3_generate_row_delete(
                    p,
                    tab,
                    p_trigger.as_ref(),
                    i_data_cur,
                    i_idx_cur,
                    reg_r,
                    n_pk_field,
                    false,
                    OE_REPLACE,
                    if pk_pos == Some(ix) {
                        ONEPASS_SINGLE
                    } else {
                        ONEPASS_OFF
                    },
                    i_this_cur,
                )?;
                if p_trigger.is_some() && is_update {
                    p.v.add_op1(OP_CursorUnlock, i_data_cur);
                }
                seen_replace = true;
            }
        }
        if reg_trig_cnt != 0 {
            p.v.add_op2(OP_AddImm, reg_trig_cnt, 1);
            let addr_bypass = p.v.add_op0(OP_Goto);
            p.v.comment("bypass recheck");
            // Run after all constraint checks, if and only if one or more
            // replace triggers fired.
            p.resolve_label(lbl_recheck_ok);
            lbl_recheck_ok = p.make_label();
            if idx.p_part_idx_where.is_some() {
                // Bypass the recheck if this partial index does not hold
                // the row.
                p.v.add_op2(OP_IsNull, reg_idx - 1, lbl_recheck_ok);
            }
            // Copy the conflict check, jumping to the next recheck instead.
            for k in 0..n_conflict_ck {
                let x = p.v.a_op[(addr_conflict_ck + k) as usize].clone();
                if x.opcode != OP_IdxRowid || is_update {
                    let p2 = if OPCODE_PROPERTY[x.opcode as usize] & OPFLG_JUMP != 0 {
                        lbl_recheck_ok
                    } else {
                        x.p2
                    };
                    p.v.add_op4(x.opcode, x.p1, p2, x.p3, x.p4.clone());
                    p.v.change_p5(x.p5);
                }
            }
            // If the retest fails, abort.
            sqlite3_unique_constraint(p, OE_ABORT, tab, &idx);
            p.v.jump_here(addr_bypass);
        }
        p.resolve_label(addr_unique_ok);
        if reg_r != reg_idx {
            p.release_temp_range(reg_r, n_pk_field);
        }
        if let (Some(c), Some(ups)) = (p_upsert_clause, p_upsert.as_deref())
            && upsert_ipk_return != 0
            && sqlite3_upsert_next_is_ipk(ups, c)
        {
            p.v.goto(upsert_ipk_delay + 1);
            p.v.jump_here(upsert_ipk_return);
            upsert_ipk_return = 0;
        }
    }

    // If the IPK constraint is a REPLACE, run it last.
    if ipk_top != 0 {
        p.v.goto(ipk_top);
        p.v.comment("Do IPK REPLACE");
        p.v.jump_here(ipk_bottom);
    }

    // Recheck all uniqueness constraints after replace triggers have run.
    if n_replace_trig != 0 {
        p.v.add_op2(OP_IfNot, reg_trig_cnt, lbl_recheck_ok);
        if pk_pos.is_none() {
            if is_update {
                p.v.add_op3(OP_Eq, reg_new_data, addr_recheck, reg_old_data);
                p.v.change_p5(SQLITE_NOTNULL as u16);
            }
            p.v.add_op3(OP_NotExists, i_data_cur, addr_recheck, reg_new_data);
            sqlite3_rowid_constraint(p, OE_ABORT, tab);
        } else {
            p.v.goto(addr_recheck);
        }
    }
    if reg_trig_cnt != 0 {
        p.resolve_label(lbl_recheck_ok);
    }

    // Generate the table record.
    if tab.has_rowid() {
        let reg_rec = a_reg_idx[tab.p_index.len()];
        p.v.add_op3(OP_MakeRecord, reg_new_data + 1, tab.n_nv_col(), reg_rec);
        if !b_affinity_done {
            sqlite3_table_affinity(p, tab, 0);
        }
    }
    *pb_may_replace = seen_replace;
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
            if idx.p_part_idx_where.is_some() || (update_flags != 0 && idx.b_has_expr) {
                // The record register may be NULL: no entry in this index.
                let addr = p.v.current_addr() + 2;
                p.v.add_op2(OP_IsNull, a_reg_idx[i], addr);
            }
            let mut pik_flags = if use_seek_result {
                OPFLAG_USESEEKRESULT
            } else {
                0
            };
            if idx.is_primary_key() && !tab.has_rowid() {
                pik_flags |= OPFLAG_NCHANGE;
                pik_flags |= update_flags & OPFLAG_SAVEPOSITION;
                if update_flags == 0 {
                    // codeWithoutRowidPreupdate
                    let r = p.get_temp_reg();
                    p.v.add_op2(OP_Integer, 0, r);
                    p.v.add_op4(
                        OP_Insert,
                        i_idx_cur + i as i32,
                        a_reg_idx[i],
                        r,
                        P4::Table(tab.clone()),
                    );
                    p.v.change_p5(OPFLAG_ISNOOP);
                    p.release_temp_reg(r);
                }
            }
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
    if !tab.has_rowid() {
        return;
    }
    let mut pik_flags = if p.nested != 0 {
        0
    } else if update_flags != 0 {
        OPFLAG_NCHANGE | update_flags
    } else {
        OPFLAG_NCHANGE | OPFLAG_LASTROWID
    };
    if append_bias {
        pik_flags |= OPFLAG_APPEND;
    }
    if use_seek_result {
        pik_flags |= OPFLAG_USESEEKRESULT;
    }
    p.v.add_op3(OP_Insert, i_data_cur, a_reg_idx[i], reg_new_data);
    if p.nested == 0 {
        p.v.append_p4(P4::Table(tab.clone()));
    }
    p.v.change_p5(pik_flags);
}

/// The "hex literal too big: …" that coding a DEFAULT's verbatim source
/// `text` raises, if any.
fn default_hex_error(text: &str) -> Option<alloc::string::String> {
    if !text.bytes().any(|b| b == b'x' || b == b'X') {
        return None;
    }
    match crate::sql::parser::parse_one(&alloc::format!("SELECT {text}")) {
        Err(Error::ParseAt(m, _)) if m.starts_with("hex literal too big") => Some(m),
        _ => None,
    }
}

/// `sqlite3ColumnExprAuth`: the column's DEFAULT expression, if any, after
/// the authorizer has been asked about every function it calls.
pub fn sqlite3_column_expr(p: &mut Parse, tab: &Table, i: usize) -> Result<Option<Expr>> {
    match &tab.a_col[i].default {
        None => Ok(None),
        Some(d) => {
            super::auth::sqlite3_func_auth(p, d)?;
            // codeInteger's "hex literal too big" (the parser keeps a
            // placeholder for a DEFAULT, which CREATE does not code); like
            // sqlite3ErrorMsg, the last one coded wins.
            if let Some(m) = tab.a_col[i]
                .default_text
                .as_deref()
                .and_then(default_hex_error)
            {
                p.z_err_msg = Some(m);
            }
            let n_var = p.vars.n_var;
            let e = expr_from_ddl_ast(d, &mut p.vars)?;
            // CREATE TABLE / ADD COLUMN reject a non-constant DEFAULT
            // ("default value of column [%s] is not constant"), and so does
            // the schema load.
            if p.vars.n_var != n_var {
                return Err(super::internal_error("parameters in DEFAULT"));
            }
            if e.has(EP_Subquery) {
                return Err(super::internal_error("non-constant DEFAULT"));
            }
            // sqlite3AddDefaultValue stores the expression under a TK_SPAN
            // node whose only flag is EP_Skip: the EP_HasFunc of a call does
            // not reach the top (sqlite3ExprCodeRunJustOnce then factors a
            // constant call into the initialization code, not an OP_Once).
            let mut e = e;
            e.flags &= !EP_HasFunc;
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

/// The co-routine of a multi-row `VALUES` clause (`sqlite3MultiValues` /
/// `sqlite3MultiValuesEnd`), coded while the statement is parsed.
struct MultiValues {
    /// `pSubq->regReturn`.
    reg_return: i32,
    /// `pSubq->regResult`.
    reg_result: i32,
    /// Number of values per row.
    n_expr: usize,
    // --- decline audit: EXPLAIN QUERY PLAN of a multi-row INSERT ---
    /// The number of VALUES rows (`%S` of the co-routine's FROM term).
    n_row: u32,
}

/// Where the rows of an INSERT come from, after the parse-time actions.
enum InsertData {
    /// A single-row `VALUES` list (`pList`), or `DEFAULT VALUES` (`None`).
    List(Option<Vec<Expr>>),
    /// The multi-row `VALUES` co-routine.
    Multi(MultiValues),
    /// `INSERT … SELECT` (subqueries area), parsed.
    Select(alloc::boxed::Box<Select>),
}

/// `sqlite3Insert`.
pub fn sqlite3_insert(p: &mut Parse, s: &ast::Insert) -> Result<()> {
    // Subqueries area: a WITH clause on the statement is pushed for the
    // whole statement (`sqlite3WithPush(pParse, pWith, 1)`).
    if let Some(w) = super::cte::with_from_ast(p, &s.ctes)? {
        p.sq.with_stack.push(w);
    }
    // The parse.y actions, in source order (variable numbering follows it).
    let on_error = if s.on_conflict_explicit {
        on_conflict_code(s.on_conflict)
    } else {
        OE_DEFAULT
    };
    let mut data = match &s.source {
        ast::InsertSource::Values(rows) if rows.len() == 1 => {
            let mut v = Vec::new();
            for e in &rows[0] {
                v.push(expr_from_ast(e, &mut p.vars)?);
            }
            // The `values` reduction's sqlite3SelectNew took a select id
            // (after the row's subqueries) before sqlite3Insert unpacked it.
            super::subquery::next_sel_id(p);
            InsertData::List(Some(v))
        }
        ast::InsertSource::Values(rows) if rows.len() > 1 => {
            // Subqueries area: sqlite3MultiValues; the co-routine shape is
            // read directly (`regFromSelect = pSubq->regResult`).
            let sel = super::select::sqlite3_insert_values_parse(p, rows)?;
            match sel.p_src.a.first() {
                Some(it) if sel.p_prior.is_none() && it.via_coroutine => {
                    InsertData::Multi(MultiValues {
                        reg_return: it.subq_reg_return,
                        reg_result: it.subq_reg_result,
                        n_expr: it.p_select.as_ref().map_or(0, |s| s.p_e_list.a.len()),
                        n_row: it.values_n_row,
                    })
                }
                _ => InsertData::Select(alloc::boxed::Box::new(sel)),
            }
        }
        // `VALUES` with no row is a syntax error.
        ast::InsertSource::Values(_) => {
            return Err(super::internal_error("empty VALUES"));
        }
        ast::InsertSource::DefaultValues => InsertData::List(None),
        // `INSERT … WITH … VALUES(…)`: a single-row VALUES select becomes
        // the expression list (its WITH clause is dropped with it, so a
        // subquery naming the CTE is "no such table").
        ast::InsertSource::Select(sel) if sel.values_rows == 1 && sel.compound.is_empty() => {
            let mut v = Vec::new();
            for rc in &sel.columns {
                if let ast::ResultColumn::Expr { expr, .. } = rc {
                    v.push(expr_from_ast(expr, &mut p.vars)?);
                }
            }
            super::subquery::next_sel_id(p);
            InsertData::List(Some(v))
        }
        ast::InsertSource::Select(sel) => {
            // Subqueries area: the parse action of the SELECT.
            InsertData::Select(alloc::boxed::Box::new(
                super::select::sqlite3_insert_select_parse(p, sel)?,
            ))
        }
    };
    // The parse actions of the upsert, then of RETURNING: a multi-row
    // VALUES co-routine in them lands in the program now, as the parser
    // meets it (a trigger body has no co-routines).
    let parse_tail = |p: &mut Parse| -> Result<Vec<super::upsert::Upsert>> {
        let upserts = super::upsert::upserts_from_ast(p, &s.upsert)?;
        if !s.returning.is_empty() {
            super::returning::sqlite3_add_returning(p, &s.returning)?;
        }
        Ok(upserts)
    };
    let mut upserts = if p.trig.p_trigger_tab.is_some() {
        parse_tail(p)?
    } else {
        super::select::sqlite3_run_parser(p, parse_tail)?
    };

    // (triggers area: a trigger sub-parse codes several statements)
    let n_tab0 = p.n_tab;
    // `xfullname ::= nm AS nm`: the alias the upsert names the row by.
    let alias = s.alias.as_deref();
    let src =
        match super::vtab::sqlite3_src_list_vtab(p, &s.table, s.schema.as_deref(), alias, None)? {
            Some(src) => src,
            None => sqlite3_src_list_single_dml(p, &s.table, s.schema.as_deref(), alias, None)?,
        };
    // sqlite3SrcListLookup allocates no cursor for INSERT; undo it.
    p.n_tab = n_tab0;
    let mut tab_list = src;
    let tab = tab_list.a[0].p_tab.clone().expect("table");
    if !super::auth::auth_check_db(p, super::auth::action::INSERT, &tab.name, None, tab.i_db)? {
        return Ok(());
    }
    let is_virtual = tab.is_virtual();
    if is_virtual {
        // sqlite3IsReadOnly
        super::vtab::sqlite3_vtab_is_read_only(p, &tab)?;
    } else if p.nested == 0 {
        // A nested parse (DDL area) writes the schema tables.
        check_insert_table(p, &tab)?;
    }
    let without_rowid = !tab.has_rowid();
    // Triggers area: sqlite3TriggersExist (the RETURNING trigger included).
    let (p_trigger, mut tmask) =
        super::trigger::sqlite3_triggers_exist(p, &tab, super::trigger::TK_INSERT, None);
    // A virtual table has no triggers but its RETURNING one, which is a
    // TRIGGER_BEFORE trigger there (sqlite3TriggersExist): its row is
    // returned before OP_VUpdate runs.
    if is_virtual && p_trigger.is_some() {
        tmask = TRIGGER_BEFORE;
    }
    // A view: sqlite3ViewGetColumnNames, then sqlite3IsReadOnly.
    super::build::sqlite3_view_get_column_names(p, &mut tab_list)?;
    let tab = tab_list.a[0].p_tab.clone().expect("table");
    let is_view = super::build::is_view(&tab);
    super::build::sqlite3_is_read_only_view(p, &tab, p_trigger.as_ref())?;
    let has_trigger = p_trigger.is_some();
    p.v.b_is_reader = false;
    let has_select = !matches!(data, InsertData::List(_));
    p.begin_write_operation(has_select || has_trigger, tab.i_db.max(0));

    // The transfer optimization (template 2).
    if s.columns.is_empty()
        && let ast::InsertSource::Select(sel) = &s.source
        && !has_trigger
        && xfer_optimization(p, &tab, sel, on_error)?
    {
        // `goto insert_end`: an upsert is ignored (the parser only lets
        // one follow a SELECT with a WHERE clause, which is never
        // transferred, or a `WINDOW` clause).
        super::autoinc::autoincrement_end_toplevel(p);
        return Ok(());
    }

    // AUTOINCREMENT: the sequence counter register.
    let reg_autoinc = auto_inc_begin(p, &tab)?;

    // Registers for the rowid and the values of the new row.
    let mut reg_ins = p.n_mem + 1;
    let mut reg_rowid = reg_ins;
    p.n_mem += tab.n_col() + 1;
    if is_virtual {
        reg_rowid += 1;
        p.n_mem += 1;
    }
    let mut reg_data = reg_rowid + 1;

    let n_col = tab.n_col() as usize;
    let mut ipk_column: i32 = -1;
    let mut a_tab_col_map: Vec<i32> = Vec::new();
    // Whether the IDLIST columns are in storage order (TF_OOOHidden is
    // only set for virtual tables).
    let mut b_id_list_in_order = tab.tab_flags & TF_HAS_STORED == 0;
    if !s.columns.is_empty() {
        a_tab_col_map = vec![0; n_col];
        for (i, name) in s.columns.iter().enumerate() {
            match tab.column_index(name) {
                Some(j) => {
                    if a_tab_col_map[j] == 0 {
                        a_tab_col_map[j] = i as i32 + 1;
                    }
                    if i != j {
                        b_id_list_in_order = false;
                    }
                    if j as i16 == tab.i_pkey {
                        ipk_column = i as i32;
                    }
                    if tab.a_col[j].col_flags & COLFLAG_GENERATED != 0 {
                        let msg = format!(
                            "cannot INSERT into generated column \"{}\"",
                            tab.a_col[j].name
                        );
                        p.error_msg(msg.clone());
                        return Err(Error::Error(msg));
                    }
                }
                None => {
                    if is_rowid_name(name) && !without_rowid {
                        ipk_column = i as i32;
                        b_id_list_in_order = false;
                    } else {
                        return Err(Error::Error(format!(
                            "table {} has no column named {}",
                            insert_target_name(s),
                            name
                        )));
                    }
                }
            }
        }
    }

    // Figure out how many columns of data are supplied.
    let mut src_tab = -1;
    let mut use_temp_table = false;
    let mut reg_from_select = 0;
    let mut i_sd_parm = 0;
    let n_column: usize = match &mut data {
        InsertData::Multi(m) => {
            i_sd_parm = m.reg_return;
            reg_from_select = m.reg_result;
            let n = m.n_expr;
            // ExplainQueryPlan((pParse, 0, "SCAN %S", pItem)).
            crate::vm::planner::where_::sqlite3_vdbe_explain(
                p,
                0,
                format!("SCAN {}-ROW VALUES CLAUSE", m.n_row),
            );
            if b_id_list_in_order && n == n_col {
                reg_data = reg_from_select;
                reg_rowid = reg_data - 1;
                reg_ins = reg_rowid - i32::from(is_virtual);
            }
            // readsTable() is false: the VALUES rows are constants.
            if has_trigger {
                use_temp_table = true;
            }
            if use_temp_table {
                // Template 4: copy the co-routine's rows into a temp table.
                src_tab = p.n_tab;
                p.n_tab += 1;
                let reg_rec = p.get_temp_reg();
                let reg_temp_rowid = p.get_temp_reg();
                p.v.add_op2(OP_OpenEphemeral, src_tab, n as i32);
                let addr_l = p.v.add_op1(OP_Yield, i_sd_parm);
                p.v.add_op3(OP_MakeRecord, reg_from_select, n as i32, reg_rec);
                p.v.add_op2(OP_NewRowid, src_tab, reg_temp_rowid);
                p.v.add_op3(OP_Insert, src_tab, reg_rec, reg_temp_rowid);
                p.v.goto(addr_l);
                p.v.jump_here(addr_l);
                p.release_temp_reg(reg_rec);
                p.release_temp_reg(reg_temp_rowid);
            }
            n
        }
        InsertData::List(list) => match list {
            Some(list) => {
                let mut nc = NameContext {
                    p_src_list: None,
                    nc_flags: 0,
                };
                for e in list.iter_mut() {
                    sqlite3_resolve_expr_names(p, &mut nc, e)?;
                }
                list.len()
            }
            None => 0,
        },
        InsertData::Select(sel) => {
            // Subqueries area: run the SELECT as a co-routine (templates 3
            // and 4).
            if !super::auth::auth_select_before_prep(p)? {
                return Ok(());
            }
            super::select::sqlite3_select_prep_tree(p, sel)?;
            let reg_yield = p.alloc_mem();
            let addr_top = p.v.current_addr() + 1;
            p.v.add_op3(OP_InitCoroutine, reg_yield, 0, addr_top);
            let mut dest =
                super::select::sqlite3_select_dest_init(super::select::SRT_Coroutine, reg_yield);
            dest.i_sdst = if b_id_list_in_order { reg_data } else { 0 };
            dest.n_sdst = tab.n_col();
            super::select::sqlite3_select(p, sel, &mut dest)?;
            // `if( rc || db->mallocFailed || pParse->nErr ) goto insert_cleanup;`
            if let Some(e) = p.pending_coding_error() {
                return Err(e);
            }
            reg_from_select = dest.i_sdst;
            p.end_coroutine(reg_yield);
            p.v.jump_here(addr_top - 1);
            i_sd_parm = reg_yield;
            let n = sel.p_e_list.n_expr() as usize;
            if has_trigger || reads_table(p, &tab) {
                use_temp_table = true;
            }
            if use_temp_table {
                // Template 4: copy the co-routine's rows into a temp table.
                src_tab = p.n_tab;
                p.n_tab += 1;
                let reg_rec = p.get_temp_reg();
                let reg_temp_rowid = p.get_temp_reg();
                p.v.add_op2(OP_OpenEphemeral, src_tab, n as i32);
                let addr_l = p.v.add_op1(OP_Yield, i_sd_parm);
                p.v.add_op3(OP_MakeRecord, reg_from_select, n as i32, reg_rec);
                p.v.add_op2(OP_NewRowid, src_tab, reg_temp_rowid);
                p.v.add_op3(OP_Insert, src_tab, reg_rec, reg_temp_rowid);
                p.v.goto(addr_l);
                p.v.jump_here(addr_l);
                p.release_temp_reg(reg_rec);
                p.release_temp_reg(reg_temp_rowid);
            }
            n
        }
    };
    if s.columns.is_empty() && n_column > 0 {
        ipk_column = tab.i_pkey as i32;
        if ipk_column >= 0 && tab.tab_flags & TF_HAS_GENERATED != 0 {
            for i in (0..ipk_column as usize).rev() {
                if tab.a_col[i].col_flags & COLFLAG_NOINSERT != 0 {
                    ipk_column -= 1;
                }
            }
        }
        // The number of columns that take a value.
        let n_hidden = if tab.tab_flags & TF_HAS_GENERATED != 0 || is_virtual {
            tab.a_col
                .iter()
                .filter(|c| c.col_flags & COLFLAG_NOINSERT != 0)
                .count()
        } else {
            0
        };
        if n_column != n_col - n_hidden {
            let z_src = insert_target_name(s);
            return Err(Error::Error(format!(
                "table {} has {} columns but {} values were supplied",
                z_src,
                n_col - n_hidden,
                n_column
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

    // Initialize the count of rows to be inserted.
    let reg_row_count = super::delete::change_count_reg(p);

    // Unless this is a view, open the table and all its indexes.
    let mut a_reg_idx = Vec::new();
    let (mut i_data_cur, mut i_idx_cur) = (0, 0);
    if !is_view {
        let (n_idx, d, i) = sqlite3_open_table_and_indices(p, &tab, OP_OpenWrite, 0, -1, None)?;
        (i_data_cur, i_idx_cur) = (d, i);
        a_reg_idx.reserve(n_idx as usize + 1);
        for idx in &tab.p_index {
            p.n_mem += 1;
            a_reg_idx.push(p.n_mem);
            p.n_mem += idx.n_column as i32;
        }
        p.n_mem += 1;
        a_reg_idx.push(p.n_mem);
    }

    // UPSERT: analyze the conflict targets.
    if !upserts.is_empty() {
        if is_virtual {
            let msg = format!("UPSERT not implemented for virtual table \"{}\"", tab.name);
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
        if is_view {
            let msg = String::from("cannot UPSERT a view");
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
        // sqlite3HasExplicitNulls(pUpsert->pUpsertTarget)
        if let Some(first) = upserts[0].target_nulls_first {
            let msg = format!(
                "unsupported use of NULLS {}",
                if first { "FIRST" } else { "LAST" }
            );
            p.error_msg(msg.clone());
            return Err(Error::Error(msg));
        }
        tab_list.a[0].i_cursor = i_data_cur;
        for u in upserts.iter_mut() {
            u.reg_data = reg_data;
            u.i_data_cur = i_data_cur;
            u.i_idx_cur = i_idx_cur;
        }
        sqlite3_upsert_analyze_target(p, &mut tab_list, &mut upserts)?;
        for u in upserts.iter_mut() {
            u.p_upsert_src = Some(tab_list.clone());
        }
    }

    // The top of the insertion loop.
    let mut addr_ins_top = 0;
    let mut addr_cont = 0;
    if use_temp_table {
        addr_ins_top = p.v.add_op1(OP_Rewind, src_tab);
        addr_cont = p.v.current_addr();
    } else if has_select {
        addr_ins_top = p.v.add_op1(OP_Yield, i_sd_parm);
        addr_cont = addr_ins_top;
        if ipk_column >= 0 {
            p.v.add_op2(OP_Copy, reg_from_select + ipk_column, reg_rowid);
        }
    }

    // Compute the data of the ordinary columns, in storage order. The
    // rowid and the generated columns are computed later.
    let mut n_hidden = 0;
    let mut i_reg_store = reg_data;
    #[allow(clippy::needless_range_loop)] // mirrors insert.c's column loop
    for i in 0..n_col {
        if i as i16 == tab.i_pkey {
            p.v.add_op1(OP_SoftNull, i_reg_store);
            i_reg_store += 1;
            continue;
        }
        let col_flags = tab.a_col[i].col_flags;
        if col_flags & COLFLAG_NOINSERT != 0 {
            n_hidden += 1;
            if col_flags & COLFLAG_VIRTUAL != 0 {
                // Virtual columns do not participate in OP_MakeRecord.
                continue;
            } else if col_flags & COLFLAG_STORED != 0 {
                // Stored columns are computed later (no BEFORE triggers).
                i_reg_store += 1;
                continue;
            } else if s.columns.is_empty() {
                // Hidden columns that are not explicitly named in the
                // INSERT get their default value.
                let d = sqlite3_column_expr(p, &tab, i)?;
                code_factorable_opt(p, d.as_ref(), i_reg_store)?;
                i_reg_store += 1;
                continue;
            }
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
            i - n_hidden
        };
        if use_temp_table {
            p.v.add_op3(OP_Column, src_tab, k as i32, i_reg_store);
        } else if has_select {
            if reg_from_select != reg_data {
                p.v.add_op2(OP_SCopy, reg_from_select + k as i32, i_reg_store);
            }
        } else {
            let InsertData::List(Some(list)) = &data else {
                unreachable!("values list")
            };
            let x = list[k].clone();
            let y = sqlite3_expr_code_target(p, Some(&x), i_reg_store)?;
            if y != i_reg_store {
                let op = if x.has(EP_Subquery) {
                    OP_Copy
                } else {
                    OP_SCopy
                };
                p.v.add_op2(op, y, i_reg_store);
            }
        }
        i_reg_store += 1;
    }

    let end_of_loop = p.make_label();
    // Triggers area: run the BEFORE triggers.
    if tmask & TRIGGER_BEFORE != 0 {
        let reg_cols = p.get_temp_range(tab.n_col() + 1);
        // The NEW.* row; a NULL INTEGER PRIMARY KEY is -1 here.
        if ipk_column < 0 {
            p.v.add_op2(OP_Integer, -1, reg_cols);
        } else {
            if use_temp_table {
                p.v.add_op3(OP_Column, src_tab, ipk_column, reg_cols);
            } else {
                let InsertData::List(Some(list)) = &data else {
                    unreachable!("values list")
                };
                let ipk = list[ipk_column as usize].clone();
                sqlite3_expr_code(p, &ipk, reg_cols)?;
            }
            let addr1 = p.v.add_op1(OP_NotNull, reg_cols);
            p.v.add_op2(OP_Integer, -1, reg_cols);
            p.v.jump_here(addr1);
            p.v.add_op1(OP_MustBeInt, reg_cols);
            p.may_abort();
        }
        p.v.add_op3(OP_Copy, reg_rowid + 1, reg_cols + 1, tab.n_nv_col() - 1);
        // The generated columns of the NEW.* row.
        if tab.tab_flags & TF_HAS_GENERATED != 0 {
            sqlite3_compute_generated_columns(p, reg_cols + 1, &tab)?;
        }
        // An INSERT on a view with an INSTEAD OF INSERT trigger makes no
        // conversions before assembling the record.
        if !is_view {
            sqlite3_table_affinity(p, &tab, reg_cols + 1);
        }
        if is_virtual {
            // The virtual table's RETURNING trigger (its only one).
            super::returning::code_returning_trigger(p, &tab, reg_cols - tab.n_col() - 1, true)?;
        } else {
            super::trigger::sqlite3_code_row_trigger(
                p,
                p_trigger.as_ref().expect("triggers"),
                super::trigger::TK_INSERT,
                None,
                TRIGGER_BEFORE,
                &tab,
                reg_cols - tab.n_col() - 1,
                on_error,
                end_of_loop,
            )?;
        }
        p.release_temp_range(reg_cols, tab.n_col() + 1);
    }
    // A view has no row to write: only its INSTEAD OF triggers fire.
    if !is_view {
        // Compute the new rowid.
        let mut append_flag = false;
        if is_virtual {
            // The row that the VUpdate opcode will delete: none.
            p.v.add_op2(OP_Null, 0, reg_ins);
        }
        if ipk_column >= 0 {
            if use_temp_table {
                p.v.add_op3(OP_Column, src_tab, ipk_column, reg_rowid);
            } else if has_select {
                // Already copied at the top of the loop.
            } else {
                let InsertData::List(Some(list)) = &data else {
                    unreachable!("values list")
                };
                let ipk = list[ipk_column as usize].clone();
                if ipk.op == TK_NULL && !is_virtual {
                    p.v.add_op3(OP_NewRowid, i_data_cur, reg_rowid, reg_autoinc);
                    append_flag = true;
                } else {
                    sqlite3_expr_code(p, &ipk, reg_rowid)?;
                }
            }
            if !append_flag {
                if !is_virtual {
                    let addr1 = p.v.add_op1(OP_NotNull, reg_rowid);
                    p.v.add_op3(OP_NewRowid, i_data_cur, reg_rowid, reg_autoinc);
                    p.v.jump_here(addr1);
                } else {
                    let addr1 = p.v.current_addr();
                    p.v.add_op2(OP_IsNull, reg_rowid, addr1 + 2);
                }
                p.v.add_op1(OP_MustBeInt, reg_rowid);
                p.may_abort();
            }
        } else if without_rowid || is_virtual {
            p.v.add_op2(OP_Null, 0, reg_rowid);
        } else {
            p.v.add_op3(OP_NewRowid, i_data_cur, reg_rowid, reg_autoinc);
            append_flag = true;
        }
        auto_inc_step(p, reg_autoinc, reg_rowid);

        // The generated columns, once every other column (and the rowid) is
        // known.
        if tab.tab_flags & TF_HAS_GENERATED != 0 {
            sqlite3_compute_generated_columns(p, reg_rowid + 1, &tab)?;
        }

        // Constraint checks and the insertion.
        if is_virtual {
            let vt = tab.vtab.clone().expect("virtual table");
            super::vtab::sqlite3_vtab_make_writable(p, &tab);
            p.v.add_op4(
                OP_VUpdate,
                1,
                tab.n_col() + 2,
                reg_ins,
                crate::vm::vdbe::P4::Vtab(vt),
            );
            p.v.change_p5(if on_error == OE_DEFAULT {
                OE_ABORT
            } else {
                on_error
            } as u16);
            p.may_abort();
        } else {
            let mut is_replace = false;
            sqlite3_generate_constraint_checks_full(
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
                &mut is_replace,
                None,
                if upserts.is_empty() {
                    None
                } else {
                    Some(&mut upserts)
                },
            )?;
            // Triggers/FK area: the foreign-key checks; the seek result is unusable
            // after a REPLACE when sub-programs (which may move cursors) exist.
            super::fkey::sqlite3_fk_check(p, &tab, 0, reg_ins, None, false)?;
            let b_use_seek = !is_replace || !super::trigger::sqlite3_vdbe_has_sub_program(p);
            sqlite3_complete_insertion(
                p,
                &tab,
                i_data_cur,
                i_idx_cur,
                reg_ins,
                &a_reg_idx,
                0,
                append_flag,
                b_use_seek,
            );
        }
    }

    // Update the count of rows that are inserted.
    if reg_row_count != 0 {
        p.v.add_op2(OP_AddImm, reg_row_count, 1);
    }

    // Triggers area: the AFTER triggers (the RETURNING trigger included;
    // a virtual table's fired BEFORE).
    if let Some(list) = &p_trigger
        && !is_virtual
    {
        super::trigger::sqlite3_code_row_trigger(
            p,
            list,
            super::trigger::TK_INSERT,
            None,
            TRIGGER_AFTER,
            &tab,
            reg_data - 2 - tab.n_col(),
            on_error,
            end_of_loop,
        )?;
    }

    // The bottom of the insertion loop.
    p.resolve_label(end_of_loop);
    if use_temp_table {
        p.v.add_op2(OP_Next, src_tab, addr_cont);
        p.v.jump_here(addr_ins_top);
        p.v.add_op1(OP_Close, src_tab);
    } else if has_select {
        p.v.goto(addr_cont);
        p.v.jump_here(addr_ins_top);
    }

    super::autoinc::autoincrement_end_toplevel(p);
    if reg_row_count != 0 {
        super::delete::sqlite3_code_change_count(p, reg_row_count, "rows inserted");
    }
    Ok(())
}

/// `readsTable`: whether the program so far opens table `tab` (or one of
/// its indexes) for reading (subqueries area: `INSERT … SELECT`).
fn reads_table(p: &mut Parse, tab: &Table) -> bool {
    let i_end = p.v.current_addr();
    for i in 1..i_end {
        let op = p.v.get_op(i);
        if op.opcode == OP_OpenRead && op.p3 == tab.i_db {
            let tnum = op.p2 as u32;
            if tnum == tab.tnum || tab.p_index.iter().any(|ix| ix.tnum == tnum) {
                return true;
            }
        }
        if op.opcode == OP_VOpen
            && let (crate::vm::vdbe::P4::Vtab(a), Some(b)) = (&op.p4, tab.vtab.as_ref())
            && Rc::ptr_eq(a, b)
        {
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// The transfer optimization.

/// The `eCType` of a STRICT column (`COLTYPE_*`: 0 = none/ANY, then BLOB,
/// INT, INTEGER, REAL, TEXT).
fn col_ctype(c: &Column) -> u8 {
    // A custom type is COLTYPE_CUSTOM (0).
    let Some(z) = c.std_type() else {
        return 0;
    };
    const NAMES: [&str; 6] = ["ANY", "BLOB", "INT", "INTEGER", "REAL", "TEXT"];
    NAMES
        .iter()
        .position(|n| n.eq_ignore_ascii_case(z))
        .map_or(0, |i| i as u8)
}

/// `sqlite3ColumnColl` compared with `sqlite3_stricmp` (NULL == NULL).
fn same_coll(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        _ => false,
    }
}

/// `xferCompatibleIndex`.
fn xfer_compatible_index(dest: &Index, src: &Index) -> bool {
    if dest.n_key_col != src.n_key_col || dest.n_column != src.n_column {
        return false;
    }
    if dest.on_error != src.on_error {
        return false;
    }
    for i in 0..src.n_column as usize {
        if src.ai_column[i] != dest.ai_column[i] {
            return false;
        }
        if src.ai_column[i] == XN_EXPR && src.a_col_expr.get(i) != dest.a_col_expr.get(i) {
            return false;
        }
        if src.a_sort_order[i] != dest.a_sort_order[i] {
            return false;
        }
        if !src.coll_name(i).eq_ignore_ascii_case(dest.coll_name(i)) {
            return false;
        }
    }
    src.p_part_idx_where == dest.p_part_idx_where
}

/// Whether an (unresolved) CHECK expression mentions a rowid alias of a
/// table without an INTEGER PRIMARY KEY (`xferCheckRowid`).
fn ast_references_rowid(e: &ast::Expr, tab: &Table) -> bool {
    if let ast::Expr::Column { column, .. } = e
        && tab.column_index(column).is_none()
        && is_rowid_name(column)
    {
        return true;
    }
    let mut found = false;
    e.for_each_child(|x| found |= ast_references_rowid(x, tab));
    found
}

/// `xferCompatibleCheck`.
fn xfer_compatible_check(dest: &Table, src: &Table) -> bool {
    if src.checks != dest.checks {
        return false;
    }
    if dest.i_pkey < 0 && dest.checks.iter().any(|e| ast_references_rowid(e, dest)) {
        return false;
    }
    true
}

/// `xferOptimization`: try `INSERT INTO dest SELECT * FROM src`. Returns
/// `Ok(true)` when the transfer code was generated and is the whole
/// statement; `Ok(false)` when the general path must run instead (in which
/// case nothing has been emitted: the "only if the destination is empty"
/// variant is reported as `Unsupported` by the caller's fallback, since
/// that path needs the general INSERT … SELECT code after it).
fn xfer_optimization(
    p: &mut Parse,
    dest: &Rc<Table>,
    sel: &ast::Select,
    mut on_error: u8,
) -> Result<bool> {
    if !sel.ctes.is_empty() {
        return Ok(false);
    }
    // xfer opt does not play well with PRAGMA count_changes.
    if p.trig.db_flags & super::trigger::SQLITE_CountRows != 0 {
        return Ok(false);
    }
    if on_error == OE_DEFAULT {
        if dest.i_pkey >= 0 {
            on_error = dest.key_conf;
        }
        if on_error == OE_DEFAULT {
            on_error = OE_ABORT;
        }
    }
    let Some(from) = &sel.from else {
        return Ok(false);
    };
    if !from.joins.is_empty() {
        return Ok(false);
    }
    let item = &from.first;
    if item.subquery.is_some() || item.tvf_args.is_some() {
        return Ok(false);
    }
    if matches!(item.index_hint, Some(ast::IndexHint::IndexedBy(_))) {
        return Ok(false);
    }
    if sel.where_clause.is_some()
        || !sel.order_by.is_empty()
        || !sel.group_by.is_empty()
        || sel.limit.is_some()
        || !sel.compound.is_empty()
        || sel.distinct
        || sel.having.is_some()
    {
        return Ok(false);
    }
    if sel.columns.len() != 1 || !matches!(sel.columns[0], ast::ResultColumn::Wildcard) {
        return Ok(false);
    }
    // The semantic checks.
    let src = match super::build::sqlite3_locate_db(p, item.schema.as_deref(), &item.name) {
        Ok(super::build::Located::Table(t)) => t,
        // `!IsOrdinaryTable(pSrc)`: a view is never transferred (nor is
        // a view the destination: HasRowid of both holds).
        Ok(super::build::Located::View(..) | super::build::Located::Missing(_)) => {
            return Ok(false);
        }
        // A virtual table (the only objects `sqlite3_locate_db` declines,
        // connected or not): `sqlite3LocateTableItem` finds it without
        // connecting, and `!IsOrdinaryTable(pSrc)` rejects it; the general
        // INSERT … SELECT reports any error.
        Err(_) => return Ok(false),
    };
    if src.tnum == dest.tnum && src.i_db == dest.i_db {
        return Ok(false);
    }
    if dest.has_rowid() != src.has_rowid() {
        return Ok(false);
    }
    // `!IsOrdinaryTable(pSrc)`: a virtual table is never transferred.
    if src.is_virtual() {
        return Ok(false);
    }
    if dest.n_col() != src.n_col() || dest.i_pkey != src.i_pkey {
        return Ok(false);
    }
    if dest.tab_flags & TF_STRICT != 0 {
        if src.tab_flags & TF_STRICT == 0 {
            return Ok(false);
        }
        for (d, s) in dest.a_col.iter().zip(&src.a_col) {
            let (dt, st) = (col_ctype(d), col_ctype(s));
            if dt == 0 || dt == st || (dt == 2 && st == 3) || (dt == 3 && st == 2) {
                continue;
            }
            return Ok(false);
        }
    }
    for (i, (dc, sc)) in dest.a_col.iter().zip(&src.a_col).enumerate() {
        if dc.col_flags & COLFLAG_GENERATED != sc.col_flags & COLFLAG_GENERATED {
            return Ok(false);
        }
        if dc.col_flags & COLFLAG_GENERATED != 0 && dc.generated != sc.generated {
            return Ok(false);
        }
        if dc.affinity != sc.affinity {
            return Ok(false);
        }
        if !same_coll(dc.z_coll.as_deref(), sc.z_coll.as_deref()) {
            return Ok(false);
        }
        if dc.not_null != OE_NONE && sc.not_null == OE_NONE {
            return Ok(false);
        }
        if dc.col_flags & COLFLAG_GENERATED == 0 && i > 0 {
            match (&dc.default, &sc.default) {
                (None, None) => {}
                (Some(_), Some(_)) if dc.default_text == sc.default_text => {}
                _ => return Ok(false),
            }
        }
    }
    let mut dest_has_unique_idx = false;
    for di in &dest.p_index {
        if di.is_unique() {
            dest_has_unique_idx = true;
        }
        let Some(si) = src.p_index.iter().find(|si| xfer_compatible_index(di, si)) else {
            return Ok(false);
        };
        // (Corrupt schema: two indexes on the same b-tree.)
        if si.tnum == di.tnum && src.i_db == dest.i_db {
            return Ok(false);
        }
    }
    if !dest.checks.is_empty() && !xfer_compatible_check(dest, &src) {
        return Ok(false);
    }
    // Triggers/FK area: no transfer while foreign key processing is needed.
    if super::fkey::sqlite3_fk_required(p, dest, None, false)? != 0 {
        return Ok(false);
    }
    if p.auth.x_auth.is_some() {
        use super::auth::{SQLITE_OK, auth_check, auth_error, sqlite3_auth_read_col};
        if !auth_check(p, super::auth::action::SELECT, None, None, None)? {
            return Ok(false);
        }
        for c in &src.a_col {
            match sqlite3_auth_read_col(p, &src.name, &c.name, src.i_db) {
                SQLITE_OK => {}
                super::auth::SQLITE_IGNORE => return Ok(false),
                _ => return Err(auth_error(p)),
            }
        }
    }
    // Generate the transfer.
    let i_db_src = src.i_db.max(0);
    let i_db_dest = dest.i_db.max(0);
    p.code_verify_schema(i_db_src);
    let i_src = p.n_tab;
    p.n_tab += 1;
    let i_dest = p.n_tab;
    p.n_tab += 1;
    let reg_autoinc = auto_inc_begin(p, dest)?;
    let reg_data = p.get_temp_reg();
    p.v.add_op2(OP_Null, 0, reg_data);
    let reg_rowid = p.get_temp_reg();
    sqlite3_open_table(p, i_dest, i_db_dest, dest, OP_OpenWrite);
    debug_assert!(dest.has_rowid() || dest_has_unique_idx);
    // The destination must be initially empty when (1) it has indexes but
    // no INTEGER PRIMARY KEY, (2) it has a unique index, or (3) the
    // conflict resolution is neither ABORT nor ROLLBACK; otherwise the
    // general INSERT … SELECT that follows runs instead.
    let mut empty_dest_test = 0;
    let vacuum = p.vars.conn_ext.as_ref().is_some_and(|e| e.vacuum.get());
    if !vacuum
        && ((dest.i_pkey < 0 && !dest.p_index.is_empty())
            || dest_has_unique_idx
            || (on_error != OE_ABORT && on_error != OE_ROLLBACK))
    {
        let addr1 = p.v.add_op2(OP_Rewind, i_dest, 0);
        empty_dest_test = p.v.add_op0(OP_Goto);
        p.v.jump_here(addr1);
    }
    let mut empty_src_test = 0;
    if src.has_rowid() {
        sqlite3_open_table(p, i_src, i_db_src, &src, OP_OpenRead);
        empty_src_test = p.v.add_op2(OP_Rewind, i_src, 0);
        let addr1;
        if dest.i_pkey >= 0 {
            addr1 = p.v.add_op2(OP_Rowid, i_src, reg_rowid);
            let addr2 = p.v.add_op3(OP_NotExists, i_dest, 0, reg_rowid);
            sqlite3_rowid_constraint(p, on_error, dest);
            p.v.jump_here(addr2);
            auto_inc_step(p, reg_autoinc, reg_rowid);
        } else if dest.p_index.is_empty() {
            addr1 = p.v.add_op2(OP_NewRowid, i_dest, reg_rowid);
        } else {
            addr1 = p.v.add_op2(OP_Rowid, i_src, reg_rowid);
        }
        // SQLITE_ENABLE_PREUPDATE_HOOK: OP_RowData rather than OP_RowCell.
        let ins_flags = OPFLAG_NCHANGE | OPFLAG_LASTROWID | OPFLAG_APPEND;
        p.v.add_op3(OP_RowData, i_src, reg_data, 1);
        p.v.add_op3(OP_Insert, i_dest, reg_data, reg_rowid);
        let addr = p.v.current_addr() - 1;
        p.v.change_p4(addr, P4::Table(dest.clone()));
        p.v.change_p5(ins_flags);
        p.v.add_op2(OP_Next, i_src, addr1);
        p.v.add_op2(OP_Close, i_src, 0);
        p.v.add_op2(OP_Close, i_dest, 0);
    } else {
        sqlite3_table_lock(p, i_db_dest, dest.tnum, true, &dest.name);
        sqlite3_table_lock(p, i_db_src, src.tnum, false, &src.name);
    }
    for di in &dest.p_index {
        let si = src
            .p_index
            .iter()
            .find(|si| xfer_compatible_index(di, si))
            .expect("checked above")
            .clone();
        p.v.add_op3(OP_OpenRead, i_src, si.tnum as i32, i_db_src);
        sqlite3_vdbe_set_p4_key_info(p, &si)?;
        p.v.comment(si.name.clone());
        p.v.add_op3(OP_OpenWrite, i_dest, di.tnum as i32, i_db_dest);
        sqlite3_vdbe_set_p4_key_info(p, di)?;
        p.v.change_p5(OPFLAG_BULKCSR);
        p.v.comment(di.name.clone());
        let a1 = p.v.add_op2(OP_Rewind, i_src, 0);
        let mut idx_ins_flags = 0;
        if !src.has_rowid() && di.idx_type == SQLITE_IDXTYPE_PRIMARYKEY {
            idx_ins_flags |= OPFLAG_NCHANGE;
        }
        p.v.add_op3(OP_RowData, i_src, reg_data, 1);
        if !dest.has_rowid() && di.is_primary_key() {
            // codeWithoutRowidPreupdate
            let r = p.get_temp_reg();
            p.v.add_op2(OP_Integer, 0, r);
            p.v.add_op3(OP_Insert, i_dest, reg_data, r);
            let addr = p.v.current_addr() - 1;
            p.v.change_p4(addr, P4::Table(dest.clone()));
            p.v.change_p5(OPFLAG_ISNOOP);
            p.release_temp_reg(r);
        }
        p.v.add_op2(OP_IdxInsert, i_dest, reg_data);
        p.v.change_p5(idx_ins_flags | OPFLAG_APPEND);
        p.v.add_op2(OP_Next, i_src, a1 + 1);
        p.v.jump_here(a1);
        p.v.add_op2(OP_Close, i_src, 0);
        p.v.add_op2(OP_Close, i_dest, 0);
    }
    if empty_src_test != 0 {
        p.v.jump_here(empty_src_test);
    }
    p.release_temp_reg(reg_rowid);
    p.release_temp_reg(reg_data);
    if empty_dest_test != 0 {
        sqlite3_autoincrement_end(p);
        p.v.add_op2(OP_Halt, 0, 0);
        p.v.jump_here(empty_dest_test);
        p.v.add_op2(OP_Close, i_dest, 0);
        Ok(false)
    } else {
        Ok(true)
    }
}

/// `%S` of the INSERT's target as written: its alias, else `db.name` when
/// qualified.
fn insert_target_name(s: &ast::Insert) -> String {
    match (&s.alias, &s.schema) {
        (Some(a), _) => a.clone(),
        (None, Some(z)) => format!("{z}.{}", s.table),
        (None, None) => s.table.clone(),
    }
}
