//! The opcodes of `PRAGMA integrity_check` (vdbe.c): `OP_IntegrityCk`,
//! `OP_IFindKey`, and `OP_OpenRead` on the TEMP database.
//!
//! `OP_IntegrityCk` runs graphitesql's port of `sqlite3BtreeIntegrityCheck`
//! (`crate::exec::integrity::PageAccounting`: the `aPgRef` page bitmap,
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
        if op.p5 == 0 {
            let src: &dyn PageSource = match &env.main {
                PagerRef::Read(p) => *p,
                PagerRef::Write(w) => &**w,
            };
            // bPartial: a single-table check (aRoot[0] == 0) skips the
            // freelist and the unused-page sweep.
            let partial = a_root.first() == Some(&0);
            if src.page_count() > 0 {
                let mut acct = crate::exec::integrity::PageAccounting::new(src, mx_err);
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
            // The (empty) TEMP database.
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
        if !matches!(op.p4, P4::Int32(_)) || op.p2 != 1 {
            return Err(Error::Unsupported("vm: TEMP database object"));
        }
        let P4::Int32(n_field) = op.p4 else {
            unreachable!()
        };
        let wp = super::exec::ephemeral_pager()?;
        self.open_ephemeral(op.p1, n_field as u16, None, wp)
    }

    /// `case OP_MaxPgcnt` (`PRAGMA max_page_count`): `r[P2]` = the pager's
    /// `mxPgno`, after setting it to `max(P3, page count)` when `P3 > 0`.
    pub(super) fn op_max_pgcnt(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        if !env.has_db(op.p1) {
            return Err(Error::Unsupported("vm: attached/temp databases"));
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
