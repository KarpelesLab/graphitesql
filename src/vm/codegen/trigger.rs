//! Row triggers (trigger.c): `sqlite3TriggersExist`, `sqlite3CodeRowTrigger`
//! / `sqlite3CodeRowTriggerDirect`, `getRowTrigger` / `codeRowTrigger` /
//! `codeTriggerProgram` (the trigger *sub-programs*), `sqlite3TriggerColmask`,
//! plus the trigger-specific expression forms: `TK_TRIGGER` (`new.x` /
//! `old.x`, resolved by `lookupName` and coded as `OP_Param`) and `TK_RAISE`.
//!
//! A trigger is compiled once per (trigger, ON CONFLICT policy) into a
//! [`SubProgram`] of the top-level program (`P4_SUBPROGRAM`), run by
//! `OP_Program` in its own frame (see `vdbe::exec_program`). The sub-program
//! is coded with its own [`Parse`] (`sSubParse`) whose `pTriggerTab` /
//! `eTriggerOp` let the trigger body read the OLD.* / NEW.* registers of the
//! caller through `OP_Param`. The C code keeps the top-level state
//! (`pTriggerPrg`, the sub-program list, `cookieMask`, `writeMask`,
//! `isMultiWrite`, `mayAbort`) in `pParse->pToplevel`; this port moves the
//! lists into the sub-parse while it is coded and merges the masks back,
//! which yields the same program because coding is strictly nested.
//!
//! INSTEAD OF triggers are the BEFORE triggers of a view (the statement
//! compilers realize the view and skip the writes). Not ported
//! (`Unsupported`): AUTOINCREMENT tables written by a
//! trigger body (the counter lives in the top-level frame), RETURNING
//! together with row triggers on UPDATE/DELETE.

use super::Parse;
use super::expr::*;
use super::resolve::{NameContext, sqlite3_resolve_expr_names};
use super::select::{SRT_Discard, sqlite3_select, sqlite3_select_dest_init, sqlite3_select_prep};
use super::tree::*;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use crate::vm::schema::*;
use crate::vm::vdbe::{P4, SubProgram};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// `TK_TRIGGER` (parse.h): a `new.x` / `old.x` reference.
pub const TK_TRIGGER: u8 = 78;
/// `TK_INSERT`.
pub const TK_INSERT: u8 = 128;
/// `TK_DELETE`.
pub const TK_DELETE: u8 = 129;
/// `TK_UPDATE`.
pub const TK_UPDATE: u8 = 130;

/// `SQLITE_CONSTRAINT_TRIGGER`.
pub const SQLITE_CONSTRAINT_TRIGGER: i32 = 19 | (7 << 8);

/// `SQLITE_RecTriggers` (`db->flags`): `PRAGMA recursive_triggers`.
pub const SQLITE_RecTriggers: u32 = 0x0000_2000;
/// `SQLITE_ForeignKeys` (`db->flags`): `PRAGMA foreign_keys`.
pub const SQLITE_ForeignKeys: u32 = 0x0000_4000;
/// `SQLITE_DeferFKs` (`db->flags`): `PRAGMA defer_foreign_keys`.
pub const SQLITE_DeferFKs: u32 = 0x0008_0000;
/// `SQLITE_FkNoAction` (`db->flags`): every foreign-key action behaves as
/// NO ACTION (set while `sqlite3changeset_apply` runs with
/// `SQLITE_CHANGESETAPPLY_FKNOACTION`). SQLite's bit is `HI(0x00008)`, past
/// the code generator's `u32` mirror of `db->flags`, so it rides in the
/// mirror's `SQLITE_FullFSync` bit, which nothing here reads.
pub const SQLITE_FkNoAction: u32 = 0x0000_0008;
/// `SQLITE_ReverseOrder` (`db->flags`): `PRAGMA reverse_unordered_selects`.
pub const SQLITE_ReverseOrder: u32 = 0x0000_1000;
/// `SQLITE_CountRows` (`PRAGMA count_changes`). SQLite's bit is `1<<32`,
/// past the code generator's `u32` mirror of `db->flags`, so it rides in
/// the mirror's top bit (`SQLITE_EnableView`, which nothing here reads).
pub const SQLITE_CountRows: u32 = 0x8000_0000;

/// `SQLITE_LIMIT_TRIGGER_DEPTH` default.
const SQLITE_MAX_TRIGGER_DEPTH: usize = 1000;

/// `struct TriggerPrg`: a coded (trigger, orconf) pair.
#[derive(Debug, Clone)]
pub struct TriggerPrg {
    /// `pTrigger` (its token).
    pub token: usize,
    /// `orconf`.
    pub orconf: u8,
    /// `pProgram`: index into the top-level sub-program list.
    pub i_sub: usize,
    /// `aColmask[2]`: OLD.* and NEW.* columns used.
    pub a_colmask: [u32; 2],
}

/// The trigger state of a [`Parse`].
#[derive(Debug, Default)]
pub struct TriggerParse {
    /// `db->flags` bits the code generator reads (`SQLITE_RecTriggers`,
    /// `SQLITE_ForeignKeys`, `SQLITE_DeferFKs`).
    pub db_flags: u32,
    /// `pTriggerTab`: the table whose trigger is being coded.
    pub p_trigger_tab: Option<Rc<Table>>,
    /// `eTriggerOp`.
    pub e_trigger_op: u8,
    /// `eOrconf`.
    pub e_orconf: u8,
    /// `oldmask`: OLD.* columns used by the trigger program.
    pub oldmask: u32,
    /// `newmask`: NEW.* columns used by the trigger program.
    pub newmask: u32,
    /// `pToplevel != 0`: this parse codes a sub-program.
    pub is_sub: bool,
    /// `pTrigCoded` of this parse and of every outer parse
    /// (`pOuterParse` chain), outermost first; its length is the nesting
    /// depth of the parse.
    pub chain: Vec<usize>,
    /// `disableTriggers`.
    pub disable_triggers: bool,
    /// Top-level `pTriggerPrg` (held by the parse being coded).
    pub a_trigger_prg: Vec<TriggerPrg>,
    /// Top-level sub-program list (`None` while being coded).
    pub a_sub: Vec<Option<SubProgram>>,
    /// The top-level RETURNING trigger's `table` (set by the first
    /// `sqlite3TriggerList` of the statement; shared with sub-parses).
    pub ret_table: core::cell::RefCell<Option<String>>,
    /// The top-level RETURNING trigger's `op` (0 while still
    /// `TK_RETURNING`: the first `sqlite3TriggersExist` sets it).
    pub ret_op: core::cell::Cell<u8>,
    // --- decline audit: AUTOINCREMENT in trigger bodies ---
    /// `sqlite3ParseToplevel(pParse)->nMem` while this parse codes a
    /// sub-program: `autoIncBegin` allocates its registers in the top-level
    /// program (`OP_MemMax` reaches them from inside the trigger frame).
    pub top_n_mem: i32,
}

/// One entry of a trigger list (`Trigger*` with `bReturning`).
#[derive(Debug, Clone)]
pub enum TrigRef {
    /// The statement's RETURNING clause (`pReturning->retTrig`).
    Returning,
    /// A row trigger.
    Row(Rc<Trigger>),
}

/// A trigger list (`pTrigger`), in list order.
pub type TriggerList = Vec<TrigRef>;

/// `sqlite3IsToplevel`.
pub fn is_toplevel(p: &Parse) -> bool {
    !p.trig.is_sub
}

/// `sqlite3TriggerList`: the RETURNING trigger (top-level only), then the
/// triggers of `tab`, most recently loaded first.
pub fn sqlite3_trigger_list(p: &Parse, tab: &Table) -> TriggerList {
    let mut out = Vec::new();
    // The statement's RETURNING trigger heads the list of its table (the
    // first call, at the top level, names that table).
    if is_toplevel(p) && p.ins.p_returning.is_some() && p.trig.ret_table.borrow().is_none() {
        *p.trig.ret_table.borrow_mut() = Some(tab.name.clone());
    }
    if p.trig
        .ret_table
        .borrow()
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case(&tab.name))
    {
        out.push(TrigRef::Returning);
    }
    let i_db = tab.i_db.max(0);
    // The TEMP triggers on a table of another database: the TEMP trigger
    // hash walked in its iteration order, each match prepended to the list.
    if i_db != 1 {
        let temp = p.db_schema(1);
        let names: Vec<&str> = temp.cross_triggers.iter().map(String::as_str).collect();
        let mut merged: Vec<TrigRef> = Vec::new();
        for i in super::pragma::sqlite_hash_order(&names) {
            let Some(t) = temp.triggers.iter().find(|t| {
                t.z_name
                    .as_deref()
                    .is_some_and(|n| n.eq_ignore_ascii_case(names[i]))
            }) else {
                continue;
            };
            if t.table.eq_ignore_ascii_case(&tab.name) && trigger_tab_db(p, t) == Some(i_db) {
                merged.push(TrigRef::Row(t.clone()));
            }
        }
        merged.reverse();
        out.extend(merged);
    }
    // `pTab->pTrigger`: the triggers of the table's own database.
    for t in p.db_schema(i_db).triggers.iter().rev() {
        if t.table.eq_ignore_ascii_case(&tab.name) && trigger_tab_db(p, t) == Some(i_db) {
            out.push(TrigRef::Row(t.clone()));
        }
    }
    out
}

/// `pTrigger->pTabSchema`: the database of the table `trig` fires on (its
/// own, except for a TEMP trigger: the `ON db.` qualifier, else the first
/// database of the search order holding the name).
pub fn trigger_tab_db(p: &Parse, trig: &Trigger) -> Option<i32> {
    if trig.i_db != 1 {
        return Some(trig.i_db);
    }
    if let Some(z) = &trig.z_tab_db {
        return p.find_db_name(z);
    }
    p.db_search_order(None).into_iter().find(|&i| {
        let s = p.db_schema(i);
        s.find_table(&trig.table).is_some()
            || s.find_view(&trig.table).is_some()
            || s.has_unported(&trig.table)
    })
}

/// `checkColumnOverlap`.
fn check_column_overlap(id_list: Option<&[String]>, changes: Option<&[String]>) -> bool {
    let (Some(ids), Some(ch)) = (id_list, changes) else {
        return true;
    };
    ch.iter()
        .any(|c| ids.iter().any(|i| i.eq_ignore_ascii_case(c)))
}

/// `sqlite3TriggersExist`: the triggers of `tab` when at least one fires
/// for `op` (and, for an UPDATE, one of the `changes` columns), with the
/// mask of `TRIGGER_BEFORE` / `TRIGGER_AFTER` of those that fire.
pub fn sqlite3_triggers_exist(
    p: &Parse,
    tab: &Table,
    op: u8,
    changes: Option<&[String]>,
) -> (Option<TriggerList>, u8) {
    if p.trig.disable_triggers {
        return (None, 0);
    }
    let list = sqlite3_trigger_list(p, tab);
    let mut mask = 0;
    for t in &list {
        match t {
            TrigRef::Row(t) => {
                if t.op == op && check_column_overlap(t.p_columns.as_deref(), changes) {
                    mask |= t.tr_tm;
                }
            }
            TrigRef::Returning => {
                let r = p.trig.ret_op.get();
                if r == op {
                    mask |= TRIGGER_AFTER;
                } else if r == 0 {
                    // The first time a RETURNING trigger is seen, "op"
                    // tells what kind of trigger it is: an AFTER trigger on
                    // a real table.
                    p.trig.ret_op.set(op);
                    mask |= TRIGGER_AFTER;
                } else if r == TK_INSERT && op == TK_UPDATE && is_toplevel(p) {
                    // Also fire a RETURNING trigger for an UPSERT.
                    mask |= TRIGGER_AFTER;
                }
            }
        }
    }
    if mask == 0 {
        (None, 0)
    } else {
        (Some(list), mask)
    }
}

/// Whether `list` holds a row trigger (not just the RETURNING clause).
pub fn has_row_triggers(list: Option<&TriggerList>) -> bool {
    list.is_some_and(|l| l.iter().any(|t| matches!(t, TrigRef::Row(_))))
}

/// `onErrorText` (SQLITE_ENABLE_EXPLAIN_COMMENTS).
fn on_error_text(on_error: u8) -> &'static str {
    match on_error {
        OE_ABORT => "abort",
        OE_ROLLBACK => "rollback",
        OE_FAIL => "fail",
        OE_REPLACE => "replace",
        OE_IGNORE => "ignore",
        OE_DEFAULT => "default",
        _ => "n/a",
    }
}

/// The `OnConflict` of an `OE_*` code (`OE_DEFAULT`: none).
fn on_conflict_of(oe: u8) -> Option<ast::OnConflict> {
    Some(match oe {
        OE_ROLLBACK => ast::OnConflict::Rollback,
        OE_ABORT => ast::OnConflict::Abort,
        OE_FAIL => ast::OnConflict::Fail,
        OE_IGNORE => ast::OnConflict::Ignore,
        OE_REPLACE => ast::OnConflict::Replace,
        _ => return None,
    })
}

/// The `orconf` of a trigger step (`pStep->orconf`).
fn step_orconf(stmt: &ast::Statement) -> u8 {
    let (oc, explicit) = match stmt {
        ast::Statement::Insert(i) => (i.on_conflict, i.on_conflict_explicit),
        ast::Statement::Update(u) => (u.on_conflict, u.on_conflict_explicit),
        _ => return OE_DEFAULT,
    };
    if explicit {
        super::insert::on_conflict_code(oc)
    } else {
        OE_DEFAULT
    }
}

/// `codeTriggerProgram`: code the statements of a trigger body.
fn code_trigger_program(p: &mut Parse, steps: &[TriggerStep], orconf: u8) -> Result<()> {
    for step in steps {
        // The ON CONFLICT policy of the statement that fired the trigger
        // overrides the step's own.
        p.trig.e_orconf = if orconf == OE_DEFAULT {
            step_orconf(&step.stmt)
        } else {
            orconf
        };
        let oc = on_conflict_of(p.trig.e_orconf);
        if !step.z_span.is_empty() {
            p.v.add_op4(
                OP_Trace,
                0x7fff_ffff,
                1,
                0,
                P4::Dynamic(format!("-- {}", step.z_span).into_bytes()),
            );
        }
        match &step.stmt {
            ast::Statement::Update(u) => {
                let mut u = u.clone();
                u.on_conflict_explicit = oc.is_some();
                if let Some(oc) = oc {
                    u.on_conflict = oc;
                }
                super::update::sqlite3_update(p, &u)?;
                p.v.add_op0(OP_ResetCount);
            }
            ast::Statement::Insert(i) => {
                let mut i = i.clone();
                i.on_conflict_explicit = oc.is_some();
                if let Some(oc) = oc {
                    i.on_conflict = oc;
                }
                super::insert::sqlite3_insert(p, &i)?;
                p.v.add_op0(OP_ResetCount);
            }
            ast::Statement::Delete(d) => {
                super::delete::sqlite3_delete_from(p, d)?;
                p.v.add_op0(OP_ResetCount);
            }
            ast::Statement::Select(s) => {
                if !super::auth::auth_select_before_prep(p)? {
                    continue;
                }
                let mut sel = sqlite3_select_prep(p, s)?;
                let mut dest = sqlite3_select_dest_init(SRT_Discard, 0);
                sqlite3_select(p, &mut sel, &mut dest)?;
            }
            // A trigger step is a SELECT, INSERT, UPDATE or DELETE.
            _ => return Err(super::internal_error("trigger step kind")),
        }
        // codeInteger's "hex literal too big", which CREATE TRIGGER does not
        // raise (the parser keeps a placeholder): coding the step raises it.
        if let Some(m) = crate::sql::parser::hex_literal_error(&step.z_span) {
            p.error_msg(m);
        }
    }
    Ok(())
}

/// `codeRowTrigger`: code `trig` (attached to `tab`) with ON CONFLICT
/// policy `orconf` into a new sub-program; returns its `TriggerPrg` index.
fn code_row_trigger(
    p: &mut Parse,
    trig: &Rc<Trigger>,
    tab: &Rc<Table>,
    orconf: u8,
) -> Result<usize> {
    if p.trig.chain.len() >= SQLITE_MAX_TRIGGER_DEPTH {
        let msg = String::from("triggers nested too deep");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    // Link the TriggerPrg into the top-level list before coding the body,
    // so that a recursive reference finds it.
    let i_sub = p.trig.a_sub.len();
    p.trig.a_sub.push(None);
    let i_prg = p.trig.a_trigger_prg.len();
    p.trig.a_trigger_prg.push(TriggerPrg {
        token: trig.token,
        orconf,
        i_sub,
        a_colmask: [0xffff_ffff, 0xffff_ffff],
    });

    let mut sub = Parse::new(p.schema.clone());
    // Error offsets: the body is schema text (`codeRowTrigger` resets
    // `errByteOffset`).
    sub.vars.from_ddl = true;
    sub.ok_const_factor = false;
    sub.n_query_loop = p.n_query_loop;
    sub.explain_top = p.explain_top;
    sub.trig.db_flags = p.trig.db_flags;
    sub.ignore_checks = p.ignore_checks;
    sub.pre_update_hook = p.pre_update_hook;
    // Schema-shapes area: the other databases; the program of a trigger
    // not in TEMP resolves its names in the trigger's own database.
    sub.vars.a_db = p.vars.a_db.clone();
    sub.vars.like_case = p.vars.like_case;
    sub.vars.colls = p.vars.colls.clone();
    // The body is schema text, parsed with `db->init.busy` set: a multi-row
    // VALUES is always the UNION ALL compound (sqlite3MultiValues).
    sub.vars.mv_mode = super::select::MV_UNION_ALL;
    sub.vars.fixed_db = (trig.i_db != 1).then_some(trig.i_db.max(0));
    sub.trig.p_trigger_tab = Some(tab.clone());
    // `sSubParse.zAuthContext = pTrigger->zName`.
    sub.auth.x_auth = p.auth.x_auth.clone();
    sub.auth.connect_hook = p.auth.connect_hook;
    sub.auth.z_auth_context = trig.z_name.clone();
    sub.trig.e_trigger_op = trig.op;
    sub.trig.is_sub = true;
    sub.trig.chain = p.trig.chain.clone();
    sub.trig.ret_table = p.trig.ret_table.clone();
    sub.trig.ret_op = p.trig.ret_op.clone();
    sub.trig.chain.push(trig.token);
    sub.trig.a_trigger_prg = core::mem::take(&mut p.trig.a_trigger_prg);
    sub.trig.a_sub = core::mem::take(&mut p.trig.a_sub);
    // sqlite3TableLock records its locks on the top-level parse.
    sub.table_locks = core::mem::take(&mut p.table_locks);
    // sqlite3VtabMakeWritable records its tables on the top-level parse
    // (OP_VBegin is coded in the main program's prologue).
    sub.vtab_lock = core::mem::take(&mut p.vtab_lock);
    // autoIncBegin: the `pAinc` list and the registers of the top level.
    sub.ins.a_ainc = core::mem::take(&mut p.ins.a_ainc);
    sub.trig.top_n_mem = if p.trig.is_sub {
        p.trig.top_n_mem
    } else {
        p.n_mem
    };

    let r = code_row_trigger_body(&mut sub, trig, tab, orconf);

    // Hand the top-level state back.
    p.trig.a_trigger_prg = core::mem::take(&mut sub.trig.a_trigger_prg);
    p.trig.a_sub = core::mem::take(&mut sub.trig.a_sub);
    p.table_locks = core::mem::take(&mut sub.table_locks);
    p.ins.a_ainc = core::mem::take(&mut sub.ins.a_ainc);
    p.vtab_lock = core::mem::take(&mut sub.vtab_lock);
    if p.trig.is_sub {
        p.trig.top_n_mem = sub.trig.top_n_mem;
    } else {
        p.n_mem = sub.trig.top_n_mem;
    }
    p.cookie_mask |= sub.cookie_mask;
    p.write_mask |= sub.write_mask;
    p.is_multi_write |= sub.is_multi_write;
    p.may_abort |= sub.may_abort;
    // transferParseError: the sub-parse's message, unless the statement
    // already has one; coding the statement goes on (a later error replaces
    // it, `sqlite3ErrorMsg`), with the body of the failed program left
    // empty. (getRowTrigger then drops the error offset.)
    let msg = match (&r, sub.z_err_msg.take()) {
        (_, Some(m)) => Some(m),
        (
            Err(Error::Error(m) | Error::ErrorAt(m, _) | Error::Parse(m) | Error::ParseAt(m, _)),
            None,
        ) => Some(m.clone()),
        (Err(_), None) => {
            r?;
            None
        }
        (Ok(()), None) => None,
    };
    if let Some(m) = msg {
        p.error_msg(m);
        p.trig.a_sub[i_sub] = Some(SubProgram {
            a_op: Vec::new(),
            n_mem: 0,
            n_csr: 0,
            token: trig.token,
        });
        return Ok(i_prg);
    }
    // A trigger body has no parameters (CREATE TRIGGER rejects them:
    // "trigger cannot use variables", and so does the schema load). Its
    // sub-parse starts with `okConstFactor` off, but
    // sqlite3ExprCodeRunJustOnce turns it on: the constants factored out
    // after that are never coded (codeRowTrigger ignores the sub-parse's
    // pConstExpr), so their registers stay NULL, as in SQLite.
    if sub.vars.n_var != 0 {
        return Err(super::internal_error("trigger body with parameters"));
    }
    let oldmask = sub.trig.oldmask;
    let newmask = sub.trig.newmask;
    let labels = core::mem::take(&mut sub.labels);
    sub.v.resolve_p2_values(&labels);
    p.trig.a_sub[i_sub] = Some(SubProgram {
        a_op: core::mem::take(&mut sub.v.a_op),
        n_mem: sub.n_mem,
        n_csr: sub.n_tab,
        token: trig.token,
    });
    p.trig.a_trigger_prg[i_prg].a_colmask = [oldmask, newmask];
    Ok(i_prg)
}

/// The body of `codeRowTrigger` run on the sub-parse `sub`.
fn code_row_trigger_body(sub: &mut Parse, trig: &Trigger, tab: &Table, orconf: u8) -> Result<()> {
    sub.v.comment(format!(
        "Start: {}.{} ({} {}{}{} ON {})",
        trig.z_name.as_deref().unwrap_or(""),
        on_error_text(orconf),
        if trig.tr_tm == TRIGGER_BEFORE {
            "BEFORE"
        } else {
            "AFTER"
        },
        if trig.op == TK_UPDATE { "UPDATE" } else { "" },
        if trig.op == TK_INSERT { "INSERT" } else { "" },
        if trig.op == TK_DELETE { "DELETE" } else { "" },
        tab.name
    ));
    if let Some(name) = &trig.z_name {
        let last = sub.v.current_addr() - 1;
        sub.v
            .change_p4(last, P4::Dynamic(format!("-- TRIGGER {name}").into_bytes()));
    }

    // The WHEN clause: if false (or NULL), jump to the final OP_Halt.
    let mut i_end_trigger = 0;
    if let Some(w) = &trig.p_when {
        let mut when = expr_from_ast(w, &mut sub.vars)?;
        let mut nc = NameContext {
            p_src_list: None,
            nc_flags: 0,
        };
        sqlite3_resolve_expr_names(sub, &mut nc, &mut when)?;
        i_end_trigger = sub.make_label();
        sqlite3_expr_if_false(sub, &when, i_end_trigger, SQLITE_JUMPIFNULL)?;
    }

    code_trigger_program(sub, &trig.step_list, orconf)?;

    if i_end_trigger != 0 {
        sub.resolve_label(i_end_trigger);
    }
    sub.v.add_op0(OP_Halt);
    sub.v.comment(format!(
        "End: {}.{}",
        trig.z_name.as_deref().unwrap_or(""),
        on_error_text(orconf)
    ));
    if let Some(m) = sub.z_err_msg.clone() {
        return Err(Error::Error(m));
    }
    Ok(())
}

/// `getRowTrigger`: the `TriggerPrg` index of (`trig`, `orconf`), coding it
/// on first use.
fn get_row_trigger(
    p: &mut Parse,
    trig: &Rc<Trigger>,
    tab: &Rc<Table>,
    orconf: u8,
) -> Result<usize> {
    let found = p
        .trig
        .a_trigger_prg
        .iter()
        .position(|x| x.token == trig.token && x.orconf == orconf);
    match found {
        None => {
            let i = code_row_trigger(p, trig, tab, orconf)?;
            // `pParse->db->errByteOffset = -1`.
            if p.z_err_msg.is_some() {
                p.err_offset = super::resolve::ErrOffset::None;
            }
            Ok(i)
        }
        Some(i) => {
            // A recursive reference may hit the trigger nesting limit.
            if p.trig.chain.contains(&trig.token) {
                p.may_abort();
            }
            Ok(i)
        }
    }
}

/// `sqlite3CodeRowTriggerDirect`.
pub fn sqlite3_code_row_trigger_direct(
    p: &mut Parse,
    trig: &Rc<Trigger>,
    tab: &Rc<Table>,
    reg: i32,
    orconf: u8,
    ignore_jump: i32,
) -> Result<()> {
    let i_prg = get_row_trigger(p, trig, tab, orconf)?;
    let i_sub = p.trig.a_trigger_prg[i_prg].i_sub;
    let b_recursive = trig.z_name.is_some() && p.trig.db_flags & SQLITE_RecTriggers == 0;
    p.n_mem += 1;
    let reg_rt = p.n_mem;
    p.v.add_op4(OP_Program, reg, ignore_jump, reg_rt, P4::SubProgram(i_sub));
    p.v.comment(format!(
        "Call: {}.{}",
        trig.z_name.as_deref().unwrap_or("fkey"),
        on_error_text(orconf)
    ));
    p.v.change_p5(u16::from(b_recursive));
    Ok(())
}

/// `sqlite3CodeRowTrigger`: code the `tr_tm` triggers of `list` that fire
/// for `op` (and the `changes` columns of an UPDATE). `reg` is the first of
/// the OLD.*/NEW.* registers (OLD.rowid, OLD columns, NEW.rowid, NEW
/// columns); `ignore_jump` is where `RAISE(IGNORE)` continues.
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_code_row_trigger(
    p: &mut Parse,
    list: &TriggerList,
    op: u8,
    changes: Option<&[String]>,
    tr_tm: u8,
    tab: &Rc<Table>,
    reg: i32,
    orconf: u8,
    ignore_jump: i32,
) -> Result<()> {
    for t in list {
        match t {
            TrigRef::Row(trig) => {
                if trig.op == op
                    && trig.tr_tm == tr_tm
                    && check_column_overlap(trig.p_columns.as_deref(), changes)
                {
                    sqlite3_code_row_trigger_direct(p, trig, tab, reg, orconf, ignore_jump)?;
                }
            }
            TrigRef::Returning => {
                let r = p.trig.ret_op.get();
                if (r == op || (r == TK_INSERT && op == TK_UPDATE))
                    && tr_tm == TRIGGER_AFTER
                    && is_toplevel(p)
                {
                    super::returning::code_returning_trigger(p, tab, reg, r != TK_DELETE)?;
                }
            }
        }
    }
    Ok(())
}

/// `sqlite3TriggerColmask`: the OLD.* (`is_new == false`) or NEW.* columns
/// the `tr_tm` triggers of `list` read (bit `i` for column `i`; all bits
/// for columns beyond 31).
#[allow(clippy::too_many_arguments)]
pub fn sqlite3_trigger_colmask(
    p: &mut Parse,
    list: Option<&TriggerList>,
    changes: Option<&[String]>,
    is_new: bool,
    tr_tm: u8,
    tab: &Rc<Table>,
    orconf: u8,
) -> Result<u32> {
    let op = if changes.is_some() {
        TK_UPDATE
    } else {
        TK_DELETE
    };
    let mut mask = 0u32;
    if super::build::is_view(tab) {
        return Ok(0xffff_ffff);
    }
    let Some(list) = list else {
        return Ok(0);
    };
    for t in list {
        match t {
            TrigRef::Row(trig) => {
                if trig.op == op
                    && tr_tm & trig.tr_tm != 0
                    && check_column_overlap(trig.p_columns.as_deref(), changes)
                {
                    let i_prg = get_row_trigger(p, trig, tab, orconf)?;
                    mask |= p.trig.a_trigger_prg[i_prg].a_colmask[usize::from(is_new)];
                }
            }
            TrigRef::Returning => {
                if p.trig.ret_op.get() == op && tr_tm & TRIGGER_AFTER != 0 {
                    mask = 0xffff_ffff;
                }
            }
        }
    }
    Ok(mask)
}

/// The `new.*` / `old.*` branch of `lookupName`: resolve `e` (a `TK_ID`
/// with table qualifier `z_tab`) against the trigger's table. Returns
/// whether the name was found (the caller turns `e` into `TK_TRIGGER`).
pub fn lookup_trigger_name(p: &mut Parse, e: &mut Expr, z_tab: Option<&str>, z_col: &str) -> bool {
    let Some(tab) = p.trig.p_trigger_tab.clone() else {
        return false;
    };
    let Some(zt) = z_tab else {
        return false;
    };
    let op = p.trig.e_trigger_op;
    let i_table = if op != TK_DELETE && zt.eq_ignore_ascii_case("new") {
        1
    } else if op != TK_INSERT && zt.eq_ignore_ascii_case("old") {
        0
    } else {
        return false;
    };
    let i_col: i32 = match tab.column_index(z_col) {
        Some(j) if j as i16 == tab.i_pkey => -1,
        Some(j) => j as i32,
        // `VisibleRowid(pTab)`: not of a view (nor a WITHOUT ROWID table).
        None if super::is_rowid_name(z_col)
            && tab.has_rowid()
            && tab.tab_flags & super::subquery::TF_NoVisibleRowid == 0 =>
        {
            -1
        }
        None => return false,
    };
    e.i_table = i_table;
    e.i_column = i_col as i16;
    if e.flags & EP_DblQuoted != 0 {
        // A foreign key action's `old.X` carries the column affinity
        // (fkActionTrigger; see `fkey::mark_old_refs`).
        e.flags &= !EP_DblQuoted;
        if i_col >= 0 {
            e.aff_expr = tab.a_col[i_col as usize].affinity;
        }
    }
    e.y_tab = Some(tab);
    if i_col < 0 {
        e.aff_expr = SQLITE_AFF_INTEGER;
    } else {
        let bit = if i_col >= 32 {
            0xffff_ffff
        } else {
            1u32 << i_col
        };
        if i_table == 0 {
            p.trig.oldmask |= bit;
        } else {
            p.trig.newmask |= bit;
        }
    }
    true
}

/// The `TK_TRIGGER` arm of `sqlite3ExprCodeTarget`: `OP_Param`.
pub fn code_trigger_column(p: &mut Parse, e: &Expr, target: i32) -> i32 {
    let tab = e.y_tab.clone().expect("trigger column has a table");
    let i_col = e.i_column as i32;
    let p1 = e.i_table * (tab.n_col() + 1) + 1 + tab.column_to_storage(i_col as i16) as i32;
    p.v.add_op2(OP_Param, p1, target);
    p.v.comment(format!(
        "r[{}]={}.{}",
        target,
        if e.i_table != 0 { "new" } else { "old" },
        if i_col < 0 {
            "rowid"
        } else {
            tab.a_col[i_col as usize].name.as_str()
        }
    ));
    if i_col >= 0 && tab.a_col[i_col as usize].affinity == SQLITE_AFF_REAL {
        p.v.add_op1(OP_RealAffinity, target);
    }
    target
}

/// The `TK_RAISE` arm of `sqlite3ExprCodeTarget`.
pub fn code_raise(p: &mut Parse, e: &Expr, target: i32) -> Result<i32> {
    if p.trig.p_trigger_tab.is_none() {
        // sqlite3ErrorMsg and `return 0`: the coding goes on, so a later
        // error (a row value misused) replaces the message.
        p.z_err_msg = Some(String::from(
            "RAISE() may only be used within a trigger-program",
        ));
        p.hex_err = None;
        return Ok(target);
    }
    if e.aff_expr == OE_ABORT {
        p.may_abort();
    }
    if e.aff_expr == OE_IGNORE {
        p.v.add_op2(OP_Halt, 0, OE_IGNORE as i32);
    } else {
        let mut reg_free1 = 0;
        let msg = match e.p_left.as_deref() {
            Some(m) => m.clone(),
            None => Expr::leaf(TK_NULL),
        };
        let r1 = sqlite3_expr_code_temp(p, &msg, &mut reg_free1)?;
        p.v.add_op3(OP_Halt, SQLITE_CONSTRAINT_TRIGGER, e.aff_expr as i32, r1);
        p.release_temp_reg(reg_free1);
    }
    Ok(target)
}

/// `expr(A) ::= RAISE LP raisetype COMMA expr RP` (parse.y): the parser
/// hands `RAISE(…)` over as a `raise(action [, message])` call.
pub fn raise_from_ast(args: &[ast::Expr], vars: &mut VarList) -> Result<Expr> {
    let action = match args.first() {
        Some(ast::Expr::Literal(ast::Literal::Str(s), _)) => s.as_str(),
        // The parser hands RAISE over in this exact shape.
        _ => return Err(super::internal_error("malformed RAISE")),
    };
    let aff = match action {
        "ignore" => OE_IGNORE,
        "abort" => OE_ABORT,
        "fail" => OE_FAIL,
        "rollback" => OE_ROLLBACK,
        // The parser hands RAISE over in this exact shape.
        _ => return Err(super::internal_error("malformed RAISE")),
    };
    let left = match args.get(1) {
        Some(m) => Some(expr_from_ast(m, vars)?),
        None => None,
    };
    let mut e = Expr::pexpr(TK_RAISE, left, None);
    e.aff_expr = aff;
    Ok(e)
}

/// Move the sub-programs coded for a statement into its program (the
/// `sqlite3VdbeLinkSubProgram` list of the top-level `Vdbe`).
pub fn sqlite3_finish_triggers(p: &mut Parse) -> Result<()> {
    let subs = core::mem::take(&mut p.trig.a_sub);
    p.v.a_sub = subs
        .into_iter()
        // Every sub-program is filled in before its statement finishes.
        .map(|s| s.ok_or_else(|| super::internal_error("incomplete trigger program")))
        .collect::<Result<Vec<_>>>()?;
    Ok(())
}

/// `sqlite3VdbeHasSubProgram`: whether a sub-program has been linked into
/// the program (only the top-level program holds them).
pub fn sqlite3_vdbe_has_sub_program(p: &Parse) -> bool {
    is_toplevel(p) && !p.trig.a_sub.is_empty()
}
