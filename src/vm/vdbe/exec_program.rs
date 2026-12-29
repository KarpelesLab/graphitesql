//! Trigger sub-programs and foreign-key counters (vdbe.c): `OP_Program`,
//! `OP_Param`, the frame-popping half of `OP_Halt`, `OP_FkCounter`,
//! `OP_FkIfZero`, and the `sqlite3VdbeCheckFk` test of `sqlite3VdbeHalt`.
//!
//! A sub-program (`P4_SUBPROGRAM`, a trigger or a foreign-key action) runs
//! in a *frame* (`VdbeFrame`, vdbeInt.h): `OP_Program` saves the caller's
//! registers, cursors, `OP_Once` flags, program counter and change counter,
//! gives the sub-program fresh ones, and jumps to its first instruction;
//! the sub-program's successful `OP_Halt` restores the caller
//! (`sqlite3VdbeFrameRestore`) and resumes after the `OP_Program` — or, for
//! `RAISE(IGNORE)` (`OP_Halt` with `P2 == OE_Ignore`), at the `OP_Program`'s
//! jump target. An error halt inside a frame fails the whole statement, as
//! in C. `OP_Param` reads a register of the calling frame (the OLD.* / NEW.*
//! values of the row that fired the trigger).
//!
//! This module is a child of `exec` (declared there with `#[path]`) so that
//! it can save and restore the interpreter's private per-frame state.

use super::{RowSet, VdbeCursor, VdbeEnv, VdbeExec};
use crate::error::{Error, Result};
use crate::vm::schema::{OE_ABORT, OE_IGNORE};
use crate::vm::vdbe::{Mem, P4, VdbeOp};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// `SQLITE_MAX_TRIGGER_DEPTH` (`db->aLimit[SQLITE_LIMIT_TRIGGER_DEPTH]`).
const SQLITE_MAX_TRIGGER_DEPTH: usize = 1000;

/// `SQLITE_CONSTRAINT_FOREIGNKEY`.
const SQLITE_CONSTRAINT_FOREIGNKEY: i32 = 19 | (3 << 8);

/// A saved caller context (`struct VdbeFrame`).
struct VdbeFrame {
    /// The caller's program: `None` is the main program, `Some(i)` the
    /// sub-program `a_sub[i]` (`aOp`).
    parent: Option<usize>,
    /// `pc`: address of the calling `OP_Program` in the caller.
    pc: i32,
    /// The caller's `aMem`.
    a_mem: Vec<Mem>,
    /// The caller's `apCsr`.
    cursors: Vec<Option<Box<VdbeCursor>>>,
    /// The caller's `aOnce`.
    once: Vec<u32>,
    /// The caller's RowSet objects (they live in its registers).
    rowsets: BTreeMap<usize, RowSet>,
    /// `nChange`: the caller's change counter.
    n_change: i64,
    /// `lastRowid`: `db->lastRowid` when the frame was entered.
    last_rowid: i64,
    /// `token` of the sub-program running in this frame.
    token: usize,
    /// The caller's virtual-table cursors (`exec_vtab`).
    vtab: crate::vm::vdbe::exec_vtab::VtabCursors,
    // changes() in trigger programs (field appended at the end):
    /// `nDbChange`: `db->nChange` when the frame was entered.
    n_db_change: Option<i64>,
    /// The caller's `OP_OpenDup` groups: they are keyed by cursor number,
    /// which a sub-program reuses for its own cursors.
    eph_dups: crate::vm::vdbe::exec_agg::DupGroups,
    /// The caller's aggregate contexts: they are keyed by register, and
    /// live in the caller's `aMem` in C.
    agg_ctx: Vec<Option<crate::vm::vdbe::exec_agg::AggCtx>>,
}

/// The run-time state of sub-programs and foreign-key counters (the
/// `pFrame` / `nFrame` fields of `Vdbe` and the deferred-constraint
/// counters of `sqlite3`).
#[derive(Default)]
pub struct ProgramState {
    /// `pFrame` chain, innermost last.
    frames: Vec<VdbeFrame>,
    /// The program being run: `None` is the main program, `Some(i)` the
    /// sub-program `a_sub[i]`.
    cur: Option<usize>,
    /// `db->nDeferredCons`: the connection's counter as the statement
    /// starts, handed back to it when the statement ends (COMMIT checks it).
    pub n_deferred_cons: i64,
    /// `db->nDeferredImmCons`.
    pub n_deferred_imm_cons: i64,
    /// `db->flags & SQLITE_DeferFKs` (`PRAGMA defer_foreign_keys`).
    pub defer_fks: bool,
    /// The statement commits on success (`db->autoCommit`): deferred
    /// foreign-key violations then fail it (`sqlite3VdbeCheckFk(p, 1)`).
    pub autocommit: bool,
    /// Rows changed by sub-programs (`sqlite3VdbeSetChanges` adds them to
    /// `db->nTotalChange` when a frame halts).
    pub n_sub_change: i64,
    // changes() in trigger programs (field appended at the end):
    /// `db->nChange` as an `OP_ResetCount` of a sub-program set it, which
    /// `changes()` then returns; `None`: the connection's value.
    pub db_change: Option<i64>,
}

impl ProgramState {
    /// The state of a fresh execution, keeping the frame stack's
    /// allocation (the stack is empty: the program halted in its main
    /// program).
    pub(super) fn reset(&mut self) {
        debug_assert!(self.frames.is_empty());
        self.frames.clear();
        self.cur = None;
        self.n_deferred_cons = 0;
        self.n_deferred_imm_cons = 0;
        self.defer_fks = false;
        self.autocommit = false;
        self.n_sub_change = 0;
        self.db_change = None;
    }

    /// `nFrame`: the sub-program nesting depth (`sqlite3_preupdate_depth`).
    pub fn depth(&self) -> usize {
        self.frames.len()
    }

    /// The registers of the main program while a sub-program runs (the
    /// `aMem` of the outermost `VdbeFrame`), `None` in the main program.
    pub(super) fn root_mem(&mut self) -> Option<&mut Vec<Mem>> {
        self.frames.first_mut().map(|f| &mut f.a_mem)
    }
}

impl<'v> VdbeExec<'v> {
    /// The instructions of the program now running (`p->aOp`).
    pub(super) fn cur_ops(&self) -> &'v [VdbeOp] {
        match self.s.prog.cur {
            None => &self.p.a_op,
            Some(i) => &self.p.a_sub[i].a_op,
        }
    }

    /// The offset of the running program's instruction counters in the
    /// scan status (`None`: not compiled with scan status).
    #[inline]
    pub(super) fn scan_base(&self) -> Option<(&'v crate::vm::vdbe::scanstatus::ScanState, usize)> {
        let s = self.p.scan.as_deref()?;
        Some((s, s.base(self.s.prog.cur)?))
    }

    /// `OP_Program`: run the sub-program of P4 in a new frame. `pc` is the
    /// address of the instruction. Returns whether control moved to the
    /// sub-program (`false`: a recursive invocation of a trigger that may
    /// not recurse; execution continues with the next instruction).
    pub(super) fn op_program(&mut self, op: &VdbeOp, pc: i32, env: &mut VdbeEnv) -> Result<bool> {
        let P4::SubProgram(i_sub) = op.p4 else {
            return Err(Error::Error("vm: OP_Program without a sub-program".into()));
        };
        let p = self.p;
        let prog = p
            .a_sub
            .get(i_sub)
            .ok_or_else(|| Error::Error("vm: missing sub-program".into()))?;
        // Recursive invocation of triggers is disabled when P5 is set.
        if op.p5 != 0 && self.s.prog.frames.iter().any(|f| f.token == prog.token) {
            return Ok(false);
        }
        if self.s.prog.frames.len() >= SQLITE_MAX_TRIGGER_DEPTH {
            return Err(Error::Error("triggers nested too deep".into()));
        }
        let n_mem = (prog.n_mem + 1).max(1) as usize;
        let mut cursors = Vec::new();
        cursors.resize_with(prog.n_csr.max(0) as usize, || None);
        let frame = VdbeFrame {
            parent: self.s.prog.cur,
            pc,
            a_mem: core::mem::replace(&mut self.a_mem, alloc::vec![Mem::default(); n_mem]),
            cursors: core::mem::replace(&mut self.cursors, cursors),
            once: core::mem::replace(&mut self.s.once, alloc::vec![0; prog.a_op.len()]),
            rowsets: core::mem::take(&mut self.s.rowsets),
            n_change: self.n_change,
            last_rowid: env.last_insert_rowid.get(),
            token: prog.token,
            vtab: core::mem::take(&mut self.s.vtab),
            n_db_change: self.s.prog.db_change,
            eph_dups: core::mem::take(&mut self.s.eph_dups),
            agg_ctx: core::mem::take(&mut self.s.agg_ctx),
        };
        self.s.prog.frames.push(frame);
        self.n_change = 0;
        self.s.prog.cur = Some(i_sub);
        self.pc = 0;
        Ok(true)
    }

    /// The `sqlite3VdbeSetChanges` half of `OP_ResetCount`: inside a
    /// trigger frame, the step's changes count in `total_changes()`.
    pub(super) fn reset_count_program(&mut self) {
        if self.s.prog.cur.is_some() {
            self.s.prog.n_sub_change += self.n_change;
            self.s.prog.db_change = Some(self.n_change);
        }
    }

    /// `OP_Param`: copy register `P1 + (the calling OP_Program's P1)` of
    /// the calling frame into register P2.
    pub(super) fn op_param(&mut self, op: &VdbeOp) -> Result<()> {
        let f = self
            .s
            .prog
            .frames
            .last()
            .ok_or_else(|| Error::Error("vm: OP_Param outside a sub-program".into()))?;
        let p = self.p;
        let caller = match f.parent {
            None => &p.a_op,
            Some(i) => &p.a_sub[i].a_op,
        };
        let base = caller.get(f.pc as usize).map_or(0, |o| o.p1);
        let src = f
            .a_mem
            .get((op.p1 + base) as usize)
            .ok_or_else(|| Error::Error("vm: OP_Param register out of range".into()))?;
        self.a_mem[op.p2 as usize].copy_from(src);
        Ok(())
    }

    /// Whether `OP_Halt` `op` ends the statement successfully with nothing
    /// else to do: not in a trigger program ([`op_halt_program`]), no
    /// error, no foreign key constraint outstanding, no virtual table to
    /// sync.
    ///
    /// [`op_halt_program`]: Self::op_halt_program
    #[inline(always)]
    pub(super) fn halt_plain(&self, op: &VdbeOp) -> bool {
        op.p1 == 0
            && self.s.prog.frames.is_empty()
            && self.n_fk_constraint == 0
            && (!self.s.prog.autocommit
                || self.s.prog.n_deferred_cons + self.s.prog.n_deferred_imm_cons == 0)
            && !self.vtab_began()
    }

    /// The part of `OP_Halt` that concerns sub-programs and foreign keys,
    /// run before the halt proper. A successful halt of a sub-program
    /// returns control to the caller (`Ok(true)`). A successful halt of the
    /// main program first checks the foreign-key counters
    /// (`sqlite3VdbeCheckFk`): a violation fails the statement.
    pub(super) fn op_halt_program(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        if op.p1 != 0 {
            return Ok(false);
        }
        let Some(f) = self.s.prog.frames.pop() else {
            if self.n_fk_constraint > 0
                || (self.s.prog.autocommit
                    && self.s.prog.n_deferred_cons + self.s.prog.n_deferred_imm_cons > 0)
            {
                self.rc = SQLITE_CONSTRAINT_FOREIGNKEY;
                self.error_action = OE_ABORT;
                self.halted = true;
                return Err(Error::ConstraintCode(
                    "FOREIGN KEY constraint failed".into(),
                    SQLITE_CONSTRAINT_FOREIGNKEY,
                ));
            }
            return Ok(false);
        };
        // sqlite3VdbeSetChanges(db, p->nChange) + sqlite3VdbeFrameRestore.
        self.s.prog.n_sub_change += self.n_change;
        self.n_change = f.n_change;
        self.s.prog.db_change = f.n_db_change;
        env.last_insert_rowid.set(f.last_rowid);
        self.a_mem = f.a_mem;
        self.cursors = f.cursors;
        self.s.vtab = f.vtab;
        self.s.once = f.once;
        self.s.rowsets = f.rowsets;
        self.s.eph_dups = f.eph_dups;
        self.s.agg_ctx = f.agg_ctx;
        self.s.prog.cur = f.parent;
        let caller = self.cur_ops();
        self.pc = if op.p2 as u8 == OE_IGNORE {
            // RAISE(IGNORE): jump to the P2 of the calling OP_Program.
            caller.get(f.pc as usize).map_or(f.pc + 1, |o| o.p2)
        } else {
            f.pc + 1
        };
        Ok(true)
    }

    /// `OP_FkCounter`.
    pub(super) fn op_fk_counter(&mut self, op: &VdbeOp) {
        if op.p1 != 0 {
            self.s.prog.n_deferred_cons += op.p2 as i64;
        } else if self.s.prog.defer_fks {
            self.s.prog.n_deferred_imm_cons += op.p2 as i64;
        } else {
            self.n_fk_constraint += op.p2 as i64;
        }
    }

    /// `OP_FkIfZero`: whether to jump to P2.
    pub(super) fn op_fk_if_zero(&self, op: &VdbeOp) -> bool {
        if op.p1 != 0 {
            self.s.prog.n_deferred_cons + self.s.prog.n_deferred_imm_cons == 0
        } else {
            self.n_fk_constraint == 0 && self.s.prog.n_deferred_imm_cons == 0
        }
    }

    /// Mark the b-tree cursors of the calling frames on the b-tree rooted
    /// at `root` of database `i_db` `BTCF_Multiple` (a cursor on it is
    /// opening): whether there are any.
    pub(super) fn mark_frame_cursors(&mut self, i_db: i32, root: u32) -> bool {
        let mut found = false;
        for f in &mut self.s.prog.frames {
            for c in f.cursors.iter_mut().flatten() {
                if c.e_cur_type == super::CURTYPE_BTREE
                    && c.eph.is_none()
                    && c.bt.root == root
                    && c.i_db.max(0) == i_db
                {
                    c.bt.multiple = true;
                    found = true;
                }
            }
        }
        found
    }

    /// The `saveAllCursors` part for the cursors of the calling frames,
    /// which share the b-trees of the running sub-program.
    pub(super) fn save_frame_cursors(
        &mut self,
        pg: &dyn crate::pager::PageSource,
        i_db: i32,
        root: u32,
    ) -> Result<()> {
        for f in &mut self.s.prog.frames {
            for c in f.cursors.iter_mut().flatten() {
                if c.e_cur_type == super::CURTYPE_BTREE
                    && c.eph.is_none()
                    && c.bt.root == root
                    && c.i_db.max(0) == i_db
                {
                    c.bt.save_position(pg)?;
                }
            }
        }
        Ok(())
    }
}
