//! The opcodes of `PRAGMA integrity_check` (vdbe.c): `OP_IntegrityCk`,
//! `OP_IFindKey`, and `OP_OpenRead` on the TEMP database.
//!
//! `OP_IntegrityCk` runs graphitesql's port of `sqlite3BtreeIntegrityCheck`
//! (`crate::connection::integrity::PageAccounting`: the `aPgRef` page bitmap,
//! `checkTreePage`, `checkList`, `checkPtrmap`) over the root pages in P4
//! and stores each b-tree's entry count in `r[P3+i]` (`aCnt[]`), which the
//! program compares to find indexes with the wrong number of entries.
//! Structural problems are reported with a `Tree N: ` prefix rather than
//! SQLite's `Tree N page M cell C: `.
//!
//! graphitesql opens the TEMP database lazily and the router only runs VM
//! programs while it is closed, so TEMP is an empty database: its
//! `sqlite_temp_master` opens as an empty table and its integrity check
//! finds nothing.

use super::exec::{PagerRef, VdbeEnv, VdbeExec};
use super::{P4, VdbeOp};
use crate::btree::page::BtreePage;
use crate::error::{Error, Result};
use crate::pager::PageSource;
use alloc::string::String;
use alloc::vec::Vec;

/// The number of entries of the b-tree rooted at `root`: the rows of a
/// table, the keys of an index (`checkTreePage`'s count).
fn btree_entry_count(src: &dyn PageSource, root: u32) -> Result<i64> {
    let mut total: i64 = 0;
    let mut todo: Vec<u32> = alloc::vec![root];
    let mut visited = 0usize;
    while let Some(pgno) = todo.pop() {
        visited += 1;
        if visited > src.page_count() as usize + 1 {
            return Err(Error::Corrupt("b-tree loop".into()));
        }
        let page = BtreePage::parse(src.page(pgno)?)?;
        let n = page.num_cells();
        let ty = page.page_type();
        if ty.is_leaf() || !ty.is_table() {
            total += n as i64;
        }
        if !ty.is_leaf() {
            for i in 0..=n {
                todo.push(page.child_pointer(i)?);
            }
        }
    }
    Ok(total)
}

impl VdbeExec<'_> {
    /// `case OP_IntegrityCk`.
    pub(super) fn op_integrity_ck(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let P4::IntArray(a_root) = &op.p4 else {
            return Err(Error::Error(
                "vm: OP_IntegrityCk without P4_INTARRAY".into(),
            ));
        };
        let mx_err = (self.a_mem[op.p1 as usize].i + 1).max(0) as usize;
        let mut problems: Vec<String> = Vec::new();
        let mut counts: Vec<Option<i64>> = Vec::with_capacity(a_root.len());
        if env.has_db(i32::from(op.p5)) {
            let src: &dyn PageSource = match env.db(i32::from(op.p5)) {
                PagerRef::Read(p) => *p,
                PagerRef::Write(w) => &**w,
            };
            // bPartial: a single-table check (aRoot[0] == 0) skips the
            // freelist and the unused-page sweep.
            let partial = a_root.first() == Some(&0);
            if src.page_count() > 0 {
                let mut acct = crate::connection::integrity::PageAccounting::new(src, mx_err);
                if !partial {
                    acct.check_freelist(&mut problems);
                    let max_root = a_root.iter().copied().max().unwrap_or(0);
                    acct.check_rootpage_header(max_root, &mut problems);
                }
                for &root in a_root {
                    if root == 0 {
                        counts.push(None);
                        continue;
                    }
                    let before = problems.len();
                    acct.check_tree(root, &alloc::format!("Tree {root}"), &mut problems);
                    counts.push(if problems.len() == before {
                        btree_entry_count(src, root).ok()
                    } else {
                        None
                    });
                }
                if !partial {
                    acct.check_never_used(&mut problems);
                }
            }
        } else {
            // The TEMP database before its creation: empty.
            for &root in a_root {
                counts.push((root != 0).then_some(0));
            }
        }
        for (i, c) in counts.into_iter().enumerate() {
            if let Some(n) = c {
                self.a_mem[op.p3 as usize + i].set_int(n);
            }
        }
        let n_err = problems.len() as i64;
        let out = op.p1 as usize + 1;
        if n_err == 0 {
            self.a_mem[out].set_null();
        } else {
            self.a_mem[op.p1 as usize].i -= n_err - 1;
            self.a_mem[out].set_str(problems.join("\n").as_bytes());
        }
        Ok(())
    }

    /// `case OP_IFindKey`: `sqlite3VdbeFindIndexKey` (a nearby index entry
    /// whose floating-point fields differ by at most 2 ULPs) is not ported;
    /// no such entry is ever found, so the instruction always jumps.
    pub(super) fn op_ifind_key(&mut self, op: &VdbeOp) {
        self.pc = op.p2;
    }

    /// `case OP_OpenRead` on the TEMP database (P3 == 1): its (empty)
    /// tables open as empty cursors.
    pub(super) fn op_open_read_temp(&mut self, op: &VdbeOp) -> Result<()> {
        // Until TEMP is created its schema (the code generator's) holds no
        // table, so its schema table (root page 1) is the only b-tree a
        // program can open there.
        let P4::Int32(n_field) = op.p4 else {
            return Err(crate::vm::codegen::internal_error(
                "OP_OpenRead of an index of the uncreated TEMP",
            ));
        };
        if op.p2 != 1 {
            return Err(crate::vm::codegen::internal_error(
                "OP_OpenRead of a table of the uncreated TEMP",
            ));
        }
        let wp = super::exec::ephemeral_pager()?;
        self.open_ephemeral(op.p1, n_field as u16, None, wp)
    }

    /// `case OP_Checkpoint` (`PRAGMA wal_checkpoint`): checkpoint database
    /// P1 (every database when P1 is `SQLITE_MAX_DB`) in mode P2 and store
    /// `busy, log, checkpointed` in `r[P3..P3+3]` (`sqlite3Checkpoint`: the
    /// log sizes are the first checkpointed database's). A database not in
    /// WAL mode reports `0, -1, -1`.
    pub(super) fn op_checkpoint(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        use crate::pager::write::CheckpointMode;
        /// `SQLITE_MAX_DB`.
        const SQLITE_MAX_DB: i32 = 12;
        // `None`: SQLITE_CHECKPOINT_NOOP (no checkpoint: only the log
        // sizes).
        let mode = match op.p2 {
            0 => Some(CheckpointMode::Passive),
            1 => Some(CheckpointMode::Full),
            2 => Some(CheckpointMode::Restart),
            3 => Some(CheckpointMode::Truncate),
            _ => None,
        };
        let mut a_res = [0i64, -1, -1];
        let mut first = true;
        let n_db = 1 + env.aux.len() as i32;
        for i in 0..n_db {
            if (i != op.p1 && op.p1 != SQLITE_MAX_DB) || !env.has_db(i) {
                continue;
            }
            if let PagerRef::Write(w) = env.db_mut(i) {
                // sqlite3PagerCheckpoint: nothing without a WAL.
                let (busy, log, ckpt) = match mode {
                    Some(mode) => w.checkpoint_mode(mode)?,
                    None if !w.wal_mode() => (0, -1, -1),
                    // walCheckpoint skipped: `mxFrame` and `nBackfill` of
                    // the wal-index, which the pager does not expose.
                    None => {
                        return Err(Error::Unsupported(
                            "vm: wal_checkpoint(NOOP) of a WAL database",
                        ));
                    }
                };
                if busy != 0 {
                    a_res[0] = 1;
                }
                if first {
                    a_res[1] = log;
                    a_res[2] = ckpt;
                }
            }
            // (A read-only database is not in WAL mode: the router runs
            // the program on the writers otherwise.)
            first = false;
        }
        for (i, v) in a_res.into_iter().enumerate() {
            self.a_mem[op.p3 as usize + i].set_int(v);
        }
        Ok(())
    }

    /// `case OP_IncrVacuum`: one step of `sqlite3BtreeIncrVacuum` on
    /// database P1 (a free page moved off the end of the file); jump to P2
    /// when there is nothing left to do.
    pub(super) fn op_incr_vacuum(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        // A TEMP database graphitesql has not created yet: a new, empty
        // database (not auto-vacuum), nothing to do.
        if !env.has_db(op.p1) {
            self.pc = op.p2;
            return Ok(());
        }
        // The OP_Transaction (write) before it refused a read-only database.
        let PagerRef::Write(w) = env.db_mut(op.p1) else {
            return Err(crate::vm::codegen::internal_error(
                "OP_IncrVacuum on a read-only database",
            ));
        };
        if w.incremental_vacuum(1)? == 0 {
            self.pc = op.p2;
        }
        Ok(())
    }

    /// `case OP_MaxPgcnt` (`PRAGMA max_page_count`): `r[P2]` = the pager's
    /// `mxPgno`, after setting it to `max(P3, page count)` when `P3 > 0`.
    pub(super) fn op_max_pgcnt(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        if !env.has_db(op.p1) {
            // The TEMP database graphitesql has not created yet (attached
            // databases are always open): a new pager, no page yet. (The
            // limit is not kept for when it is created.)
            let n = if op.p3 > 0 {
                op.p3 as u32
            } else {
                crate::pager::write::MAX_PAGE_COUNT_DEFAULT
            };
            self.a_mem[op.p2 as usize].set_int(i64::from(n));
            return Ok(());
        }
        let src: &dyn PageSource = match env.db(op.p1) {
            PagerRef::Write(w) => &**w,
            PagerRef::Read(r) => *r,
        };
        let mut new_max = 0;
        if op.p3 != 0 {
            new_max = src.page_count().max(op.p3 as u32);
        }
        // A source that never grows keeps the default limit.
        let n = src
            .max_page_count(new_max)
            .unwrap_or(crate::pager::write::MAX_PAGE_COUNT_DEFAULT);
        self.a_mem[op.p2 as usize].set_int(i64::from(n));
        Ok(())
    }
}
