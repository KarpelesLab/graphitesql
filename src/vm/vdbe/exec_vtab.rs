//! The virtual-table opcodes of vdbe.c: `OP_VOpen`, `OP_VFilter`,
//! `OP_VColumn`, `OP_VNext`, the `CURTYPE_VTAB` branch of `OP_Rowid`, and
//! the opcodes of the non-eponymous tables: `OP_VCreate`, `OP_VDestroy`,
//! `OP_VBegin`, `OP_VUpdate`, `OP_VRename` and `OP_VCheck`.
//!
//! A virtual-table cursor occupies its slot of `apCsr[]` as a
//! `CURTYPE_VTAB` [`VdbeCursor`] (so `OP_NullRow` / `OP_Close` / the
//! `nullRow` checks work as for any cursor); the module's cursor object
//! (`pCur->uc.pVCur`) is kept beside it in [`VtabCursors`], by slot.
//!
//! The module methods run with a [`VtabCtx`]: the program's environment
//! (the databases they read and write) and the database names the
//! program was prepared with.

use super::cursor::{BtCursor, CURTYPE_VTAB, VdbeCursor};
use super::exec::{VdbeEnv, VdbeExec};
use super::mem::Mem;
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::vm::codegen::vtab::{VTable, VtabCtx, VtabCursor};
use crate::vm::schema::{OE_ABORT, OE_IGNORE, OE_REPLACE};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// `OPFLAG_NOCHNG`: `OP_VColumn` of an UPDATE for an unchanged column.
pub const OPFLAG_NOCHNG: u16 = 0x01;

/// One open virtual-table cursor: the table it reads and the module cursor.
struct VtabSlot {
    vtab: Rc<VTable>,
    cur: Box<dyn VtabCursor>,
}

/// The module cursors of a running program, by cursor number, and the
/// virtual tables that have begun a transaction (`db->aVTrans`, for the
/// statement).
#[derive(Default)]
pub struct VtabCursors {
    slots: Vec<Option<VtabSlot>>,
    /// The tables `OP_VBegin` started (`sqlite3VtabBegin`'s "already in
    /// `aVTrans`" check).
    began: Vec<Rc<VTable>>,
}

impl VtabCursors {
    /// Close every module cursor and forget the tables begun (the end of a
    /// run), keeping the slot array.
    pub(super) fn reset(&mut self) {
        if !self.slots.is_empty() {
            self.slots.clear();
        }
        if !self.began.is_empty() {
            self.began.clear();
        }
    }

    /// `OP_Close` of cursor `i`: a virtual-table cursor is closed
    /// (`xClose`).
    pub(super) fn close(&mut self, i: i32) {
        if let Some(s) = self.slots.get_mut(i as usize) {
            *s = None;
        }
    }

    #[inline]
    fn get(&mut self, i: i32) -> Result<&mut VtabSlot> {
        self.slots
            .get_mut(i as usize)
            .and_then(Option::as_mut)
            .ok_or_else(|| not_vtab(i))
    }
}

#[cold]
fn not_vtab(i: i32) -> Error {
    Error::Error(alloc::format!("vm: cursor {i} is not a virtual table"))
}

/// `db->autoCommit` as the connection reports it (a program run without a
/// connection is in autocommit mode).
fn vtab_autocommit(env: &VdbeEnv) -> bool {
    env.func_host.is_none_or(|h| h.vm_autocommit())
}

/// The text of a register as `sqlite3_value_text` gives it (`None` for
/// NULL).
pub fn mem_text(m: &Mem) -> Option<String> {
    use super::mem::{MEM_BLOB, MEM_NULL, MEM_STR};
    if m.flags & MEM_NULL != 0 {
        return None;
    }
    if m.flags & (MEM_STR | MEM_BLOB) != 0 {
        return Some(String::from_utf8_lossy(&m.z[..m.n()]).into_owned());
    }
    let mut c = m.clone();
    c.stringify(false);
    Some(String::from_utf8_lossy(&c.z[..c.n()]).into_owned())
}

impl VdbeExec<'_> {
    /// The `CURTYPE_VTAB` cursor `i` (`p->apCsr[i]`), if open.
    fn vtab_vdbe_cursor(&mut self, i: i32) -> Option<&mut VdbeCursor> {
        self.cursors
            .get_mut(i as usize)
            .and_then(|c| c.as_deref_mut())
            .filter(|c| c.e_cur_type == CURTYPE_VTAB)
    }

    /// `case OP_VOpen`.
    pub(super) fn op_vopen(&mut self, op: &VdbeOp) -> Result<()> {
        let P4::Vtab(vtab) = &op.p4 else {
            return Err(Error::Error("vm: OP_VOpen without P4_VTAB".into()));
        };
        if self.vtab_vdbe_cursor(op.p1).is_some()
            && self
                .s
                .vtab
                .slots
                .get(op.p1 as usize)
                .and_then(Option::as_ref)
                .is_some_and(|s| Rc::ptr_eq(&s.vtab, vtab))
        {
            // This opcode is a no-op if the cursor is already open.
            return Ok(());
        }
        let cur = vtab.module.open()?;
        let c = VdbeCursor::new(CURTYPE_VTAB, -1, 0, BtCursor::new(0, None));
        self.alloc_cursor(op.p1, c);
        let i = op.p1 as usize;
        if self.s.vtab.slots.len() <= i {
            self.s.vtab.slots.resize_with(i + 1, || None);
        }
        self.s.vtab.slots[i] = Some(VtabSlot {
            vtab: Rc::clone(vtab),
            cur,
        });
        Ok(())
    }

    /// `case OP_VFilter`: returns whether to jump to P2 (the scan is empty).
    pub(super) fn op_vfilter(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        let q = op.p3 as usize;
        let i_query = self.a_mem[q].int_value() as i32;
        let n_arg = self.a_mem[q + 1].int_value().max(0) as usize;
        // xFilter reads (and may convert, as sqlite3_value_numeric_type
        // does) the argument registers themselves (`apArg[i] = &pArgc[i+1]`).
        let args = &mut self.a_mem[q + 2..q + 2 + n_arg];
        let idx_str = match &op.p4 {
            P4::Static(s) => Some(*s),
            P4::Dynamic(z) => core::str::from_utf8(z).ok(),
            _ => None,
        };
        let names = &self.p.vtab_db_names;
        let slot = self.s.vtab.get(op.p1)?;
        let mut ctx = VtabCtx {
            env,
            db_names: names,
            on_conflict: 0,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        slot.cur.filter(&mut ctx, i_query, idx_str, args)?;
        let res = slot.cur.eof();
        if let Some(c) = self.vtab_vdbe_cursor(op.p1) {
            c.null_row = false;
        }
        Ok(res)
    }

    /// `case OP_VColumn`: `xColumn` writes straight into register P3.
    #[inline(never)]
    pub(super) fn op_vcolumn(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let null_row = self.vtab_vdbe_cursor(op.p1).is_none_or(|c| c.null_row);
        let dest = &mut self.a_mem[op.p3 as usize];
        dest.set_null();
        if null_row {
            return Ok(());
        }
        let nochange = op.p5 & OPFLAG_NOCHNG != 0;
        if nochange {
            // MEM_Null|MEM_Zero: the column is unchanged (sqlite3_vtab_nochange).
            dest.flags |= super::mem::MEM_ZERO;
            dest.i = 0;
        }
        let slot = self
            .s
            .vtab
            .slots
            .get_mut(op.p1 as usize)
            .and_then(Option::as_mut)
            .ok_or_else(|| not_vtab(op.p1))?;
        let mut ctx = VtabCtx {
            env,
            db_names: &self.p.vtab_db_names,
            on_conflict: 0,
            nochange,
            db_flags: self.p.vtab_db_flags,
        };
        slot.cur.column(&mut ctx, op.p2, dest)
    }

    /// `case OP_VNext`: returns whether to jump to P2 (there is a row).
    #[inline(never)]
    pub(super) fn op_vnext(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        if self.vtab_vdbe_cursor(op.p1).is_none_or(|c| c.null_row) {
            return Ok(false);
        }
        let names = &self.p.vtab_db_names;
        let slot = self.s.vtab.get(op.p1)?;
        let mut ctx = VtabCtx {
            env,
            db_names: names,
            on_conflict: 0,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        slot.cur.next(&mut ctx)?;
        Ok(!slot.cur.eof())
    }

    /// The `CURTYPE_VTAB` branch of `OP_Rowid` (`xRowid`), for a cursor
    /// that is not on a NULL row.
    fn vtab_rowid(&mut self, i: i32, env: &mut VdbeEnv) -> Result<i64> {
        let names = &self.p.vtab_db_names;
        let slot = self.s.vtab.get(i)?;
        let mut ctx = VtabCtx {
            env,
            db_names: names,
            on_conflict: 0,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        slot.cur.rowid(&mut ctx)
    }

    /// `case OP_VBegin`: `sqlite3VtabBegin` (`xBegin` once per statement),
    /// with the `xSavepoint` calls of a statement inside a transaction
    /// (`sqlite3VtabSavepoint(SAVEPOINT_BEGIN)` of `OP_Transaction` for a
    /// statement journal, and of `sqlite3VtabBegin` under an open SAVEPOINT).
    pub(super) fn op_vbegin(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let P4::Vtab(vt) = &op.p4 else {
            return Ok(());
        };
        if self.s.vtab.began.iter().any(|b| Rc::ptr_eq(b, vt)) {
            return Ok(());
        }
        let autocommit = vtab_autocommit(env);
        let depth = env.func_host.map_or(0, |h| h.vm_savepoint_depth());
        let stmt_journal = self.p.uses_stmt_journal && !autocommit;
        let mut ctx = VtabCtx {
            env,
            db_names: &self.p.vtab_db_names,
            on_conflict: 0,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        let was_in_txn = vt.module.in_transaction();
        vt.module.begin(&mut ctx)?;
        if stmt_journal {
            vt.module.savepoint(&mut ctx, depth)?;
        } else if !was_in_txn && depth > 0 {
            vt.module.savepoint(&mut ctx, depth - 1)?;
        }
        self.s.vtab.began.push(Rc::clone(vt));
        Ok(())
    }

    /// Whether an `OP_VBegin` started a table.
    #[inline]
    pub(super) fn vtab_began(&self) -> bool {
        !self.s.vtab.began.is_empty()
    }

    /// The end of a successful statement for the tables it began: in
    /// autocommit mode the statement commits (`sqlite3VtabSync` +
    /// `sqlite3VtabCommit`); inside a transaction the tables stay part of
    /// it (`db->aVTrans`) until COMMIT / ROLLBACK, and a statement journal
    /// is released (`sqlite3VtabSavepoint(SAVEPOINT_RELEASE)`).
    pub(super) fn vtab_sync(&mut self, env: &mut VdbeEnv) -> Result<()> {
        let began = core::mem::take(&mut self.s.vtab.began);
        let autocommit = vtab_autocommit(env);
        let depth = env.func_host.map_or(0, |h| h.vm_savepoint_depth());
        for vt in &began {
            let mut ctx = VtabCtx {
                env,
                db_names: &self.p.vtab_db_names,
                on_conflict: 0,
                nochange: false,
                db_flags: self.p.vtab_db_flags,
            };
            if autocommit {
                vt.module.sync(&mut ctx)?;
                vt.module.commit(&mut ctx)?;
                // (an FTS3 flush's nested statements count as changes)
                self.s.prog.n_sub_change += vt.module.take_shadow_changes();
            } else if self.p.uses_stmt_journal {
                vt.module.release(&mut ctx, depth)?;
            }
        }
        Ok(())
    }

    /// A failed statement (`sqlite3VdbeHalt`, by the error and the
    /// conflict resolution, see [`halt_op`](super::halt_op)): in autocommit
    /// mode an `OR FAIL` statement still commits (`sqlite3VtabSync` +
    /// `sqlite3VtabCommit`), any other failure rolls back (`xRollback`);
    /// inside a transaction the statement journal is released, after
    /// `xRollbackTo` when the statement is undone (`vdbeCloseStatement`),
    /// and left alone when the whole transaction rolls back (the
    /// connection's `sqlite3RollbackAll` calls `xRollback`).
    pub(super) fn vtab_abort(&mut self, env: &mut VdbeEnv, e: &Error) {
        let op = super::halt_op(Some(e), self.error_action, self.p.uses_stmt_journal);
        let began = core::mem::take(&mut self.s.vtab.began);
        let autocommit = vtab_autocommit(env);
        let depth = env.func_host.map_or(0, |h| h.vm_savepoint_depth());
        for vt in &began {
            let mut ctx = VtabCtx {
                env,
                db_names: &self.p.vtab_db_names,
                on_conflict: 0,
                nochange: false,
                db_flags: self.p.vtab_db_flags,
            };
            if autocommit {
                if op == super::HaltOp::Release
                    && vt.module.sync(&mut ctx).is_ok()
                    && vt.module.commit(&mut ctx).is_ok()
                {
                    self.s.prog.n_sub_change += vt.module.take_shadow_changes();
                } else {
                    let _ = vt.module.rollback(&mut ctx);
                }
            } else if self.p.uses_stmt_journal && op != super::HaltOp::RollbackAll {
                if op == super::HaltOp::Rollback {
                    let _ = vt.module.rollback_to(&mut ctx, depth);
                }
                let _ = vt.module.release(&mut ctx, depth);
            }
        }
    }

    /// `case OP_VCreate`: `sqlite3VtabCallCreate` for the table named by
    /// register P2 in database P1 (whose `sqlite_schema` row the program
    /// has just written): connect its module and run `xCreate`.
    pub(super) fn op_vcreate(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let Some(z_tab) = mem_text(&self.a_mem[op.p2 as usize]) else {
            return Ok(());
        };
        let i_db = op.p1;
        // sqlite3FindTable: the row OP_ParseSchema loaded.
        let schema = match env.db(i_db) {
            super::exec::PagerRef::Read(p) => crate::schema::Schema::read(*p)?,
            super::exec::PagerRef::Write(w) => crate::schema::Schema::read(&**w)?,
        };
        let cvt = schema
            .objects()
            .iter()
            .find(|o| {
                o.obj_type == crate::schema::ObjectType::Table
                    && o.name.eq_ignore_ascii_case(&z_tab)
            })
            .and_then(|o| o.sql.as_deref())
            .and_then(|z| crate::sql::parse_one(z).ok());
        let Some(crate::sql::ast::Statement::CreateVirtualTable(cvt)) = cvt else {
            return Err(Error::Error(alloc::format!("no such table: {z_tab}")));
        };
        let mut tab = crate::vm::codegen::vtab::sqlite3_vtab_connect_in(
            &z_tab,
            &cvt.module,
            &cvt.args,
            i_db,
            Some(&schema),
        )?;
        // A module registered on the connection.
        if tab.is_none()
            && let Some(mods) = &self.p.app_modules
        {
            tab =
                crate::vtab::vm_app::app_vtab_connect(mods, &z_tab, &cvt.module, &cvt.args, i_db)?;
        }
        let Some(tab) = tab else {
            return Err(Error::Error(alloc::format!(
                "no such module: {}",
                cvt.module
            )));
        };
        let vt = tab.vtab.expect("virtual table");
        let mut ctx = VtabCtx {
            env,
            db_names: &self.p.vtab_db_names,
            on_conflict: 0,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        let r = vt.module.create(&mut ctx);
        self.s.prog.n_sub_change += vt.module.take_shadow_changes();
        r
    }

    /// `case OP_VDestroy`: `sqlite3VtabCallDestroy` (`xDestroy`) of the
    /// table P4 of database P1.
    pub(super) fn op_vdestroy(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let z = match &op.p4 {
            P4::Dynamic(z) => String::from_utf8_lossy(z).into_owned(),
            P4::Static(s) => String::from(*s),
            _ => return Ok(()),
        };
        let Some(vt) = self
            .p
            .vtab_destroy
            .iter()
            .find(|v| v.i_db == op.p1 && v.z_tab_name.eq_ignore_ascii_case(&z))
            .cloned()
        else {
            return Ok(());
        };
        let mut ctx = VtabCtx {
            env,
            db_names: &self.p.vtab_db_names,
            on_conflict: 0,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        vt.module.destroy(&mut ctx)
    }

    /// `case OP_VUpdate`: `xUpdate` with the P2 registers starting at P3;
    /// P5 is the conflict mode (`sqlite3_vtab_on_conflict`), P1 set for an
    /// INSERT (whose rowid becomes `db->lastRowid`).
    pub(super) fn op_vupdate(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let P4::Vtab(vt) = &op.p4 else {
            return Err(Error::Error("vm: OP_VUpdate without P4_VTAB".into()));
        };
        let n_arg = op.p2.max(0) as usize;
        let base = op.p3 as usize;
        let mut args: Vec<Mem> = self.a_mem[base..base + n_arg].to_vec();
        let mut ctx = VtabCtx {
            env,
            db_names: &self.p.vtab_db_names,
            on_conflict: op.p5 as u8,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        let r = vt.module.update(&mut ctx, &mut args);
        self.s.prog.n_sub_change += vt.module.take_shadow_changes();
        match r {
            Ok(rowid) => {
                if op.p1 != 0 {
                    env.last_insert_rowid.set(rowid);
                }
                self.n_change += 1;
                Ok(())
            }
            Err(e @ (Error::Constraint(_) | Error::ConstraintCode(..))) if vt.b_constraint => {
                if op.p5 as u8 == OE_IGNORE {
                    Ok(())
                } else {
                    self.error_action = if op.p5 as u8 == OE_REPLACE {
                        OE_ABORT
                    } else {
                        op.p5 as u8
                    };
                    Err(e)
                }
            }
            Err(e) => Err(e),
        }
    }

    /// `case OP_VRename`: `xRename` to the name in register P1.
    pub(super) fn op_vrename(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let P4::Vtab(vt) = &op.p4 else {
            return Err(Error::Error("vm: OP_VRename without P4_VTAB".into()));
        };
        let z = mem_text(&self.a_mem[op.p1 as usize]).unwrap_or_default();
        let mut ctx = VtabCtx {
            env,
            db_names: &self.p.vtab_db_names,
            on_conflict: 0,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        vt.module.rename(&mut ctx, &z)
    }

    /// `case OP_VCheck`: `xIntegrity` of table P4 of database P1 (P3 set
    /// for `quick_check`); the problem found, or NULL, into register P2.
    pub(super) fn op_vcheck(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.a_mem[op.p2 as usize].set_null();
        let P4::Table(tab) = &op.p4 else {
            return Ok(());
        };
        let Some(vt) = tab.vtab.clone() else {
            return Ok(());
        };
        let names = &self.p.vtab_db_names;
        let z_schema = names
            .get(op.p1.max(0) as usize)
            .cloned()
            .unwrap_or_else(|| String::from("main"));
        let mut ctx = VtabCtx {
            env,
            db_names: names,
            on_conflict: 0,
            nochange: false,
            db_flags: self.p.vtab_db_flags,
        };
        if let Some(z) = vt
            .module
            .integrity(&mut ctx, &z_schema, &tab.name, op.p3 != 0)?
        {
            self.a_mem[op.p2 as usize].set_str(z.as_bytes());
        }
        Ok(())
    }
}

impl VdbeExec<'_> {
    /// Whether cursor `i` is a virtual-table cursor (`OP_Rowid` dispatch).
    #[inline]
    pub(super) fn is_vtab_cursor(&self, i: i32) -> bool {
        self.cursors
            .get(i as usize)
            .and_then(|c| c.as_deref())
            .is_some_and(|c| c.e_cur_type == CURTYPE_VTAB)
    }

    /// `case OP_Rowid` on a `CURTYPE_VTAB` cursor.
    pub(super) fn op_rowid_vtab(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let null_row = self.vtab_vdbe_cursor(op.p1).is_none_or(|c| c.null_row);
        if null_row {
            self.a_mem[op.p2 as usize].set_null();
        } else {
            let v = self.vtab_rowid(op.p1, env)?;
            self.a_mem[op.p2 as usize].set_int(v);
        }
        Ok(())
    }
}
