//! The virtual-table opcodes of vdbe.c: `OP_VOpen`, `OP_VFilter`,
//! `OP_VColumn`, `OP_VNext`, and the `CURTYPE_VTAB` branch of `OP_Rowid`.
//!
//! A virtual-table cursor occupies its slot of `apCsr[]` as a
//! `CURTYPE_VTAB` [`VdbeCursor`] (so `OP_NullRow` / `OP_Close` / the
//! `nullRow` checks work as for any cursor); the module's cursor object
//! (`pCur->uc.pVCur`) is kept beside it in [`VtabCursors`], by slot.

use super::cursor::{BtCursor, CURTYPE_VTAB, VdbeCursor};
use super::exec::{VdbeEnv, VdbeExec};
use super::mem::Mem;
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::vm::codegen::vtab::{VTable, VtabCursor};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// `OPFLAG_NOCHNG`: `OP_VColumn` of an UPDATE for an unchanged column.
pub const OPFLAG_NOCHNG: u16 = 0x01;

/// One open virtual-table cursor: the table it reads and the module cursor.
struct VtabSlot {
    vtab: Rc<VTable>,
    cur: Box<dyn VtabCursor>,
}

/// The module cursors of a running program, by cursor number.
#[derive(Default)]
pub struct VtabCursors {
    slots: Vec<Option<VtabSlot>>,
}

impl VtabCursors {
    fn get(&mut self, i: i32) -> Result<&mut VtabSlot> {
        self.slots
            .get_mut(i as usize)
            .and_then(Option::as_mut)
            .ok_or_else(|| Error::Error(alloc::format!("vm: cursor {i} is not a virtual table")))
    }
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
        if self.vtab.slots.len() <= i {
            self.vtab.slots.resize_with(i + 1, || None);
        }
        self.vtab.slots[i] = Some(VtabSlot {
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
        let mut args: Vec<Mem> = self.a_mem[q + 2..q + 2 + n_arg].to_vec();
        let idx_str = match &op.p4 {
            P4::Static(s) => Some(*s),
            P4::Dynamic(z) => core::str::from_utf8(z).ok(),
            _ => None,
        };
        let slot = self.vtab.get(op.p1)?;
        slot.cur.filter(env, i_query, idx_str, &mut args)?;
        let res = slot.cur.eof();
        if let Some(c) = self.vtab_vdbe_cursor(op.p1) {
            c.null_row = false;
        }
        Ok(res)
    }

    /// `case OP_VColumn`.
    pub(super) fn op_vcolumn(&mut self, op: &VdbeOp) -> Result<()> {
        let null_row = self.vtab_vdbe_cursor(op.p1).is_none_or(|c| c.null_row);
        let dest = &mut self.a_mem[op.p3 as usize];
        dest.set_null();
        if null_row {
            return Ok(());
        }
        let slot = self.vtab.get(op.p1)?;
        if op.p5 & OPFLAG_NOCHNG != 0 {
            // MEM_Null|MEM_Zero: the column is unchanged (sqlite3_vtab_nochange).
            dest.flags |= super::mem::MEM_ZERO;
            dest.i = 0;
        }
        slot.cur.column(op.p2, dest)
    }

    /// `case OP_VNext`: returns whether to jump to P2 (there is a row).
    pub(super) fn op_vnext(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        if self.vtab_vdbe_cursor(op.p1).is_none_or(|c| c.null_row) {
            return Ok(false);
        }
        let slot = self.vtab.get(op.p1)?;
        slot.cur.next(env)?;
        Ok(!slot.cur.eof())
    }

    /// The `CURTYPE_VTAB` branch of `OP_Rowid` (`xRowid`), for a cursor
    /// that is not on a NULL row.
    pub(super) fn vtab_rowid(&mut self, i: i32) -> Result<i64> {
        self.vtab.get(i)?.cur.rowid()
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
    pub(super) fn op_rowid_vtab(&mut self, op: &VdbeOp) -> Result<()> {
        let null_row = self.vtab_vdbe_cursor(op.p1).is_none_or(|c| c.null_row);
        if null_row {
            self.a_mem[op.p2 as usize].set_null();
        } else {
            let v = self.vtab_rowid(op.p1)?;
            self.a_mem[op.p2 as usize].set_int(v);
        }
        Ok(())
    }
}
