//! The pre-update hook (`sqlite3VdbePreUpdateHook`, vdbeaux.c): what
//! `OP_Insert` and `OP_Delete` report before they change a row when the
//! connection has a pre-update callback (the session extension's).
//!
//! The callback cannot reach the connection while the program holds its
//! pager, so the VM records each call — the operation, the table, both
//! keys, the old row (`sqlite3_preupdate_old`) and the new row
//! (`sqlite3_preupdate_new`) as records, and the trigger depth
//! (`sqlite3_preupdate_depth`) — and the caller delivers them in order once
//! the program stops.

use super::P4;
use super::VdbeOp;
use super::exec::{VdbeEnv, VdbeExec, cur_pg, cursor_restore, eph_ref, finish_moveto};
use super::mem::Mem;
use super::record::make_record;
use crate::error::Result;
use crate::vm::schema::Table;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// One `xPreUpdateCallback` call.
#[derive(Debug, Clone)]
pub struct PreUpdate {
    /// `SQLITE_INSERT`, `SQLITE_DELETE` or `SQLITE_UPDATE`.
    pub op: i32,
    /// The database written (`db->aDb[pCsr->iDb]`): 0 for `main`, 1 for
    /// `temp`, 2 and up for the attached databases.
    pub i_db: i32,
    /// The table changed (`zTbl`).
    pub tab: Rc<Table>,
    /// `iKey1`: the rowid before the change (the new rowid for an INSERT).
    pub key1: i64,
    /// `iKey2`: the rowid after the change (`iKey1` for INSERT / DELETE).
    pub key2: i64,
    /// The old row's record (DELETE / UPDATE).
    pub old: Option<Vec<u8>>,
    /// The new row's record (INSERT / UPDATE).
    pub new: Option<Vec<u8>>,
    /// `sqlite3_preupdate_depth`: 0 for the statement itself, 1 for a
    /// top-level trigger (or foreign-key action) program, and so on.
    pub depth: usize,
}

/// The hook state of one execution.
#[derive(Debug, Default)]
pub struct HookState {
    /// `db->xPreUpdateCallback != 0`: the calls made, in order.
    pub pre_update: Option<Vec<PreUpdate>>,
}

/// `SQLITE_DELETE`.
const SQLITE_DELETE: i32 = 9;
/// `SQLITE_INSERT`.
const SQLITE_INSERT: i32 = 18;
/// `SQLITE_UPDATE`.
const SQLITE_UPDATE: i32 = 23;

impl VdbeExec<'_> {
    /// The pre-update hook of `OP_Insert` (not for `OPFLAG_ISUPDATE`: the
    /// `OP_Delete` of the UPDATE reported it): the new record is register
    /// `p2`, the rowid register `p3`.
    pub(super) fn pre_update_insert(&mut self, op: &VdbeOp, is_update: bool) {
        let (Some(calls), P4::Table(tab)) = (self.s.hook.pre_update.as_mut(), &op.p4) else {
            return;
        };
        if is_update {
            return;
        }
        let i_db = self
            .cursors
            .get(op.p1 as usize)
            .and_then(|c| c.as_deref())
            .map_or(0, |c| c.i_db);
        let key = self.a_mem[op.p3 as usize].i;
        let mut data = self.a_mem[op.p2 as usize].clone();
        data.expand_blob();
        calls.push(PreUpdate {
            i_db,
            op: SQLITE_INSERT,
            tab: Rc::clone(tab),
            key1: key,
            key2: key,
            old: None,
            new: Some(data.z),
            depth: self.s.prog.depth(),
        });
    }

    /// The pre-update hook of `OP_Delete`: the old row is the one under
    /// cursor `p1`; for `OPFLAG_ISUPDATE` the new rowid is register `p3` and
    /// the new row the registers after it (`iNewReg+1+iStore`).
    pub(super) fn pre_update_delete(
        &mut self,
        op: &VdbeOp,
        is_update: bool,
        env: &mut VdbeEnv,
    ) -> Result<()> {
        let P4::Table(tab) = &op.p4 else {
            return Ok(());
        };
        if self.s.hook.pre_update.is_none() {
            return Ok(());
        }
        let tab = Rc::clone(tab);
        let (i_db, key1, old) = {
            let Some(c) = self
                .cursors
                .get_mut(op.p1 as usize)
                .and_then(|c| c.as_deref_mut())
            else {
                return Ok(());
            };
            if c.deferred_moveto {
                finish_moveto(c, env)?;
            }
            cursor_restore(c, env)?;
            // A WITHOUT ROWID table: the old row is the PRIMARY KEY index
            // entry (in index column order), and both keys are 0.
            let key = if c.bt.is_intkey() {
                c.bt.integer_key()?
            } else {
                0
            };
            let mut rec = Vec::new();
            let g = eph_ref(&c.eph);
            c.bt.payload_into(cur_pg(&g, env.db(c.i_db)), &mut rec)?;
            (c.i_db, key, rec)
        };
        let (op_code, key2, new) = if is_update {
            let reg = op.p3 as usize;
            let key2 = if tab.has_rowid() {
                self.a_mem[reg].i
            } else {
                0
            };
            let n = tab.n_nv_col() as usize;
            let mut mems: Vec<Mem> = self.a_mem[reg + 1..reg + 1 + n].to_vec();
            let mut st = Vec::new();
            let mut rec = Vec::new();
            make_record(&mut mems, 4, &mut st, &mut rec);
            (SQLITE_UPDATE, key2, Some(rec))
        } else {
            (SQLITE_DELETE, key1, None)
        };
        let depth = self.s.prog.depth();
        if let Some(calls) = self.s.hook.pre_update.as_mut() {
            calls.push(PreUpdate {
                i_db,
                op: op_code,
                tab,
                key1,
                key2,
                old: Some(old),
                new,
                depth,
            });
        }
        Ok(())
    }
}
