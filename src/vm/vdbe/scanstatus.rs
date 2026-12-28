//! `sqlite3_stmt_scanstatus_v2()` (`SQLITE_ENABLE_STMT_SCANSTATUS`): the
//! per-loop counters of a prepared statement.
//!
//! While a statement is compiled with `SQLITE_StmtScanStatus` set
//! (`SQLITE_DBCONFIG_STMT_SCANSTATUS`), the code generator records one
//! [`ScanStatus`] per `OP_Explain` and per WHERE loop (vdbeaux.c's
//! `sqlite3VdbeScanStatus`, `…Range` and `…Counters`), and the program then
//! counts how many times each of its top-level instructions runs
//! (`aOp[].nExec`). [`ScanState`] holds both, ready for the queries of
//! vdbeapi.c's `sqlite3_stmt_scanstatus_v2`.
//!
//! SQLite's `SQLITE_SCANSTAT_NCYCLE` adds up `sqlite3Hwtime()` deltas, a
//! CPU cycle counter this crate cannot read without `unsafe`; its "cycles"
//! are the number of instructions run instead: the same instruction ranges
//! are summed, so the shares and the shape of the report are SQLite's, the
//! magnitudes are an instruction count.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

use super::{P4, SubProgram, VdbeOp};
use crate::vm::opcodes::{OPCODE_PROPERTY, OPFLG_NCYCLE};

/// `struct ScanStatus` (vdbeInt.h): one entry of `Vdbe.aScan[]`.
#[derive(Debug, Clone, Default)]
pub struct ScanStatus {
    /// `aAddrRange[6]`: up to three instruction ranges whose cycles this
    /// entry reports. A negative start means "the instructions with the
    /// `ncycle` property whose P1 is the cursor in the end slot".
    pub a_addr_range: [i32; 6],
    /// `addrExplain`: the `OP_Explain` of the entry.
    pub addr_explain: i32,
    /// `addrLoop`: the instruction whose run count is `NLOOP`.
    pub addr_loop: i32,
    /// `addrVisit`: the instruction whose run count is `NVISIT`.
    pub addr_visit: i32,
    /// `nEst`: the estimated number of output rows (`LogEst`).
    pub n_est: i16,
    /// `zName`: the table or index scanned.
    pub z_name: Option<String>,
}

/// One entry of a finished program's scan status: what
/// `sqlite3_stmt_scanstatus_v2` reads of `aScan[]` and `aOp[]`.
#[derive(Debug, Clone)]
struct Entry {
    explain: Option<String>,
    select_id: i32,
    parent_id: i32,
    addr_loop: i32,
    addr_visit: i32,
    n_est: i16,
    name: Option<String>,
    /// The instructions whose counts make up `NCYCLE`; `None`: -1.
    cycle_ops: Option<Vec<u32>>,
}

/// The scan status of a compiled program: its entries and the run count
/// of each instruction (accumulated over executions until
/// [`reset`](Self::reset), like `aOp[].nExec`): the top-level program's,
/// then those of its trigger sub-programs in EXPLAIN listing order.
#[derive(Debug, Default)]
pub struct ScanState {
    entries: Vec<Entry>,
    n_exec: Vec<Cell<u64>>,
    /// The number of top-level instructions (the head of `n_exec`).
    n_op: usize,
    /// The offset in `n_exec` of each sub-program's instructions, by its
    /// `P4::SubProgram` index (`usize::MAX`: not reachable, not counted).
    sub_base: Vec<usize>,
}

/// One loop of [`ScanState::entries`], with the values of every
/// `SQLITE_SCANSTAT_*` query.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanStatusEntry {
    /// `SQLITE_SCANSTAT_EXPLAIN`: the `EXPLAIN QUERY PLAN` line.
    pub explain: Option<String>,
    /// `SQLITE_SCANSTAT_SELECTID`.
    pub select_id: i32,
    /// `SQLITE_SCANSTAT_PARENTID`.
    pub parent_id: i32,
    /// `SQLITE_SCANSTAT_NLOOP` (-1: not counted).
    pub n_loop: i64,
    /// `SQLITE_SCANSTAT_NVISIT` (-1: not counted).
    pub n_visit: i64,
    /// `SQLITE_SCANSTAT_EST`: the planner's estimate of the rows per loop.
    pub est: f64,
    /// `SQLITE_SCANSTAT_NAME`: the table or index scanned (`None` for the
    /// entries only `SQLITE_SCANSTAT_COMPLEX` reports).
    pub name: Option<String>,
    /// `SQLITE_SCANSTAT_NCYCLE` (-1: not counted). An instruction count
    /// (see the module docs).
    pub n_cycle: i64,
}

impl ScanState {
    /// Resolve the entries of `a_scan` against the finished program
    /// `a_op` (with its sub-programs `a_sub`).
    pub fn build(a_op: &[VdbeOp], a_sub: &[SubProgram], a_scan: &[ScanStatus]) -> ScanState {
        // The sub-programs in the order sqlite3VdbeNextOpcode lists them.
        let mut sub_base = alloc::vec![usize::MAX; a_sub.len()];
        let mut order: Vec<usize> = Vec::new();
        let mut n = a_op.len();
        let mut k = 0;
        loop {
            let ops = if k == 0 {
                a_op
            } else {
                match order.get(k - 1) {
                    Some(&i) => &a_sub[i].a_op[..],
                    None => break,
                }
            };
            for op in ops {
                if let P4::SubProgram(i) = op.p4
                    && sub_base.get(i) == Some(&usize::MAX)
                {
                    sub_base[i] = n;
                    n += a_sub[i].a_op.len();
                    order.push(i);
                }
            }
            k += 1;
        }
        let entries = a_scan
            .iter()
            .map(|s| {
                let explain_op = (s.addr_explain > 0)
                    .then(|| a_op.get(s.addr_explain as usize))
                    .flatten();
                let explain = explain_op.and_then(|op| match &op.p4 {
                    P4::Dynamic(b) => Some(String::from_utf8_lossy(b).into_owned()),
                    _ => None,
                });
                let cycle_ops = (s.a_addr_range[0] != 0).then(|| {
                    let mut v = Vec::new();
                    for pair in s.a_addr_range.chunks(2) {
                        let (i_ins, i_end) = (pair[0], pair[1]);
                        if i_ins == 0 {
                            break;
                        }
                        if i_ins > 0 {
                            v.extend((i_ins..=i_end).map(|a| a as u32));
                        } else {
                            v.extend(
                                a_op.iter()
                                    .enumerate()
                                    .filter(|(_, op)| {
                                        op.p1 == i_end
                                            && OPCODE_PROPERTY
                                                .get(op.opcode as usize)
                                                .is_some_and(|f| f & OPFLG_NCYCLE != 0)
                                    })
                                    .map(|(a, _)| a as u32),
                            );
                        }
                    }
                    v
                });
                Entry {
                    explain,
                    select_id: explain_op.map_or(-1, |op| op.p1),
                    parent_id: explain_op.map_or(-1, |op| op.p2),
                    addr_loop: s.addr_loop,
                    addr_visit: s.addr_visit,
                    n_est: s.n_est,
                    name: s.z_name.clone(),
                    cycle_ops,
                }
            })
            .collect();
        ScanState {
            entries,
            n_exec: (0..n).map(|_| Cell::new(0)).collect(),
            n_op: a_op.len(),
            sub_base,
        }
    }

    /// The offset of the counters of the program running: the top-level
    /// one (`None`) or sub-program `sub` (`None` if it is not counted).
    #[inline]
    pub fn base(&self, sub: Option<usize>) -> Option<usize> {
        match sub {
            None => Some(0),
            Some(i) => self.sub_base.get(i).copied().filter(|&b| b != usize::MAX),
        }
    }

    /// Count one run of instruction `pc` (`pOp->nExec++`), an index into
    /// the counters (`base(…) + address`); an out-of-range one is ignored.
    #[inline]
    pub fn hit(&self, pc: usize) {
        if let Some(c) = self.n_exec.get(pc) {
            c.set(c.get().wrapping_add(1));
        }
    }

    /// Undo a [`hit`](Self::hit) of an instruction that was not run after
    /// all (the interpreter's fast loop handing it to the full one).
    #[inline]
    pub fn unhit(&self, pc: usize) {
        if let Some(c) = self.n_exec.get(pc) {
            c.set(c.get().wrapping_sub(1));
        }
    }

    fn n_exec(&self, addr: i32) -> i64 {
        self.n_exec.get(addr as usize).map_or(0, |c| c.get() as i64)
    }

    /// `sqlite3_stmt_scanstatus_reset`.
    pub fn reset(&self) {
        for c in &self.n_exec {
            c.set(0);
        }
    }

    /// `sqlite3_stmt_scanstatus_v2(p, -1, SQLITE_SCANSTAT_NCYCLE)`: the
    /// cycles of the whole statement.
    pub fn total_cycles(&self) -> i64 {
        self.n_exec[..self.n_op]
            .iter()
            .map(|c| c.get() as i64)
            .sum()
    }

    /// Every entry (`SQLITE_SCANSTAT_COMPLEX`), or only those that name a
    /// table or index (the plain `sqlite3_stmt_scanstatus`).
    pub fn entries(&self, complex: bool) -> Vec<ScanStatusEntry> {
        self.entries
            .iter()
            .filter(|e| complex || e.name.is_some())
            .map(|e| ScanStatusEntry {
                explain: e.explain.clone(),
                select_id: e.select_id,
                parent_id: e.parent_id,
                n_loop: if e.addr_loop > 0 {
                    self.n_exec(e.addr_loop)
                } else {
                    -1
                },
                n_visit: if e.addr_visit > 0 {
                    self.n_exec(e.addr_visit)
                } else {
                    -1
                },
                est: est_of(e.n_est),
                name: e.name.clone(),
                n_cycle: e
                    .cycle_ops
                    .as_ref()
                    .map_or(-1, |ops| ops.iter().map(|&a| self.n_exec(a as i32)).sum()),
            })
            .collect()
    }
}

/// `SQLITE_SCANSTAT_EST` of a `LogEst`.
fn est_of(n_est: i16) -> f64 {
    let mut r = 1.0f64;
    let mut x = n_est;
    while x < 100 {
        x += 10;
        r *= 0.5;
    }
    r * crate::vm::planner::where_::sqlite3_log_est_to_int(x) as f64
}

/// A statement's `sqlite3_stmt_scanstatus_v2()` data: every entry, in
/// `aScan[]` order (`SQLITE_SCANSTAT_COMPLEX`; the plain
/// `sqlite3_stmt_scanstatus` sees only those with a
/// [`name`](ScanStatusEntry::name)), and the cycles of the whole statement
/// (`iScan < 0`), and how many times each top-level instruction ran.
#[derive(Debug, Clone, PartialEq)]
pub struct ScanStatusReport {
    /// The entries.
    pub entries: Vec<ScanStatusEntry>,
    /// `sqlite3_stmt_scanstatus_v2(p, -1, SQLITE_SCANSTAT_NCYCLE, …)`.
    pub total_cycles: i64,
    /// `aOp[i].nExec`: the run count of each instruction in EXPLAIN listing
    /// order — the top-level program's, by address, then those of each
    /// trigger sub-program (the `nexec` column of the `bytecode()` table
    /// and of the shell's `.scanstats vm`). An instruction's cycles are its
    /// run count here (see the module docs).
    pub n_exec: Vec<u64>,
}

impl ScanStatusReport {
    /// A snapshot of `s`.
    pub fn of(s: &ScanState) -> ScanStatusReport {
        ScanStatusReport {
            entries: s.entries(true),
            total_cycles: s.total_cycles(),
            n_exec: s.n_exec.iter().map(Cell::get).collect(),
        }
    }

    /// Entry `i_scan` as `sqlite3_stmt_scanstatus_v2` numbers them: with
    /// `complex`, every entry; otherwise only the named ones.
    pub fn get(&self, i_scan: usize, complex: bool) -> Option<&ScanStatusEntry> {
        if complex {
            self.entries.get(i_scan)
        } else {
            self.entries.iter().filter(|e| e.name.is_some()).nth(i_scan)
        }
    }
}
