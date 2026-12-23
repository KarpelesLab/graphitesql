//! Foreign keys (fkey.c): the immediate/deferred constraint counters
//! (`sqlite3FkCheck`), the parent-key actions coded as trigger sub-programs
//! (`sqlite3FkActions`), and the helpers the DML compilers consult
//! (`sqlite3FkRequired`, `sqlite3FkOldmask`).

use super::Parse;
use super::build::{
    add_affinity_op, sqlite3_index_affinity_str, sqlite3_open_table, sqlite3_vdbe_set_p4_key_info,
};
use super::from::sqlite3_expr_and;
use super::insert::sqlite3_halt_constraint;
use super::resolve::{NameContext, sqlite3_resolve_expr_names};
use super::tree::*;
use super::trigger::{
    SQLITE_DeferFKs, SQLITE_FkNoAction, SQLITE_ForeignKeys, TK_DELETE, TK_UPDATE,
    sqlite3_code_row_trigger_direct, sqlite3_triggers_exist,
};
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::planner::{sqlite3_where_begin, sqlite3_where_end};
use crate::vm::schema::*;
use crate::vm::vdbe::P4;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// `SQLITE_CONSTRAINT_FOREIGNKEY`.
pub const SQLITE_CONSTRAINT_FOREIGNKEY: i32 = 787;
/// `P5_ConstraintFK`.
const P5_ConstraintFK: u16 = 4;
/// Tokens of the synthesized action triggers (`pFKey->apTrigger[]`) start
/// here; schema triggers use small positive tokens.
const FK_TRIGGER_TOKEN_BASE: usize = 1 << 30;

fn fk_enabled(p: &Parse) -> bool {
    p.trig.db_flags & SQLITE_ForeignKeys != 0
}

/// The child table of `fk` and `aCol[].iFrom`, the child column of each
/// key column.
fn fk_from_cols(p: &Parse, fk: &FKey) -> Result<(Rc<Table>, Vec<i32>)> {
    // `pFKey->pFrom`: the table (of whichever database: TEMP, main or an
    // attached one) whose list holds this very key.
    let child = (0..p.n_db())
        .filter_map(|i| {
            p.db_schema(i)
                .find_table(&fk.z_from)
                .filter(|t| t.p_fkey.iter().any(|k| core::ptr::eq(&**k, fk)))
                .cloned()
        })
        .next()
        // A key of a table rebuilt from its definition (DROP TABLE): by name.
        .or_else(|| {
            p.db_search_order(None)
                .into_iter()
                .find_map(|i| p.db_schema(i).find_table(&fk.z_from).cloned())
        })
        .ok_or_else(|| super::internal_error("foreign key without its child table"))?;
    // CREATE TABLE checked the child columns ("unknown column %s in foreign
    // key definition") and their number ("number of columns in foreign key
    // does not match …"), and so does the schema load.
    let mut out = Vec::with_capacity(fk.child_cols.len());
    for c in &fk.child_cols {
        match child.column_index(c) {
            Some(j) => out.push(j as i32),
            None => return Err(super::internal_error("foreign key column")),
        }
    }
    if out.is_empty() || (!fk.parent_cols.is_empty() && fk.parent_cols.len() != out.len()) {
        return Err(super::internal_error("foreign key shape"));
    }
    Ok((child, out))
}

/// `sqlite3FkReferences`: the foreign keys whose parent is `tab`, most
/// recently created first (the `fkeyHash` chain).
pub fn sqlite3_fk_references(p: &Parse, tab: &Table) -> Result<Vec<Rc<FKey>>> {
    let schema = p.db_schema(tab.i_db.max(0));
    if schema
        .fk_unmodelled_parents
        .iter()
        .any(|n| n.eq_ignore_ascii_case(&tab.name))
    {
        // A child table the schema load could not build (a definition
        // SQLite refuses to load at all).
        return Err(Error::Corrupt(format!(
            "malformed database schema ({})",
            tab.name
        )));
    }
    let mut out: Vec<Rc<FKey>> = Vec::new();
    for t in &schema.tables {
        // `pFKey` is in reverse declaration order: walk it backwards to get
        // creation order.
        for k in t.p_fkey.iter().rev() {
            if k.z_to.eq_ignore_ascii_case(&tab.name) {
                out.push(k.clone());
            }
        }
    }
    out.reverse();
    Ok(out)
}

/// What `sqlite3FkLocateIndex` finds: the parent index (`None`: the
/// INTEGER PRIMARY KEY) and, for a composite key, the child column of each
/// index column.
type FkIndex = (Option<Rc<Index>>, Option<Vec<i32>>);

/// `sqlite3FkLocateIndex`. `Ok(None)` when no index fits and triggers are
/// disabled; otherwise that is the "foreign key mismatch" error.
pub(crate) fn sqlite3_fk_locate_index(
    p: &mut Parse,
    parent: &Table,
    fk: &FKey,
    want_ai_col: bool,
) -> Result<Option<FkIndex>> {
    let (_, i_from) = fk_from_cols(p, fk)?;
    let n_col = i_from.len();
    let z_key = fk.parent_cols.first();
    // A single-column key maps to the IPK when it names it (or nothing).
    if n_col == 1 && parent.i_pkey >= 0 {
        match z_key {
            None => return Ok(Some((None, None))),
            Some(k)
                if parent.a_col[parent.i_pkey as usize]
                    .name
                    .eq_ignore_ascii_case(k) =>
            {
                return Ok(Some((None, None)));
            }
            _ => {}
        }
    }
    let mut ai_col: Option<Vec<i32>> = if n_col > 1 && want_ai_col {
        Some(vec![0; n_col])
    } else {
        None
    };
    let mut found: Option<Rc<Index>> = None;
    for idx in &parent.p_index {
        if idx.n_key_col as usize != n_col || !idx.is_unique() || idx.p_part_idx_where.is_some() {
            continue;
        }
        if z_key.is_none() {
            // Implicitly mapped to the PRIMARY KEY.
            if idx.is_primary_key() {
                if let Some(a) = &mut ai_col {
                    a.copy_from_slice(&i_from);
                }
                found = Some(idx.clone());
                break;
            }
        } else {
            let mut i = 0;
            while i < n_col {
                let i_col = idx.ai_column[i];
                if i_col < 0 {
                    break;
                }
                // The index must use the column's default collation.
                let z_dflt = parent.a_col[i_col as usize]
                    .z_coll
                    .as_deref()
                    .unwrap_or("BINARY");
                if !idx.coll_name(i).eq_ignore_ascii_case(z_dflt) {
                    break;
                }
                let z_idx_col = &parent.a_col[i_col as usize].name;
                let Some(j) = fk
                    .parent_cols
                    .iter()
                    .position(|c| c.eq_ignore_ascii_case(z_idx_col))
                else {
                    break;
                };
                if let Some(a) = &mut ai_col {
                    a[i] = i_from[j];
                }
                i += 1;
            }
            if i == n_col {
                found = Some(idx.clone());
                break;
            }
        }
    }
    match found {
        Some(idx) => Ok(Some((Some(idx), ai_col))),
        None => {
            if !p.trig.disable_triggers {
                return Err(fk_mismatch(p, fk));
            }
            Ok(None)
        }
    }
}

/// The `foreign key mismatch` error of `sqlite3FkLocateIndex`.
pub(crate) fn fk_mismatch(p: &mut Parse, fk: &FKey) -> Error {
    let msg = format!(
        "foreign key mismatch - \"{}\" referencing \"{}\"",
        fk.z_from.replace('"', "\"\""),
        fk.z_to.replace('"', "\"\"")
    );
    p.error_msg(msg.clone());
    Error::Error(msg)
}

/// Whether the statement halts at the first violation of the immediate
/// key `fk` (`!isDeferred && !DeferFKs && !pToplevel && !isMultiWrite`).
fn fk_halts_at_once(p: &Parse, fk: &FKey) -> bool {
    !fk.is_deferred && p.trig.db_flags & SQLITE_DeferFKs == 0 && !p.trig.is_sub && !p.is_multi_write
}

/// `fkLookupParent`: look up the parent row of the child row at
/// `reg_data`, adjusting the constraint counter by `n_incr` when missing.
#[allow(clippy::too_many_arguments)]
fn fk_lookup_parent(
    p: &mut Parse,
    from: &Table,
    parent: &Table,
    idx: Option<&Rc<Index>>,
    fk: &FKey,
    ai_col: &[i32],
    reg_data: i32,
    n_incr: i32,
    is_ignore: bool,
) -> Result<()> {
    let i_cur = p.n_tab - 1;
    let i_ok = p.make_label();
    let is_self = parent.name.eq_ignore_ascii_case(&fk.z_from);
    let n_col = ai_col.len() as i32;
    if n_incr < 0 {
        // Removing a child row can only fix a violation: skip the lookup
        // when there are none.
        p.v.add_op2(OP_FkIfZero, i32::from(fk.is_deferred), i_ok);
    }
    // The register of child column `c` (`sqlite3TableColumnToStorage`).
    let reg_of = |c: i32| i32::from(from.column_to_storage(c as i16)) + reg_data + 1;
    for &c in ai_col {
        p.v.add_op2(OP_IsNull, reg_of(c), i_ok);
    }
    // isIgnore (the authorizer ignores a parent key column): pretend the
    // parent table holds only NULLs.
    match idx {
        _ if is_ignore => {}
        None => {
            // The parent key is the INTEGER PRIMARY KEY.
            let reg_temp = p.get_temp_reg();
            p.v.add_op2(OP_SCopy, reg_of(ai_col[0]), reg_temp);
            let i_must_be_int = p.v.add_op2(OP_MustBeInt, reg_temp, 0);
            if is_self && n_incr == 1 {
                // A row that is its own parent.
                p.v.add_op3(OP_Eq, reg_data, i_ok, reg_temp);
                p.v.change_p5(SQLITE_NOTNULL as u16);
            }
            sqlite3_open_table(p, i_cur, parent.i_db, parent, OP_OpenRead);
            p.v.add_op3(OP_NotExists, i_cur, 0, reg_temp);
            p.v.goto(i_ok);
            let here = p.v.current_addr() - 2;
            p.v.jump_here(here);
            p.v.jump_here(i_must_be_int);
            p.release_temp_reg(reg_temp);
        }
        Some(idx) => {
            let reg_temp = p.get_temp_range(n_col);
            p.v.add_op3(OP_OpenRead, i_cur, idx.tnum as i32, parent.i_db);
            sqlite3_vdbe_set_p4_key_info(p, idx)?;
            for (i, &c) in ai_col.iter().enumerate() {
                p.v.add_op2(OP_Copy, reg_of(c), reg_temp + i as i32);
            }
            let aff = sqlite3_index_affinity_str(parent, idx);
            add_affinity_op(p, OP_Affinity, reg_temp, n_col, 0, &aff[..n_col as usize]);
            if is_self && n_incr == 1 {
                // A row that is its own parent: compare the new key with the
                // parent key columns of the same row.
                let i_jump = p.v.current_addr() + n_col + 1;
                for i in 0..n_col as usize {
                    // The KeyInfo just set resolved every collation.
                    let coll = p.locate_coll_seq(idx.coll_name(i)).ok_or_else(|| {
                        Error::Error(format!("no such collation sequence: {}", idx.coll_name(i)))
                    })?;
                    let i_child = reg_temp + i as i32;
                    let i_parent = if idx.ai_column[i] == parent.i_pkey {
                        // A composite parent key that includes the IPK.
                        reg_data
                    } else {
                        1 + reg_data + i32::from(parent.column_to_storage(idx.ai_column[i]))
                    };
                    p.v.add_op4(OP_Ne, i_child, i_jump, i_parent, P4::CollSeq(coll));
                    p.v.change_p5(SQLITE_JUMPIFNULL as u16);
                }
                p.v.goto(i_ok);
            }
            p.v.add_op4_int(OP_Found, i_cur, i_ok, reg_temp, n_col);
            p.release_temp_range(reg_temp, n_col);
        }
    }
    if fk_halts_at_once(p, fk) {
        // An INSERT of a single row: halt at once.
        sqlite3_halt_constraint(
            p,
            SQLITE_CONSTRAINT_FOREIGNKEY,
            OE_ABORT,
            "",
            P5_ConstraintFK,
        );
        let last = p.v.current_addr() - 1;
        p.v.change_p4(last, P4::NotUsed);
    } else {
        if n_incr > 0 && !fk.is_deferred {
            p.may_abort();
        }
        p.v.add_op2(OP_FkCounter, i32::from(fk.is_deferred), n_incr);
    }
    p.resolve_label(i_ok);
    p.v.add_op1(OP_Close, i_cur);
    Ok(())
}

/// `sqlite3ExprAddCollateString`.
fn add_collate(e: Expr, z: &str) -> Expr {
    let mut c = Expr::pexpr(TK_COLLATE, Some(e), None);
    c.u_token = Some(z.to_string());
    c.flags |= EP_Collate | EP_Skip;
    c
}

/// `exprTableRegister`: column `i_col` of the `tab` row at `reg_base`.
fn expr_table_register(tab: &Table, reg_base: i32, i_col: i32) -> Expr {
    let mut e = Expr::leaf(TK_REGISTER);
    if i_col >= 0 && i_col != tab.i_pkey as i32 {
        let col = &tab.a_col[i_col as usize];
        e.i_table = reg_base + i32::from(tab.column_to_storage(i_col as i16)) + 1;
        e.aff_expr = col.affinity;
        let z_coll = col.z_coll.as_deref().unwrap_or("BINARY").to_string();
        add_collate(e, &z_coll)
    } else {
        e.i_table = reg_base;
        e.aff_expr = SQLITE_AFF_INTEGER;
        e
    }
}

/// `fkUsesLhsAffinity`.
fn fk_uses_lhs_affinity(p1: &Table, i_col1: i32, p2: &Table, i_col2: i32) -> bool {
    let aff1 = if i_col1 >= 0 {
        p1.a_col[i_col1 as usize].affinity
    } else {
        SQLITE_AFF_NUMERIC
    };
    let aff2 = p2.a_col[i_col2 as usize].affinity;
    if aff1 >= SQLITE_AFF_NUMERIC {
        return true;
    }
    if aff2 >= SQLITE_AFF_NUMERIC {
        return false;
    }
    aff1 == aff2 || aff1 == SQLITE_AFF_BLOB
}

/// `fkChildKeyIsIndexed`.
fn fk_child_key_is_indexed(tab: &Table, i_col: i32) -> bool {
    if i_col == tab.i_pkey as i32 {
        return true;
    }
    tab.p_index.iter().any(|idx| {
        idx.ai_column[0] as i32 == i_col
            && idx.p_part_idx_where.is_none()
            && idx.coll_name(0).eq_ignore_ascii_case("BINARY")
    })
}

/// The shape `fkParentChildEq` builds: `None` for `L = R`, `Some(false)`
/// for `L = +R`, `Some(true)` for `L = +R AND R COLLATE BINARY IN (+L,
/// +CAST(L AS NUMERIC))`.
fn fk_eq_shape(
    tab: &Table,
    i_col: i32,
    child: &Table,
    i_child_col: i32,
    b_composite: bool,
) -> Option<bool> {
    if fk_uses_lhs_affinity(tab, i_col, child, i_child_col) {
        return None;
    }
    let z_coll = tab.a_col[i_col as usize].z_coll.as_deref();
    Some(
        z_coll.is_none_or(|c| c.eq_ignore_ascii_case("BINARY"))
            && (b_composite || fk_child_key_is_indexed(child, i_child_col)),
    )
}

/// `fkParentChildEq` on code-generator expressions.
fn fk_parent_child_eq(
    left: Expr,
    right: Expr,
    tab: &Table,
    i_col: i32,
    child: &Table,
    i_child_col: i32,
    b_composite: bool,
) -> Expr {
    let Some(with_in) = fk_eq_shape(tab, i_col, child, i_child_col, b_composite) else {
        return Expr::pexpr(TK_EQ, Some(left), Some(right));
    };
    let p_in = if with_in {
        let mut cast = Expr::pexpr(TK_CAST, Some(left.clone()), None);
        cast.u_token = Some("NUMERIC".into());
        let mut list = ExprList::default();
        list.append(Expr::pexpr(TK_UPLUS, Some(left.clone()), None));
        list.append(Expr::pexpr(TK_UPLUS, Some(cast), None));
        let mut e = Expr::pexpr(TK_IN, Some(add_collate(right.clone(), "BINARY")), None);
        e.x_list = Some(list);
        e.set_height_and_flags();
        Some(e)
    } else {
        None
    };
    let right = Expr::pexpr(TK_UPLUS, Some(right), None);
    let eq = Expr::pexpr(TK_EQ, Some(left), Some(right));
    sqlite3_expr_and(Some(eq), p_in).expect("non-empty")
}

/// `fkScanChildren`: scan the child table for rows keyed on the parent row
/// at `reg_data`, adjusting the constraint counter by `n_incr` per row.
#[allow(clippy::too_many_arguments)]
fn fk_scan_children(
    p: &mut Parse,
    src: &mut SrcList,
    tab: &Table,
    idx: Option<&Rc<Index>>,
    fk: &FKey,
    ai_col: Option<&[i32]>,
    reg_data: i32,
    n_incr: i32,
) -> Result<()> {
    let child = src.a[0].p_tab.clone().expect("child table");
    let (_, i_from) = fk_from_cols(p, fk)?;
    let mut i_fk_if_zero = 0;
    if n_incr < 0 {
        i_fk_if_zero = p.v.add_op2(OP_FkIfZero, i32::from(fk.is_deferred), 0);
    }
    // "parent.key = child.col" for each key column.
    let mut p_where: Option<Expr> = None;
    for i in 0..i_from.len() {
        let i_col = idx.map_or(-1, |x| x.ai_column[i] as i32);
        let left = expr_table_register(tab, reg_data, i_col);
        let i_col2 = ai_col.map_or(i_from[0], |a| a[i]);
        let mut right = Expr::leaf(TK_ID);
        right.u_token = Some(child.a_col[i_col2 as usize].name.clone());
        let eq = fk_parent_child_eq(left, right, tab, i_col, &child, i_col2, i_from.len() > 1);
        p_where = sqlite3_expr_and(p_where, Some(eq));
    }
    // A parent row being removed is not its own child.
    if tab.name.eq_ignore_ascii_case(&fk.z_from) && n_incr > 0 {
        let ne = if tab.has_rowid() {
            // $current_rowid != rowid
            let left = expr_table_register(tab, reg_data, -1);
            let mut right = Expr::leaf(TK_COLUMN);
            right.y_tab = Some(child.clone());
            right.i_table = src.a[0].i_cursor;
            right.i_column = -1;
            Expr::pexpr(TK_NE, Some(left), Some(right))
        } else {
            // NOT($current_a IS a AND $current_b IS b AND ...) over the
            // parent key.
            let idx = idx.expect("WITHOUT ROWID parent key index");
            let mut all: Option<Expr> = None;
            for &c in &idx.ai_column[..idx.n_key_col as usize] {
                let i_col = i32::from(c);
                let left = expr_table_register(tab, reg_data, i_col);
                let mut right = Expr::leaf(TK_ID);
                right.u_token = Some(tab.a_col[i_col as usize].name.clone());
                let eq = Expr::pexpr(TK_IS, Some(left), Some(right));
                all = sqlite3_expr_and(all, Some(eq));
            }
            Expr::pexpr(TK_NOT, all, None)
        };
        p_where = sqlite3_expr_and(p_where, Some(ne));
    }
    let mut w = p_where.expect("key has columns");
    {
        let mut nc = NameContext {
            p_src_list: Some(src),
            nc_flags: 0,
        };
        sqlite3_resolve_expr_names(p, &mut nc, &mut w)?;
    }
    let winfo = sqlite3_where_begin(p, src, Some(&w), None, None, None, 0, 0)?;
    p.v.add_op2(OP_FkCounter, i32::from(fk.is_deferred), n_incr);
    sqlite3_where_end(p, winfo)?;
    if i_fk_if_zero != 0 {
        p.v.jump_here_or_pop_inst(i_fk_if_zero);
    }
    Ok(())
}

/// `fkChildIsModified`.
fn fk_child_is_modified(tab: &Table, i_from: &[i32], a_change: &[i32], chng_rowid: bool) -> bool {
    i_from
        .iter()
        .any(|&k| a_change[k as usize] >= 0 || (k == tab.i_pkey as i32 && chng_rowid))
}

/// `fkParentIsModified`.
fn fk_parent_is_modified(tab: &Table, fk: &FKey, a_change: &[i32], chng_rowid: bool) -> bool {
    for i in 0..fk.child_cols.len() {
        let z_key = fk.parent_cols.get(i);
        for (i_key, col) in tab.a_col.iter().enumerate() {
            if a_change[i_key] >= 0 || (i_key as i16 == tab.i_pkey && chng_rowid) {
                let hit = match z_key {
                    Some(k) => col.name.eq_ignore_ascii_case(k),
                    None => col.col_flags & COLFLAG_PRIMKEY != 0,
                };
                if hit {
                    return true;
                }
            }
        }
    }
    false
}

/// The token of the action trigger `apTrigger[i_action]` of `fk`.
fn fk_trigger_token(p: &Parse, fk: &Rc<FKey>, i_action: usize) -> usize {
    // The key's position among the keys of every database (TEMP and
    // attached ones too), so that each key's action program is its own.
    let mut n = 0;
    for i in 0..p.n_db() {
        let s = p.db_schema(i);
        for k in s.tables.iter().flat_map(|t| t.p_fkey.iter()) {
            if Rc::ptr_eq(k, fk) {
                return FK_TRIGGER_TOKEN_BASE + 2 * n + i_action;
            }
            n += 1;
        }
    }
    FK_TRIGGER_TOKEN_BASE + 2 * n + i_action
}

/// `isSetNullAction`: whether the trigger being coded is the SET NULL
/// action of `fk`.
fn is_set_null_action(p: &Parse, fk: &Rc<FKey>) -> bool {
    let Some(&coded) = p.trig.chain.last() else {
        return false;
    };
    (0..2).any(|i| coded == fk_trigger_token(p, fk, i) && fk.a_action[i] == OE_SETNULL)
}

/// `fkTriggersExist`.
fn fk_triggers_exist(p: &Parse, child: &Table, fk: &FKey, b_update: bool) -> bool {
    let op = if !b_update && fk.a_action[0] == OE_CASCADE {
        TK_DELETE
    } else {
        TK_UPDATE
    };
    sqlite3_triggers_exist(p, child, op, None).0.is_some()
}

/// `sqlite3FkCheck`: the foreign key processing for a row removed from
/// (`reg_old`) or added to (`reg_new`) `tab`.
pub fn sqlite3_fk_check(
    p: &mut Parse,
    tab: &Rc<Table>,
    reg_old: i32,
    reg_new: i32,
    a_change: Option<&[i32]>,
    chng_rowid: bool,
) -> Result<()> {
    if !fk_enabled(p) {
        return Ok(());
    }
    // isIgnoreErrors: a table being dropped (sqlite3FkDropTable's DELETE).
    let is_ignore_errors = p.trig.disable_triggers;
    // The keys for which `tab` is the child: immediate keys, then deferred.
    for i_pass in 0..2 {
        for fk in &tab.p_fkey {
            if i32::from(fk.is_deferred) != i_pass {
                continue;
            }
            let (_, i_from) = fk_from_cols(p, fk)?;
            if let Some(ch) = a_change
                && !tab.name.eq_ignore_ascii_case(&fk.z_to)
                && !fk_child_is_modified(tab, &i_from, ch, chng_rowid)
            {
                continue;
            }
            let tab_schema = p.db_schema(tab.i_db.max(0));
            let p_to = match tab_schema.find_table(&fk.z_to) {
                Some(t) => t.clone(),
                // A virtual table (connected or not) as the parent: it has
                // no index, so `sqlite3FkLocateIndex` fails on it.
                None if tab_schema.has_unported(&fk.z_to) => {
                    if is_ignore_errors {
                        continue;
                    }
                    return Err(fk_mismatch(p, fk));
                }
                None => {
                    if is_ignore_errors {
                        // The parent is missing: behave as if it were empty
                        // (decrement the counter for each non-NULL key).
                        let i_jump = p.v.current_addr() + i_from.len() as i32 + 1;
                        for &c in &i_from {
                            p.v.add_op2(OP_IsNull, c + reg_old + 1, i_jump);
                        }
                        p.v.add_op2(OP_FkCounter, i32::from(fk.is_deferred), -1);
                        continue;
                    }
                    let msg = format!("no such table: {}.{}", p.db_name(tab.i_db.max(0)), fk.z_to);
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
            };
            // `None` only with triggers disabled (isIgnoreErrors): the
            // mismatch is an error otherwise.
            let Some((idx, ai_free)) = sqlite3_fk_locate_index(p, &p_to, fk, true)? else {
                continue;
            };
            let mut ai_col = ai_free.unwrap_or_else(|| vec![i_from[0]]);
            for c in ai_col.iter_mut() {
                if *c == tab.i_pkey as i32 {
                    *c = -1;
                }
            }
            // Request permission to read the parent key columns.
            let mut b_ignore = false;
            if p.auth.x_auth.is_some() {
                for i in 0..ai_col.len() {
                    let i_col = idx
                        .as_ref()
                        .map_or(p_to.i_pkey as i32, |x| i32::from(x.ai_column[i]));
                    let z_col = p_to.a_col[i_col.max(0) as usize].name.clone();
                    match super::auth::sqlite3_auth_read_col(
                        p,
                        &p_to.name,
                        &z_col,
                        p_to.i_db.max(0),
                    ) {
                        super::auth::SQLITE_OK => {}
                        // bIgnore: the parent is not looked up.
                        super::auth::SQLITE_IGNORE => b_ignore = true,
                        _ => return Err(super::auth::auth_error(p)),
                    }
                }
            }
            // A shared-cache advisory read lock on the parent table.
            super::build::sqlite3_table_lock(p, p_to.i_db, p_to.tnum, false, &p_to.name);
            p.n_tab += 1;
            if reg_old != 0 {
                // A row is removed from the child table: if its parent is
                // missing, this fixes a violation.
                fk_lookup_parent(
                    p,
                    tab,
                    &p_to,
                    idx.as_ref(),
                    fk,
                    &ai_col,
                    reg_old,
                    -1,
                    b_ignore,
                )?;
            }
            if reg_new != 0 && !is_set_null_action(p, fk) {
                // A row is added to the child table.
                fk_lookup_parent(
                    p,
                    tab,
                    &p_to,
                    idx.as_ref(),
                    fk,
                    &ai_col,
                    reg_new,
                    1,
                    b_ignore,
                )?;
            }
        }
    }

    // The keys that refer to `tab` (its children).
    for fk in sqlite3_fk_references(p, tab)? {
        if let Some(ch) = a_change
            && !fk_parent_is_modified(tab, &fk, ch, chng_rowid)
        {
            continue;
        }
        if fk_halts_at_once(p, &fk) {
            // Inserting a single row into a parent table cannot cause (or
            // fix) an immediate violation.
            continue;
        }
        let Some((idx, ai_col)) = sqlite3_fk_locate_index(p, tab, &fk, true)? else {
            continue;
        };
        let (child, _) = fk_from_cols(p, &fk)?;
        let i_cursor = p.n_tab;
        p.n_tab += 1;
        let mut src = SrcList {
            a: vec![SrcItem {
                z_name: child.name.clone(),
                p_tab: Some(child.clone()),
                i_cursor,
                ..SrcItem::default()
            }],
        };
        if reg_new != 0 {
            fk_scan_children(
                p,
                &mut src,
                tab,
                idx.as_ref(),
                &fk,
                ai_col.as_deref(),
                reg_new,
                -1,
            )?;
        }
        if reg_old != 0 {
            let mut e_action = fk.a_action[usize::from(a_change.is_some())];
            if p.trig.db_flags & SQLITE_FkNoAction != 0 {
                e_action = OE_NONE;
            }
            fk_scan_children(
                p,
                &mut src,
                tab,
                idx.as_ref(),
                &fk,
                ai_col.as_deref(),
                reg_old,
                1,
            )?;
            // An immediate key may abort the statement, unless a CASCADE /
            // SET NULL action (without triggers on the child) fixes every
            // violation counted.
            if !fk.is_deferred
                && ((e_action != OE_CASCADE && e_action != OE_SETNULL)
                    || fk_triggers_exist(p, &child, &fk, a_change.is_some()))
            {
                p.may_abort();
            }
        }
    }
    Ok(())
}

/// `COLUMN_MASK`.
fn column_mask(x: i32) -> u32 {
    if x > 31 { 0xffff_ffff } else { 1u32 << x }
}

/// `sqlite3FkOldmask`: the OLD.* columns the foreign key processing of
/// `tab` reads.
pub fn sqlite3_fk_oldmask(p: &mut Parse, tab: &Table) -> Result<u32> {
    let mut mask = 0u32;
    if fk_enabled(p) {
        for fk in &tab.p_fkey {
            let (_, i_from) = fk_from_cols(p, fk)?;
            for c in i_from {
                mask |= column_mask(c);
            }
        }
        for fk in sqlite3_fk_references(p, tab)? {
            if let Some((Some(idx), _)) = sqlite3_fk_locate_index(p, tab, &fk, false)? {
                for &c in &idx.ai_column[..idx.n_key_col as usize] {
                    mask |= column_mask(c as i32);
                }
            }
        }
    }
    Ok(mask)
}

/// `sqlite3FkRequired`: 0 when a DELETE (`a_change` is `None`) or UPDATE
/// of `tab` needs no foreign key processing; 2 when an UPDATE modifies a
/// key of a self-referencing key or a parent key with an ON UPDATE action;
/// otherwise 1.
pub fn sqlite3_fk_required(
    p: &Parse,
    tab: &Table,
    a_change: Option<&[i32]>,
    chng_rowid: bool,
) -> Result<i32> {
    let mut e_ret = 1;
    let mut b_have_fk = false;
    if fk_enabled(p) {
        match a_change {
            None => {
                b_have_fk = !tab.p_fkey.is_empty() || !sqlite3_fk_references(p, tab)?.is_empty();
            }
            Some(ch) => {
                for fk in &tab.p_fkey {
                    let (_, i_from) = fk_from_cols(p, fk)?;
                    if fk_child_is_modified(tab, &i_from, ch, chng_rowid) {
                        if tab.name.eq_ignore_ascii_case(&fk.z_to) {
                            e_ret = 2;
                        }
                        b_have_fk = true;
                    }
                }
                for fk in sqlite3_fk_references(p, tab)? {
                    if fk_parent_is_modified(tab, &fk, ch, chng_rowid) {
                        if p.trig.db_flags & SQLITE_FkNoAction == 0 && fk.a_action[1] != OE_NONE {
                            return Ok(2);
                        }
                        if fk.z_from.eq_ignore_ascii_case(&tab.name) {
                            e_ret = 2;
                        }
                        b_have_fk = true;
                    }
                }
            }
        }
    }
    Ok(if b_have_fk { e_ret } else { 0 })
}

/// Double-quote an identifier for the synthesized action statements.
fn quote_id(z: &str) -> String {
    format!("\"{}\"", z.replace('"', "\"\""))
}

/// Give every `old.X` reference in `e` the affinity of its column
/// (`pLeft->affExpr = pTab->aCol[iToCol].affinity` in `fkActionTrigger`).
/// The marker is `quoted` on a qualified reference, which the parser never
/// produces; trigger name resolution turns it into the affinity.
fn mark_old_refs(e: &mut ast::Expr) {
    use ast::Expr as A;
    match e {
        A::Column { table, quoted, .. } => {
            if table
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("old"))
            {
                *quoted = true;
            }
        }
        A::Unary { expr, .. } | A::Cast { expr, .. } | A::Collate { expr, .. } => {
            mark_old_refs(expr)
        }
        A::Paren(x) => mark_old_refs(x),
        A::Binary { left, right, .. } => {
            mark_old_refs(left);
            mark_old_refs(right);
        }
        A::InList { expr, list, .. } => {
            mark_old_refs(expr);
            for x in list {
                mark_old_refs(x);
            }
        }
        _ => {}
    }
}

/// `fkActionTrigger`: the trigger implementing the ON DELETE
/// (`!is_update`) or ON UPDATE action of `fk`, whose parent is `tab`.
fn fk_action_trigger(
    p: &mut Parse,
    tab: &Table,
    fk: &Rc<FKey>,
    is_update: bool,
) -> Result<Option<Rc<Trigger>>> {
    let i_action = usize::from(is_update);
    let mut action = fk.a_action[i_action];
    if p.trig.db_flags & SQLITE_FkNoAction != 0 {
        action = OE_NONE;
    }
    if action == OE_NONE || (action == OE_RESTRICT && p.trig.db_flags & SQLITE_DeferFKs != 0) {
        return Ok(None);
    }
    let Some((idx, ai_col)) = sqlite3_fk_locate_index(p, tab, fk, true)? else {
        return Ok(None);
    };
    let (child, i_from) = fk_from_cols(p, fk)?;
    let n_col = i_from.len();
    let mut where_terms: Vec<String> = Vec::new();
    let mut when_terms: Vec<String> = Vec::new();
    // `SET col = <text>`, and the expression replacing `<text>` if any.
    let mut sets: Vec<(String, Option<ast::Expr>)> = Vec::new();
    for i in 0..n_col {
        let i_from_col = ai_col.as_ref().map_or(i_from[0], |a| a[i]);
        let i_to_col = match &idx {
            Some(x) => x.ai_column[i] as i32,
            None => tab.i_pkey as i32,
        };
        let to_col = quote_id(&tab.a_col[i_to_col as usize].name);
        let from_col = quote_id(&child.a_col[i_from_col as usize].name);
        let left = format!("old.{to_col}");
        // "OLD.tToCol = tFromCol" (fkParentChildEq).
        where_terms.push(
            match fk_eq_shape(tab, i_to_col, &child, i_from_col, n_col > 1) {
                None => format!("{left} = {from_col}"),
                Some(false) => format!("{left} = +{from_col}"),
                Some(true) => format!(
                    "{left} = +{from_col} AND {from_col} COLLATE BINARY IN \
                     (+{left}, +CAST({left} AS NUMERIC))"
                ),
            },
        );
        if is_update {
            when_terms.push(format!("old.{to_col} IS new.{to_col}"));
        }
        if action != OE_RESTRICT && (action != OE_CASCADE || is_update) {
            let new = match action {
                OE_CASCADE => None,
                OE_SETDFLT => {
                    let col = &child.a_col[i_from_col as usize];
                    Some(match &col.default {
                        Some(d) if col.col_flags & COLFLAG_GENERATED == 0 => d.clone(),
                        _ => ast::Expr::literal(ast::Literal::Null),
                    })
                }
                _ => Some(ast::Expr::literal(ast::Literal::Null)),
            };
            sets.push((format!("{from_col} = new.{to_col}"), new));
        }
    }
    let z_where = where_terms.join(" AND ");
    let z_from = quote_id(&fk.z_from);
    let sql = match action {
        OE_RESTRICT => format!(
            "SELECT raise(abort, 'FOREIGN KEY constraint failed') FROM {z_from} WHERE {z_where}"
        ),
        OE_CASCADE if !is_update => format!("DELETE FROM {z_from} WHERE {z_where}"),
        _ => format!(
            "UPDATE {z_from} SET {} WHERE {z_where}",
            sets.iter()
                .map(|s| s.0.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    // The text is built from quoted identifiers: it always parses to the
    // statement it spells.
    let bad = || super::internal_error("foreign key action text");
    let mut stmt = crate::sql::parse_one(&sql).map_err(|_| bad())?;
    match &mut stmt {
        ast::Statement::Select(s) => {
            if let Some(w) = &mut s.where_clause {
                mark_old_refs(w);
            }
        }
        ast::Statement::Delete(d) => {
            if let Some(w) = &mut d.where_clause {
                mark_old_refs(w);
            }
        }
        ast::Statement::Update(u) => {
            if let Some(w) = &mut u.where_clause {
                mark_old_refs(w);
            }
            for (a, (_, new)) in u.assignments.iter_mut().zip(sets) {
                if let Some(new) = new {
                    a.1 = new;
                }
            }
        }
        _ => return Err(bad()),
    }
    // ON UPDATE: act only when the parent key changes.
    let p_when = if is_update {
        let w = format!("SELECT NOT ({})", when_terms.join(" AND "));
        match crate::sql::parse_one(&w) {
            Ok(ast::Statement::Select(mut s)) => match s.columns.pop() {
                Some(ast::ResultColumn::Expr { expr, .. }) => Some(expr),
                _ => return Err(bad()),
            },
            _ => return Err(bad()),
        }
    } else {
        None
    };
    Ok(Some(Rc::new(Trigger {
        i_db: tab.i_db.max(0),
        z_tab_db: None,
        z_name: None,
        table: tab.name.clone(),
        op: if is_update { TK_UPDATE } else { TK_DELETE },
        tr_tm: 0,
        p_when,
        p_columns: None,
        step_list: vec![TriggerStep {
            stmt,
            z_span: String::new(),
        }],
        token: fk_trigger_token(p, fk, i_action),
    })))
}

/// `sqlite3FkActions`: code the ON DELETE / ON UPDATE actions of the keys
/// that refer to `tab`, for the row whose OLD.* values are at `reg_old`.
pub fn sqlite3_fk_actions(
    p: &mut Parse,
    tab: &Rc<Table>,
    changes: Option<&[String]>,
    reg_old: i32,
    a_change: Option<&[i32]>,
    chng_rowid: bool,
) -> Result<()> {
    if !fk_enabled(p) {
        return Ok(());
    }
    for fk in sqlite3_fk_references(p, tab)? {
        if a_change.is_none_or(|ch| fk_parent_is_modified(tab, &fk, ch, chng_rowid))
            && let Some(act) = fk_action_trigger(p, tab, &fk, changes.is_some())?
        {
            sqlite3_code_row_trigger_direct(p, &act, tab, reg_old, OE_ABORT, 0)?;
        }
    }
    Ok(())
}
