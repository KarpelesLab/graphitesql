//! The `stat_init` / `stat_push` / `stat_get` functions of `ANALYZE`
//! (analyze.c, without `SQLITE_ENABLE_STAT4`).
//!
//! `stat_init` returns a pointer to its `StatAccum` disguised as a BLOB; here
//! the BLOB holds the index of the accumulator in
//! [`DdlExec::stat_accums`](super::exec_ddl::DdlExec::stat_accums).

use super::exec::VdbeExec;
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::vm::codegen::analyze::{STAT_GET, STAT_INIT, STAT_PUSH};
use alloc::vec::Vec;

/// `StatAccum` (the fields a non-STAT4 build keeps).
#[derive(Debug, Clone, Default)]
pub struct StatAccum {
    /// `nEst`: the estimated number of rows.
    n_est: u64,
    /// `nRow`: rows visited so far.
    n_row: u64,
    /// `nLimit`: the analysis row-scan limit.
    n_limit: u64,
    /// `nCol`: columns in the index including the rowid / PK.
    n_col: usize,
    /// `nKeyCol`: index columns without the rowid / PK.
    n_key_col: usize,
    /// `nSkipAhead`.
    n_skip_ahead: u8,
    /// `current.anDLt`.
    an_dlt: Vec<u64>,
}

/// Which statistics function `op` calls (`None`: another function).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum StatFunc {
    /// `stat_init`.
    Init,
    /// `stat_push`.
    Push,
    /// `stat_get`.
    Get,
}

/// The statistics function `op` calls, if it calls one.
#[inline]
pub(super) fn stat_call(op: &VdbeOp) -> Option<StatFunc> {
    let P4::FuncCtx(def, _) = &op.p4 else {
        return None;
    };
    // (Run for every `stat_push` of an ANALYZE: the names are told apart
    // by their length and last byte before they are compared.)
    let name = def.name.as_bytes();
    match (name.len(), name.last()) {
        (9, Some(b'h')) if name == STAT_PUSH.as_bytes() => Some(StatFunc::Push),
        (9, Some(b't')) if name == STAT_INIT.as_bytes() => Some(StatFunc::Init),
        (8, Some(b't')) if name == STAT_GET.as_bytes() => Some(StatFunc::Get),
        _ => None,
    }
}

/// Whether `op` calls one of the statistics functions.
pub(super) fn is_stat_call(op: &VdbeOp) -> bool {
    stat_call(op).is_some()
}

impl VdbeExec<'_> {
    /// The accumulator a `stat_init` BLOB in register `reg` refers to.
    #[inline]
    fn stat_accum(&mut self, reg: i32) -> Result<&mut StatAccum> {
        let m = &self.a_mem[reg as usize];
        let i = <[u8; 4]>::try_from(m.z.as_slice())
            .map(u32::from_le_bytes)
            .map_err(|_| Error::Error("stat_push: not a StatAccum".into()))?;
        self.s
            .ddl
            .stat_accums
            .get_mut(i as usize)
            .ok_or_else(|| Error::Error("stat_push: not a StatAccum".into()))
    }

    /// `case OP_Function` of `stat_init` (`statInit`), `stat_push`
    /// (`statPush`) and `stat_get` (`statGet`).
    pub(super) fn op_stat_func(&mut self, op: &VdbeOp) -> Result<()> {
        let Some(func) = stat_call(op) else {
            // Only called for the statistics functions.
            return Err(crate::vm::codegen::internal_error("stat function call"));
        };
        self.op_stat_call(op, func)
    }

    /// [`op_stat_func`](Self::op_stat_func) of the statistics function
    /// `func`.
    pub(super) fn op_stat_call(&mut self, op: &VdbeOp, func: StatFunc) -> Result<()> {
        let arg = |s: &Self, i: i32| {
            let m = &s.a_mem[(op.p2 + i) as usize];
            if m.flags & super::mem::MEM_INT != 0 {
                m.i
            } else {
                m.int_value()
            }
        };
        if func == StatFunc::Init {
            let n_col = arg(self, 0).max(1) as usize;
            let acc = StatAccum {
                n_col,
                n_key_col: arg(self, 1) as usize,
                n_est: arg(self, 2) as u64,
                n_row: 0,
                n_limit: arg(self, 3) as i32 as u64,
                n_skip_ahead: 0,
                an_dlt: alloc::vec![0; n_col],
            };
            let i = self.s.ddl.stat_accums.len() as u32;
            self.s.ddl.stat_accums.push(acc);
            self.a_mem[op.p3 as usize].set_blob(&i.to_le_bytes());
        } else if func == StatFunc::Push {
            let i_chng = arg(self, 1).max(0) as usize;
            let p = self.stat_accum(op.p2)?;
            if p.n_row != 0
                && let Some(d) = p.an_dlt.get_mut(i_chng..)
            {
                for d in d {
                    *d += 1;
                }
            }
            p.n_row += 1;
            let mut out = None;
            if p.n_limit != 0 && p.n_row > p.n_limit * (u64::from(p.n_skip_ahead) + 1) {
                p.n_skip_ahead = p.n_skip_ahead.wrapping_add(1);
                out = Some(i64::from(p.an_dlt[0] > 0));
            }
            match out {
                Some(v) => self.a_mem[op.p3 as usize].set_int(v),
                None => self.a_mem[op.p3 as usize].set_null(),
            }
        } else {
            let p = self.stat_accum(op.p2)?;
            let mut s = alloc::format!(
                "{}",
                if p.n_skip_ahead != 0 {
                    p.n_est
                } else {
                    p.n_row
                }
            );
            for i in 0..p.n_key_col.min(p.n_col) {
                let n_distinct = p.an_dlt[i] + 1;
                // (nRow + nDistinct - 1) / nDistinct
                let mut i_val = p.n_row.div_ceil(n_distinct);
                if i_val == 2 && p.n_row * 10 <= n_distinct * 11 {
                    i_val = 1;
                }
                s.push_str(&alloc::format!(" {i_val}"));
            }
            self.a_mem[op.p3 as usize].set_str(s.as_bytes());
        }
        Ok(())
    }
}
