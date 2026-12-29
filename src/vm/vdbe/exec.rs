//! The interpreter: `sqlite3VdbeExec` (vdbe.c).
//!
//! One flat `match` on the opcode over a register file `Vec<Mem>`; jumps set
//! `pc = p2` directly (the C code's `pOp = &aOp[p2-1]` followed by the loop
//! increment). Cursors live in `apCsr`-like slots and hold no borrow of the
//! pager: every step receives the pager through [`VdbeEnv`].

use super::cursor::*;
use super::mem::*;
use super::record::*;
use super::{Mem, P4, Vdbe, VdbeOp};
use crate::error::{Error, Result};
use crate::format::header::TextEncoding;
use crate::pager::{PageSource, WritePager};
use crate::value::Value;
use crate::vm::opcodes::*;
use crate::vm::schema::{
    COLFLAG_GENERATED, COLFLAG_VIRTUAL, KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, KeyInfo,
    SQLITE_AFF_MASK, SQLITE_AFF_NUMERIC, SQLITE_AFF_REAL, SQLITE_AFF_TEXT, SQLITE_JUMPIFNULL,
    SQLITE_NULLEQ, Table,
};
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

/// Access to a database file for the duration of one `step` call.
pub enum PagerRef<'a> {
    /// A read-only source (a read-only connection or snapshot).
    Read(&'a dyn PageSource),
    /// The write-side pager (reads see the transaction's own changes).
    Write(&'a mut WritePager),
}

/// The connection state a running program may touch (`sqlite3 *db` + the
/// bound parameters of the statement).
pub struct VdbeEnv<'a> {
    /// The `main` database (`db->aDb[0]`).
    pub main: PagerRef<'a>,
    /// Bound parameter values by variable number - 1 (`Vdbe.aVar`), already
    /// resolved from names by the caller; missing entries read as NULL.
    pub vars: &'a [Value],
    /// `db->lastRowid`, updated by `OP_Insert` with `OPFLAG_LASTROWID`.
    pub last_insert_rowid: &'a Cell<i64>,
    /// Functions area: the connection services SQL functions use
    /// (`random()`, `changes()`, `PRAGMA case_sensitive_like`, …) — the
    /// `sqlite3_context_db_handle` of `OP_Function`. `None` gives the
    /// connection-less defaults.
    pub func_host: Option<&'a dyn crate::vm::vdbe::host::FuncHost>,
    /// (run-time area) Row changes for `db->xUpdateCallback` and incremental
    /// blob expiry, recorded when `Some`: `(SQLITE_INSERT | SQLITE_UPDATE |
    /// SQLITE_DELETE, table, rowid)` from `OP_Insert` / `OP_Delete`.
    pub row_changes: Option<&'a mut Vec<(i32, Rc<Table>, i64)>>,
    /// (schema-shapes area) The other databases, `db->aDb[1..]`: `aux[0]`
    /// is TEMP (`None` until graphitesql creates it), `aux[i - 1]` the
    /// database `i` attached. Empty for a connection with neither.
    pub aux: Vec<Option<PagerRef<'a>>>,
}

impl<'a> VdbeEnv<'a> {
    /// `db->aDb[i_db].pBt`: the database a cursor or opcode addresses
    /// (`main` for `i_db <= 0`: ephemeral cursors have their own pager).
    #[inline]
    pub fn db(&self, i_db: i32) -> &PagerRef<'a> {
        if i_db <= 0 {
            &self.main
        } else {
            match self.aux.get(i_db as usize - 1) {
                Some(Some(p)) => p,
                _ => &self.main,
            }
        }
    }

    /// [`db`](Self::db), mutably.
    #[inline]
    pub fn db_mut(&mut self, i_db: i32) -> &mut PagerRef<'a> {
        if i_db > 0
            && let Some(Some(p)) = self.aux.get_mut(i_db as usize - 1)
        {
            return p;
        }
        &mut self.main
    }

    /// Whether database `i_db` is open (main always is).
    pub fn has_db(&self, i_db: i32) -> bool {
        i_db == 0 || matches!(self.aux.get(i_db as usize - 1), Some(Some(_)))
    }
}

/// `SQLITE_DELETE` (an update-hook operation code).
pub const SQLITE_DELETE: i32 = 9;
/// `SQLITE_INSERT`.
pub const SQLITE_INSERT: i32 = 18;
/// `SQLITE_UPDATE`.
pub const SQLITE_UPDATE: i32 = 23;

/// The `Error::Unsupported` message with which `OP_Function` suspends the
/// program on a call the host makes outside of it (a function registered
/// with a connection argument, during a write): [`VdbeExec::step`] leaves
/// the program on that instruction, and the next step re-executes it.
pub const UDF_SUSPEND: &str = "vm: suspended on a connection function call";

/// Result of one `sqlite3_step` (`SQLITE_ROW` / `SQLITE_DONE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepResult {
    /// A result row is available via [`VdbeExec::result_row`].
    Row,
    /// The program halted successfully.
    Done,
}

// OPFLAG_* (sqliteInt.h).
const OPFLAG_NCHANGE: u16 = 0x01;
const OPFLAG_LASTROWID: u16 = 0x20;
const OPFLAG_ISNOOP: u16 = 0x40;
const OPFLAG_P2ISREG: u16 = 0x10;
const OPFLAG_SEEKEQ: u16 = 0x02;
const OPFLAG_PERMUTE: u16 = 0x01;

/// `MAX_ROWID`.
const MAX_ROWID: i64 = i64::MAX;

/// `CACHE_STALE` counterpart: valid cache counters are always odd.
const CACHE_CTR_START: u32 = 1;

/// A `RowSet` object (rowset.c) held by a register.
#[derive(Default)]
struct RowSet {
    /// Entries not yet merged into a batch-test set or read.
    pending: Vec<i64>,
    /// `pForest`: entries of earlier batches, for `OP_RowSetTest`.
    forest: BTreeSet<i64>,
    /// `iBatch`.
    batch: i32,
    /// Sorted entries being read by `OP_RowSetRead`.
    read: Option<(Vec<i64>, usize)>,
}

/// The run-time state of one execution of a [`Vdbe`] program.
///
/// The registers, the cursor slots and the scalar state are fields of the
/// execution itself (the interpreter loop reaches them directly); the rest
/// lives in a heap-allocated [`ExecState`] (`s`) that a statement keeps from
/// one run to the next (as SQLite keeps a `Vdbe` across `sqlite3_reset`): a
/// run starts from what the previous one left and resets it in place, so
/// starting and finishing a run moves a few words.
pub struct VdbeExec<'v> {
    /// The program.
    pub p: &'v Vdbe,
    /// `aMem[]`.
    pub a_mem: Vec<Mem>,
    /// `pc`.
    pub pc: i32,
    /// `nChange`.
    pub n_change: i64,
    /// Start and length of the current result row in `a_mem`.
    pub result: (usize, usize),
    /// `apCsr[]`.
    pub cursors: Vec<Option<Box<VdbeCursor>>>,
    /// `iCompare`.
    pub i_compare: i32,
    /// `errorAction` (`OE_*`) of the last `OP_Halt` with an error.
    pub error_action: u8,
    /// `rc` of the halting instruction (`SQLITE_OK` = 0 on success).
    pub rc: i32,
    /// True once the program has halted (successfully or not).
    pub halted: bool,
    /// `minWriteFileFormat`.
    pub min_write_file_format: u8,
    /// `nFkConstraint`: immediate foreign-key violations counted by
    /// `OP_FkCounter`.
    pub n_fk_constraint: i64,
    /// The change count saved by the last `OP_ResetCount`
    /// (`sqlite3VdbeSetChanges`), for the caller to publish.
    pub reset_changes: Option<i64>,
    /// `cacheCtr`.
    cache_ctr: u32,
    /// PRNG state for random rowids.
    rng: u64,
    /// The rest of the run-time state (kept between runs).
    pub s: Box<ExecState>,
}

/// The part of a [`VdbeExec`]'s state that is not reached on every
/// instruction, kept (reset) between runs of a statement: see
/// [`VdbeScratch`].
#[derive(Default)]
pub struct ExecState {
    /// `OP_Once` flags by instruction address: an entry equal to
    /// [`once_tag`](Self::once_tag) has fired in this run (SQLite compares
    /// `pOp->p1` with a per-run `aOp[0].p1` the same way), so starting a run
    /// clears them all by moving the tag rather than by writing each.
    once: Vec<u32>,
    /// Runs since the `once` entries were last zeroed; the current run's
    /// tag is one more (see [`once_tag`](Self::once_tag)).
    once_run: u32,
    /// `RowSet` objects by register.
    rowsets: BTreeMap<usize, RowSet>,
    /// Scratch for `OP_MakeRecord`.
    rec_buf: Vec<u8>,
    /// Scratch serial types for `OP_MakeRecord`.
    st_buf: Vec<u32>,
    /// Scratch unpacked record.
    unpacked: Vec<Mem>,
    /// The argument values of `OP_Function`, kept between calls with their
    /// allocations.
    pub(crate) fn_args: Vec<Value>,
    /// Spare allocations for the text and blob values of `fn_args`.
    pub(crate) fn_bufs: Vec<Vec<u8>>,
    /// Scratch space of the built-ins' bodies on the registers
    /// (`exec_native`), kept between calls with its allocation.
    pub(crate) fn_scratch: Vec<u8>,
    /// The JSON functions' parse cache (json.c's `JSON_CACHE_ID`
    /// auxdata).
    pub(crate) json_cache: crate::func::json_blob::JsonCache,
    // --- aggregates area (exec_agg) ---
    /// Aggregate contexts (`MEM_Agg`) by accumulator register.
    pub(crate) agg_ctx: Vec<Option<super::exec_agg::AggCtx>>,
    /// Triggers/FK area: sub-program frames and FK counters (`exec_program`).
    pub prog: program::ProgramState,
    /// DDL area: transaction / schema state (`exec_ddl`).
    pub ddl: super::exec_ddl::DdlExec,
    /// The pre-update hook's calls (`exec_hook`).
    pub hook: super::exec_hook::HookState,
    /// Cursor objects of a previous execution, by slot, for the cursor
    /// opening opcodes to recycle (see [`VdbeScratch`]).
    spare_cursors: Vec<Option<Box<VdbeCursor>>>,
    /// Virtual-table area: the module cursors (`exec_vtab`).
    pub(crate) vtab: super::exec_vtab::VtabCursors,
    /// The register array while the state is parked (between runs).
    parked_mem: Vec<Mem>,
    /// The (emptied) cursor slot array while the state is parked.
    parked_slots: Vec<Option<Box<VdbeCursor>>>,
}

/// The run-time state of a finished execution, kept for the next one:
/// `sqlite3_reset` keeps a statement's register array and cursor memory, so
/// re-running a prepared statement allocates nothing in the steady state.
/// [`VdbeExec::into_scratch`] leaves it reset (registers undefined, cursors
/// released, the per-run state cleared), so that
/// [`VdbeExec::with_scratch`] only has to size it for the program it runs
/// next: nothing in it is specific to one program, but a statement that
/// keeps its own scratch finds it already sized, and its cursor objects (by
/// slot) on the trees they read last time.
#[derive(Default)]
pub struct VdbeScratch(Box<ExecState>);

/// Buffers larger than this are not kept in a [`VdbeScratch`].
const SCRATCH_MAX_BUF: usize = 4096;

/// `p->apCsr[i]`, borrowing only the cursor array.
macro_rules! cur {
    ($cs:expr, $i:expr) => {
        $cs.get_mut($i as usize)
            .and_then(|c| c.as_deref_mut())
            .ok_or_else(|| Error::Error(format!("vm: cursor {} is not open", $i)))?
    };
}

fn corrupt() -> Error {
    Error::Corrupt("database disk image is malformed".into())
}

#[inline]
fn main_pg<'a>(main: &'a PagerRef) -> &'a dyn PageSource {
    match main {
        PagerRef::Read(p) => *p,
        PagerRef::Write(w) => &**w,
    }
}

/// The ephemeral database of a cursor, borrowed for reading.
#[inline(always)]
pub(super) fn eph_ref(eph: &Option<EphDb>) -> Option<core::cell::Ref<'_, EphPager>> {
    eph.as_ref().map(|e| e.borrow())
}

#[inline]
pub(super) fn cur_pg<'a>(
    eph: &'a Option<core::cell::Ref<'_, EphPager>>,
    main: &'a PagerRef,
) -> &'a dyn PageSource {
    match eph {
        Some(w) => &**w,
        None => main_pg(main),
    }
}

/// `let_pg!(pg, c, env)`: `pg`, the pages of cursor `c` (its ephemeral
/// database, else its database in `env`), for the rest of the block.
macro_rules! let_pg {
    ($pg:ident, $c:expr, $env:expr) => {
        let eph_guard = eph_ref(&$c.eph);
        let $pg = cur_pg(&eph_guard, $env.db($c.i_db));
    };
}

/// `with_wp!(c, env, wp => expr)`: `expr` with `wp`, the write pager of
/// cursor `c` (its ephemeral table's [`MemPager`], else its database's
/// write pager: `?` on a read-only database).
macro_rules! with_wp {
    ($c:expr, $env:expr, $wp:ident => $body:expr) => {
        match $c.eph.as_ref() {
            Some(e) => {
                let mut eph_guard = e.borrow_mut();
                let $wp: &mut EphPager = &mut eph_guard;
                $body
            }
            None => {
                let $wp = main_write_pager($env.db_mut($c.i_db))?;
                $body
            }
        }
    };
}

/// The write pager of a database (`?` on a read-only one).
#[inline]
fn main_write_pager<'a>(main: &'a mut PagerRef<'_>) -> Result<&'a mut WritePager> {
    match main {
        PagerRef::Write(w) => Ok(&mut **w),
        PagerRef::Read(_) => Err(Error::Error("attempt to write a readonly database".into())),
    }
}

/// [`shared_kind`]: no other cursor is open on the b-tree.
const SHARED_NONE: u8 = 0;
/// [`shared_kind`]: other cursors may be open on the main-database b-tree.
const SHARED_MAIN: u8 = 1;
/// [`shared_kind`]: the ephemeral table is open on other cursors too.
const SHARED_EPH: u8 = 2;

/// Which cursors a write through `c` must save first (`BTCF_Multiple`):
/// [`SHARED_MAIN`], [`SHARED_EPH`] or [`SHARED_NONE`].
#[inline(always)]
fn shared_kind(c: &VdbeCursor) -> u8 {
    match &c.eph {
        None if c.bt.multiple => SHARED_MAIN,
        Some(e) if Rc::strong_count(e) > 1 => SHARED_EPH,
        _ => SHARED_NONE,
    }
}

/// A fresh private in-memory database for an ephemeral table or index.
pub(super) fn ephemeral_pager() -> Result<EphDb> {
    Ok(Rc::new(core::cell::RefCell::new(EphPager::new())))
}

/// The cursor of `slot`, closed for reuse.
#[inline(never)]
fn close_in_slot(slot: &mut Option<Box<VdbeCursor>>) -> Option<Box<VdbeCursor>> {
    let mut c = slot.take()?;
    c.release();
    Some(c)
}

/// Empty the ephemeral table of cursor `c` (whose private database is
/// `wp`) in place (`sqlite3BtreeClearTable`: its database holds that one
/// b-tree), and reset the cursor as a freshly opened one on it (`nullRow`,
/// no cached row), keeping its allocations.
fn clear_ephemeral_table(c: &mut VdbeCursor, wp: &mut EphPager) -> Result<()> {
    let root = c.bt.root;
    // No snapshot of the root page is left to make its edit copy the page.
    c.bt.clear();
    c.row.page = None;
    wp.truncate(root);
    let flags = if c.key_info.is_some() {
        crate::btree::engine::INDEX_LEAF
    } else {
        crate::btree::engine::TABLE_LEAF
    };
    crate::btree::engine::zero_root(wp, root, flags)?;
    let ki = c.key_info.clone();
    let n_field = c.n_field;
    c.recycle(CURTYPE_BTREE, -1, n_field, root, ki);
    c.is_ephemeral = true;
    Ok(())
}

/// Two distinct registers, mutably.
#[inline]
fn two(a: &mut [Mem], i: usize, j: usize) -> (&mut Mem, &mut Mem) {
    debug_assert!(i != j);
    if i < j {
        let (x, y) = a.split_at_mut(j);
        (&mut x[i], &mut y[0])
    } else {
        let (x, y) = a.split_at_mut(i);
        (&mut y[0], &mut x[j])
    }
}

fn p4_bytes(p4: &P4) -> Option<&[u8]> {
    match p4 {
        P4::Static(s) => Some(s.as_bytes()),
        P4::Dynamic(v) => Some(v),
        _ => None,
    }
}

#[inline]
fn p4_int(p4: &P4) -> i32 {
    match p4 {
        P4::Int32(i) => *i,
        _ => 0,
    }
}

/// `sqlite3VdbeBooleanValue` with an integer `ifNull` (0/1/2).
fn bool_value3(m: &Mem, if_null: i32) -> i32 {
    if m.flags & (MEM_INT | MEM_INTREAL) != 0 {
        return (m.i != 0) as i32;
    }
    if m.flags & MEM_NULL != 0 {
        return if_null;
    }
    (m.real_value() != 0.0) as i32
}

/// `filterHash`.
fn filter_hash(a_mem: &[Mem], op: &VdbeOp) -> u64 {
    let mut h: u64 = 0;
    let start = op.p3 as usize;
    for m in &a_mem[start..start + p4_int(&op.p4).max(0) as usize] {
        if m.flags & (MEM_INT | MEM_INTREAL) != 0 {
            h = h.wrapping_add(m.i as u64);
        } else if m.flags & MEM_REAL != 0 {
            h = h.wrapping_add(m.int_value() as u64);
        } else if m.flags & (MEM_STR | MEM_BLOB) != 0 {
            h = h.wrapping_add(4093 + (m.flags & (MEM_STR | MEM_BLOB)) as u64);
        }
    }
    h
}

/// Out-of-line calls of the opcodes that are rare in a statement's inner
/// loop (DDL, virtual tables, triggers, SQL functions, …): keeping their
/// bodies out of `exec` keeps the interpreter loop small, which leaves the
/// compiler more registers for the hot opcodes.
impl VdbeExec<'_> {
    #[inline(never)]
    fn ool_op_vupdate(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_vupdate(op, env)
    }

    #[inline(never)]
    fn ool_op_vrename(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_vrename(op, env)
    }

    #[inline(never)]
    fn ool_op_vopen(&mut self, op: &VdbeOp) -> Result<()> {
        self.op_vopen(op)
    }

    #[inline(never)]
    fn ool_op_vnext(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        self.op_vnext(op, env)
    }

    #[inline(never)]
    fn ool_op_vfilter(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        self.op_vfilter(op, env)
    }

    #[inline(never)]
    fn ool_op_vdestroy(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_vdestroy(op, env)
    }

    #[inline(never)]
    fn ool_op_vcreate(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_vcreate(op, env)
    }

    #[inline(never)]
    fn ool_op_vcolumn(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_vcolumn(op, env)
    }

    #[inline(never)]
    fn ool_op_vcheck(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_vcheck(op, env)
    }

    #[inline(never)]
    fn ool_op_vbegin(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_vbegin(op, env)
    }

    #[inline(never)]
    fn ool_op_vacuum(&mut self, op: &VdbeOp) -> Result<()> {
        self.op_vacuum(op)
    }

    #[inline(never)]
    fn ool_op_transaction(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_transaction(op, env)
    }

    #[inline(never)]
    fn ool_op_rowid_vtab(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_rowid_vtab(op, env)
    }

    #[inline(never)]
    fn ool_op_rename_func(&mut self, op: &VdbeOp, env: &VdbeEnv) -> Result<()> {
        self.op_rename_func(op, env)
    }

    #[inline(never)]
    fn ool_op_read_cookie_ddl(&mut self, op: &VdbeOp, env: &VdbeEnv) -> Result<()> {
        self.op_read_cookie_ddl(op, env)
    }

    #[inline(never)]
    fn ool_op_program(&mut self, op: &VdbeOp, pc: i32, env: &mut VdbeEnv) -> Result<bool> {
        self.op_program(op, pc, env)
    }

    #[inline(never)]
    fn ool_op_param(&mut self, op: &VdbeOp) -> Result<()> {
        self.op_param(op)
    }

    #[inline(never)]
    fn ool_op_open_dup(&mut self, op: &VdbeOp) -> Result<()> {
        self.op_open_dup(op)
    }

    #[inline(never)]
    fn ool_op_max_pgcnt(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_max_pgcnt(op, env)
    }

    #[inline(never)]
    fn ool_op_journal_mode(&mut self, op: &VdbeOp) -> Result<()> {
        self.op_journal_mode(op)
    }

    #[inline(never)]
    fn ool_op_integrity_ck(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_integrity_ck(op, env)
    }

    #[inline(never)]
    fn ool_op_halt_program(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        self.op_halt_program(op, env)
    }

    #[inline(never)]
    fn ool_op_attach(&mut self, op: &VdbeOp) -> Result<()> {
        self.op_attach(op)
    }

    #[inline(never)]
    fn ool_op_agg_final(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_agg_final(op, env)
    }

    #[inline(never)]
    fn ool_op_function(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        if self.function_fast(op, env) {
            return Ok(());
        }
        self.op_function(op, env)
    }

    /// [`op_function`](Self::op_function), once
    /// [`function_fast`](Self::function_fast) declined the call.
    #[inline(never)]
    fn ool_op_function_general(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        self.op_function(op, env)
    }

    #[inline(never)]
    fn ool_op_stat_func(&mut self, op: &VdbeOp) -> Result<()> {
        self.op_stat_func(op)
    }

    #[inline(never)]
    fn ool_op_open_read_temp(&mut self, op: &VdbeOp) -> Result<()> {
        self.op_open_read_temp(op)
    }
}

/// Whether the function an `OP_Function` calls may be one with its own
/// opcode-level body (ATTACH / DETACH, the ANALYZE statistics functions,
/// the ALTER TABLE rename functions): those are not ordinary built-ins
/// (`SQLITE_FUNC_BUILTIN` unset) or are internal ones. Saves the name
/// comparisons on every call of an ordinary function.
#[inline(always)]
fn special_func(op: &VdbeOp) -> bool {
    use crate::vm::codegen::func::{SQLITE_FUNC_BUILTIN, SQLITE_FUNC_INTERNAL};
    match &op.p4 {
        P4::FuncCtx(d, _) => {
            d.func_flags & SQLITE_FUNC_BUILTIN == 0 || d.func_flags & SQLITE_FUNC_INTERNAL != 0
        }
        _ => true,
    }
}

/// `sqlite3VdbeOneByteSerialTypeLen`: the content size of each serial type
/// that fits in one header byte.
const SMALL_SERIAL_LEN: [u8; 128] = {
    let mut t = [0u8; 128];
    let small = [0u8, 1, 2, 3, 4, 6, 8, 8, 0, 0, 0, 0];
    let mut i = 0;
    while i < 128 {
        t[i] = if i < 12 {
            small[i]
        } else {
            ((i - 12) / 2) as u8
        };
        i += 1;
    }
    t
};

/// The record of a pseudo cursor (`OP_OpenPseudo`): a copy of the bytes of
/// its register (`aRow = pReg->z` in C).
#[inline(never)]
fn load_pseudo_row(c: &mut VdbeCursor, reg: &Mem) {
    c.row.page = None;
    c.row.buf.clear();
    c.row.buf.extend_from_slice(&reg.z);
    if reg.flags & MEM_ZERO != 0 {
        let n = c.row.buf.len() + reg.i.max(0) as usize;
        c.row.buf.resize(n, 0);
    }
    c.payload_size = c.row.buf.len() as u32;
}

/// `sqlite3VdbeFinishMoveto`.
pub(super) fn finish_moveto(c: &mut VdbeCursor, env: &VdbeEnv) -> Result<()> {
    let_pg!(pg, c, env);
    let res = c.bt.table_moveto(pg, c.moveto_target, false)?;
    if res != 0 {
        return Err(corrupt());
    }
    c.deferred_moveto = false;
    c.cache_status = CACHE_STALE;
    Ok(())
}

/// `sqlite3VdbeHandleMovedCursor`.
#[inline(never)]
fn handle_moved(c: &mut VdbeCursor, env: &VdbeEnv) -> Result<()> {
    let_pg!(pg, c, env);
    let different = c.bt.cursor_restore(pg)?;
    c.cache_status = CACHE_STALE;
    if different {
        c.null_row = true;
    }
    Ok(())
}

/// `sqlite3VdbeCursorRestore`.
#[inline(always)]
pub(super) fn cursor_restore(c: &mut VdbeCursor, env: &VdbeEnv) -> Result<()> {
    if c.e_cur_type == CURTYPE_BTREE && c.bt.has_moved() && c.bt.e_state != CURSOR_INVALID {
        handle_moved(c, env)?;
    }
    Ok(())
}

/// The column type of a STRICT table column (`eCType`): 0 ANY, 1 BLOB,
/// 2 INT, 3 INTEGER, 4 REAL, 5 TEXT.
fn strict_ctype(t: Option<&str>) -> u8 {
    match t.map(|s| s.to_ascii_uppercase()) {
        Some(s) if s == "BLOB" => 1,
        Some(s) if s == "INT" => 2,
        Some(s) if s == "INTEGER" => 3,
        Some(s) if s == "REAL" => 4,
        Some(s) if s == "TEXT" => 5,
        _ => 0,
    }
}

/// `vdbeMemTypeName`.
fn mem_type_name(m: &Mem) -> &'static str {
    match m.value_type() {
        1 => "INT",
        2 => "REAL",
        3 => "TEXT",
        4 => "BLOB",
        _ => "NULL",
    }
}

/// `*slot = v` for a slot that normally holds an empty, unallocated
/// vector: no drop glue runs for it then.
#[inline]
fn park<T>(slot: &mut Vec<T>, v: Vec<T>) {
    let old = core::mem::replace(slot, v);
    if old.capacity() == 0 {
        // Owns no allocation and no element.
        core::mem::forget(old);
    }
}

impl ExecState {
    /// The value an `OP_Once` entry holds once it fired in this run (never
    /// 0, which entries start as).
    #[inline(always)]
    pub(crate) fn once_tag(&self) -> u32 {
        self.once_run + 1
    }

    /// The state a fresh execution starts from (`sqlite3VdbeRewind`), for
    /// what the finished run may have left; allocations are kept.
    fn reset(&mut self) {
        // A new tag for the next run; on wrap-around, zero the entries.
        self.once_run += 1;
        if self.once_run == u32::MAX {
            self.once.fill(0);
            self.once_run = 0;
        }
        if !self.rowsets.is_empty() {
            self.rowsets.clear();
        }
        if self.rec_buf.capacity() > SCRATCH_MAX_BUF {
            self.rec_buf = Vec::new();
        }
        self.rec_buf.clear();
        self.st_buf.clear();
        if self.unpacked.len() > 64 {
            self.unpacked = Vec::new();
        }
        self.unpacked.clear();
        if !self.agg_ctx.is_empty() {
            self.agg_ctx.clear();
        }
        self.prog.reset();
        self.ddl.reset();
        self.hook.pre_update = None;
        self.vtab.reset();
        // The JSON cache is the statement run's (an auxdata).
        self.json_cache.clear();
    }
}

impl<'v> VdbeExec<'v> {
    /// `sqlite3VdbeMakeReady` + `sqlite3VdbeRewind`.
    pub fn new(p: &'v Vdbe) -> VdbeExec<'v> {
        Self::with_scratch(p, VdbeScratch::default())
    }

    /// [`new`](Self::new) reusing the allocations of an earlier execution
    /// (see [`VdbeScratch`]).
    pub fn with_scratch(p: &'v Vdbe, scratch: VdbeScratch) -> VdbeExec<'v> {
        let VdbeScratch(mut s) = scratch;
        // The registers kept are undefined already (`into_scratch`).
        let mut a_mem = core::mem::take(&mut s.parked_mem);
        let n_mem = p.n_mem.max(1) as usize;
        if a_mem.len() != n_mem {
            a_mem.resize_with(n_mem, Mem::default);
        }
        let mut cursors = core::mem::take(&mut s.parked_slots);
        let n_cursor = p.n_cursor.max(0) as usize;
        if cursors.len() != n_cursor {
            cursors.resize_with(n_cursor, || None);
        }
        let n_op = p.a_op.len();
        if s.once.len() != n_op {
            s.once.resize(n_op, 0);
        }
        VdbeExec {
            p,
            a_mem,
            pc: 0,
            n_change: 0,
            result: (0, 0),
            cursors,
            i_compare: 0,
            error_action: 0,
            rc: 0,
            halted: false,
            min_write_file_format: 255,
            n_fk_constraint: 0,
            reset_changes: None,
            cache_ctr: CACHE_CTR_START,
            rng: 0x2545_f491_4f6c_dd1d,
            s,
        }
    }

    /// The state to keep for the next execution (`sqlite3_reset`), reset:
    /// `None` when the program stopped inside a trigger sub-program (whose
    /// frame owns the registers then). Cursors are closed first.
    #[inline]
    pub fn into_scratch(mut self) -> Option<VdbeScratch> {
        if self.s.prog.depth() != 0 {
            return None;
        }
        // Reset in place (no move of the whole execution), then move out
        // the three parts kept.
        self.release_for_scratch();
        let VdbeExec {
            a_mem,
            cursors,
            mut s,
            ..
        } = self;
        // The parked arrays were taken by `with_scratch`: nothing to drop.
        park(&mut s.parked_mem, a_mem);
        park(&mut s.parked_slots, cursors);
        Some(VdbeScratch(s))
    }

    /// The reset part of [`into_scratch`](Self::into_scratch):
    /// `releaseMemArray` and `closeAllCursors`, keeping the allocations.
    #[inline(never)]
    fn release_for_scratch(&mut self) {
        // `releaseMemArray`.
        for m in &mut self.a_mem {
            if m.z.capacity() > SCRATCH_MAX_BUF {
                m.z = Vec::new();
            }
            m.reset();
        }
        // `closeAllCursors`: the cursor objects are kept by slot.
        let st = &mut *self.s;
        let cursors = &mut self.cursors;
        if st.spare_cursors.len() < cursors.len() {
            st.spare_cursors.resize_with(cursors.len(), || None);
        }
        for (c, kept) in cursors.iter_mut().zip(st.spare_cursors.iter_mut()) {
            if let Some(mut c) = c.take() {
                c.release();
                *kept = Some(c);
            }
        }
        st.reset();
    }

    /// A cursor object for slot `i`: the one the slot holds (closed, as
    /// `allocateCursor` closes it, when a cursor is opened again in a loop),
    /// else the recycled one of a previous execution when there is one.
    fn spare_cursor(&mut self, i: usize) -> Option<Box<VdbeCursor>> {
        if let Some(slot) = self.cursors.get_mut(i)
            && slot.is_some()
        {
            return close_in_slot(slot);
        }
        self.s.spare_cursors.get_mut(i).and_then(Option::take)
    }

    /// `allocateCursor` of a b-tree cursor (`OP_OpenRead` / `OP_OpenWrite`),
    /// recycling the slot's previous cursor object.
    fn alloc_btree_cursor(
        &mut self,
        i: i32,
        i_db: i32,
        n_field: u16,
        root: u32,
        ki: Option<Rc<KeyInfo>>,
    ) -> &mut VdbeCursor {
        let iu = i as usize;
        match self.spare_cursor(iu) {
            Some(mut b) => {
                b.recycle(CURTYPE_BTREE, i_db, n_field, root, ki);
                if self.cursors.len() <= iu {
                    self.cursors.resize_with(iu + 1, || None);
                }
                self.cursors[iu] = Some(b);
                self.cursors[iu].as_deref_mut().unwrap()
            }
            None => self.alloc_cursor(
                i,
                VdbeCursor::new(CURTYPE_BTREE, i_db, n_field, BtCursor::new(root, ki)),
            ),
        }
    }

    /// The registers of the current result row (`pResultRow`).
    pub fn result_row(&self) -> &[Mem] {
        &self.a_mem[self.result.0..self.result.0 + self.result.1]
    }

    /// `sqlite3VdbeExec`: run until the next result row or halt.
    pub fn step(&mut self, env: &mut VdbeEnv) -> Result<StepResult> {
        if self.halted {
            return Ok(StepResult::Done);
        }
        match self.exec(env) {
            Ok(r) => Ok(r),
            Err(Error::Unsupported(UDF_SUSPEND)) => {
                // Resumed on the same OP_Function (see UDF_SUSPEND).
                self.pc -= 1;
                Err(Error::Unsupported(UDF_SUSPEND))
            }
            Err(e) => {
                self.halted = true;
                if self.rc == 0 {
                    self.rc = e.code();
                }
                if self.vtab_began() {
                    self.vtab_abort(env, &e);
                }
                Err(e)
            }
        }
    }

    pub(super) fn alloc_cursor(&mut self, i: i32, c: VdbeCursor) -> &mut VdbeCursor {
        let i = i as usize;
        if self.cursors.len() <= i {
            self.cursors.resize_with(i + 1, || None);
        }
        let b = match self.spare_cursor(i) {
            Some(mut b) => {
                *b = c;
                b
            }
            None => Box::new(c),
        };
        self.cursors[i] = Some(b);
        self.cursors[i].as_deref_mut().unwrap()
    }

    /// database `i_db` before it is written.
    ///
    /// ([`cur_db`](Self::cur_db) is the database of cursor `i`.)
    /// main database before it is written.
    fn save_all_cursors(
        &mut self,
        env: &VdbeEnv,
        i_db: i32,
        root: u32,
        except: usize,
    ) -> Result<()> {
        // `BTCF_Multiple` unset: no other cursor is on the b-tree.
        if let Some(Some(c)) = self.cursors.get(except)
            && !c.bt.multiple
        {
            return Ok(());
        }
        let pg = main_pg(env.db(i_db));
        for (j, c) in self.cursors.iter_mut().enumerate() {
            if j == except {
                continue;
            }
            if let Some(c) = c.as_deref_mut()
                && c.e_cur_type == CURTYPE_BTREE
                && c.eph.is_none()
                && c.bt.root == root
                && c.i_db.max(0) == i_db
            {
                c.bt.save_position(pg)?;
                // Drop the cached row's page too, so that the write does not
                // have to copy it (the next OP_Column re-seeks anyway).
                c.row.page = None;
                c.cache_status = CACHE_STALE;
            }
        }
        self.save_frame_cursors(pg, i_db, root)
    }

    /// Whether a b-tree cursor other than slot `i` is open on the b-tree
    /// rooted at `root` of database `i_db`, in this frame or a calling one
    /// (marking those `BTCF_Multiple`): what a cursor opening on it in slot
    /// `i` sets its own flag to (`sqlite3BtreeCursor`).
    fn btree_shared(&mut self, i: usize, i_db: i32, root: u32) -> bool {
        let i_db = i_db.max(0);
        let mut found = self.mark_frame_cursors(i_db, root);
        for (j, c) in self.cursors.iter_mut().enumerate() {
            if j != i
                && let Some(c) = c.as_deref_mut()
                && c.e_cur_type == CURTYPE_BTREE
                && c.eph.is_none()
                && c.bt.root == root
                && c.i_db.max(0) == i_db
            {
                c.bt.multiple = true;
                found = true;
            }
        }
        found
    }

    /// The database of b-tree cursor `i` (0 for main and ephemeral cursors).
    #[inline]
    fn cur_db(&self, i: usize) -> i32 {
        self.cursors
            .get(i)
            .and_then(|c| c.as_deref())
            .map_or(0, |c| c.i_db.max(0))
    }

    fn next_random(&mut self) -> i64 {
        let mut x = self.rng;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.rng = x;
        (x >> 1) as i64
    }

    #[inline(never)]
    fn halt_error(&mut self, op: &VdbeOp) -> Error {
        let code = op.p1;
        let msg: String = if op.p3 > 0 && matches!(op.p4, P4::NotUsed) {
            let m = &mut self.a_mem[op.p3 as usize];
            if m.flags & (MEM_STR | MEM_BLOB) == 0 && m.flags & MEM_NULL == 0 {
                m.stringify(false);
            }
            String::from_utf8_lossy(&m.z).into_owned()
        } else if op.p5 != 0 {
            const AZ: [&str; 4] = ["NOT NULL", "UNIQUE", "CHECK", "FOREIGN KEY"];
            let mut s = format!(
                "{} constraint failed",
                AZ.get(op.p5 as usize - 1).copied().unwrap_or("")
            );
            if let Some(b) = p4_bytes(&op.p4) {
                s.push_str(": ");
                s.push_str(&String::from_utf8_lossy(b));
            }
            s
        } else {
            p4_bytes(&op.p4)
                .map(|b| String::from_utf8_lossy(b).into_owned())
                .unwrap_or_default()
        };
        self.rc = code;
        self.error_action = op.p2 as u8;
        self.halted = true;
        if code & 0xff == 19 {
            Error::ConstraintCode(msg, code)
        } else if code == 11 {
            Error::Corrupt(msg)
        } else if code & 0xff == 11 {
            Error::CorruptCode(msg, code)
        } else {
            Error::Error(msg)
        }
    }

    #[allow(clippy::cognitive_complexity)]
    fn exec(&mut self, env: &mut VdbeEnv) -> Result<StepResult> {
        let mut a_op: &'v [VdbeOp] = self.cur_ops();
        loop {
            // The row-loop opcodes run in the inner loop (exec_hot), which
            // returns here for any other opcode.
            let hot = self.exec_hot(a_op, env)?;
            if let Some(r) = hot {
                return Ok(r);
            }
            let pc = self.pc as usize;
            let op = a_op
                .get(pc)
                .ok_or_else(|| Error::Error("vm: program counter out of range".into()))?;
            cov_op!(op.opcode, op.p5, pc);
            if let Some((s, base)) = self.scan_base() {
                s.hit(base + pc);
            }
            self.pc += 1;
            match op.opcode {
                OP_Init => {
                    self.pc = op.p2;
                }
                OP_Goto => {
                    self.pc = op.p2;
                }
                OP_Gosub => {
                    self.a_mem[op.p1 as usize].set_int(pc as i64);
                    self.pc = op.p2;
                }
                OP_Return => {
                    let m = &self.a_mem[op.p1 as usize];
                    if m.flags & MEM_INT != 0 {
                        self.pc = m.i as i32 + 1;
                    }
                }
                OP_InitCoroutine => {
                    self.a_mem[op.p1 as usize].set_int(op.p3 as i64 - 1);
                    if op.p2 != 0 {
                        self.pc = op.p2;
                    }
                }
                OP_EndCoroutine => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    let caller = a_op.get(m.i as usize).ok_or_else(corrupt)?;
                    m.flags = MEM_UNDEFINED;
                    self.pc = caller.p2;
                }
                OP_Yield => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.flags = MEM_INT;
                    let dest = m.i;
                    m.i = pc as i64;
                    self.pc = dest as i32 + 1;
                }
                OP_HaltIfNull => {
                    if self.a_mem[op.p3 as usize].flags & MEM_NULL != 0 {
                        return Err(self.halt_error(op));
                    }
                }
                OP_Halt => {
                    if self.ool_op_halt_program(op, env)? {
                        a_op = self.cur_ops();
                        continue;
                    }
                    if op.p1 != 0 {
                        return Err(self.halt_error(op));
                    }
                    if self.vtab_began() {
                        self.vtab_sync(env)?;
                    }
                    self.halted = true;
                    self.rc = 0;
                    self.error_action = op.p2 as u8;
                    return Ok(StepResult::Done);
                }
                OP_Integer => self.a_mem[op.p2 as usize].set_int(op.p1 as i64),
                OP_Int64 => {
                    let v = ((op.p3 as i64) << 32) | (op.p1 as u32 as i64);
                    self.a_mem[op.p2 as usize].set_int(v);
                }
                OP_Real => {
                    let v = ((op.p3 as u64) << 32) | (op.p1 as u32 as u64);
                    let m = &mut self.a_mem[op.p2 as usize];
                    m.r = f64::from_bits(v);
                    m.flags = MEM_REAL;
                }
                OP_String8 | OP_String => self.op_string(op),
                OP_BeginSubrtn | OP_Null => {
                    let f = if op.p1 != 0 {
                        MEM_NULL | MEM_CLEARED
                    } else {
                        MEM_NULL
                    };
                    let mut i = op.p2;
                    loop {
                        self.a_mem[i as usize].flags = f;
                        i += 1;
                        if i > op.p3 {
                            break;
                        }
                    }
                }
                OP_SoftNull => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.flags = (m.flags & !(MEM_UNDEFINED | MEM_AFFMASK)) | MEM_NULL;
                }
                OP_Blob => {
                    let m = &mut self.a_mem[op.p2 as usize];
                    match p4_bytes(&op.p4) {
                        Some(b) => {
                            let n = (op.p1.max(0) as usize).min(b.len());
                            m.set_blob(&b[..n]);
                        }
                        None => {
                            m.z.clear();
                            m.z.resize(op.p1.max(0) as usize, 0);
                            m.flags = MEM_BLOB;
                        }
                    }
                }
                OP_Variable => self.op_variable(op, env),
                OP_Move => {
                    for k in 0..op.p3.max(1) as usize {
                        let (from, to) = (op.p1 as usize + k, op.p2 as usize + k);
                        let (a, b) = two(&mut self.a_mem, from, to);
                        core::mem::swap(a, b);
                        a.flags = MEM_NULL;
                    }
                }
                OP_Copy => {
                    for k in 0..=op.p3.max(0) as usize {
                        let (from, to) = (op.p1 as usize + k, op.p2 as usize + k);
                        let (a, b) = two(&mut self.a_mem, from, to);
                        b.copy_from(a);
                        if op.p5 & 0x0002 != 0 {
                            b.flags &= !MEM_SUBTYPE;
                        }
                    }
                }
                OP_SCopy => {
                    let (a, b) = two(&mut self.a_mem, op.p1 as usize, op.p2 as usize);
                    b.copy_from(a);
                }
                OP_IntCopy => {
                    let v = self.a_mem[op.p1 as usize].i;
                    self.a_mem[op.p2 as usize].set_int(v);
                }
                OP_FkCheck => {
                    if self.n_fk_constraint > 0 {
                        self.error_action = crate::vm::schema::OE_ABORT;
                        self.rc = 787;
                        return Err(Error::ConstraintCode(
                            "FOREIGN KEY constraint failed".into(),
                            787,
                        ));
                    }
                }
                OP_FkCounter => self.op_fk_counter(op),
                OP_FkIfZero => {
                    if self.op_fk_if_zero(op) {
                        self.pc = op.p2;
                    }
                }
                OP_ResultRow => {
                    self.cache_ctr = (self.cache_ctr + 2) | 1;
                    self.result = (op.p1 as usize, op.p2 as usize);
                    return Ok(StepResult::Row);
                }
                OP_Concat => self.op_concat(op),
                OP_Add | OP_Subtract | OP_Multiply | OP_Divide | OP_Remainder => {
                    self.arith(op);
                }
                OP_CollSeq => {
                    if op.p1 != 0 {
                        self.a_mem[op.p1 as usize].set_int(0);
                    }
                }
                OP_BitAnd | OP_BitOr | OP_ShiftLeft | OP_ShiftRight => {
                    let (m1, m2) = (&self.a_mem[op.p1 as usize], &self.a_mem[op.p2 as usize]);
                    if (m1.flags | m2.flags) & MEM_NULL != 0 {
                        self.a_mem[op.p3 as usize].set_null();
                        continue;
                    }
                    let mut i_a = m2.int_value();
                    let i_b = m1.int_value();
                    if op.opcode == OP_BitAnd {
                        i_a &= i_b;
                    } else if op.opcode == OP_BitOr {
                        i_a |= i_b;
                    } else if i_b != 0 {
                        let mut opc = op.opcode;
                        let mut i_b = i_b;
                        if i_b < 0 {
                            opc = if opc == OP_ShiftLeft {
                                OP_ShiftRight
                            } else {
                                OP_ShiftLeft
                            };
                            i_b = if i_b > -64 { -i_b } else { 64 };
                        }
                        if i_b >= 64 {
                            i_a = if i_a >= 0 || opc == OP_ShiftLeft {
                                0
                            } else {
                                -1
                            };
                        } else {
                            let u = i_a as u64;
                            if opc == OP_ShiftLeft {
                                i_a = (u << i_b) as i64;
                            } else {
                                let mut u = u >> i_b;
                                if i_a < 0 {
                                    u |= (0xffff_ffff_ffff_ffffu64) << (64 - i_b);
                                }
                                i_a = u as i64;
                            }
                        }
                    }
                    self.a_mem[op.p3 as usize].set_int(i_a);
                }
                OP_AddImm => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.integerify();
                    m.i = m.i.wrapping_add(op.p2 as i64);
                }
                OP_MustBeInt => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.flags & MEM_INT == 0 {
                        if m.flags & MEM_REAL != 0 {
                            // 3.55: an integral real (including -0.0) is
                            // taken as is, without the -0.0 guard of
                            // sqlite3VdbeIntegerAffinity.
                            let r = m.r;
                            if (-9223372036854775808.0..9223372036854775808.0).contains(&r)
                                && sqlite3_real_to_i64(r) as f64 == r
                            {
                                m.i = sqlite3_real_to_i64(r);
                                mem_set_type_flag(m, MEM_INT);
                            }
                        } else {
                            m.apply_affinity(SQLITE_AFF_NUMERIC);
                        }
                        if m.flags & MEM_INT == 0 {
                            if op.p2 == 0 {
                                return Err(Error::Error("datatype mismatch".into()));
                            }
                            self.pc = op.p2;
                            continue;
                        }
                    }
                    mem_set_type_flag(m, MEM_INT);
                }
                OP_RealAffinity => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.flags & (MEM_INT | MEM_INTREAL) != 0 {
                        m.realify();
                    }
                }
                OP_Cast => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.expand_blob();
                    m.cast_enc(op.p2 as u8, self.p.enc);
                }
                OP_Eq | OP_Ne | OP_Lt | OP_Le | OP_Gt | OP_Ge => {
                    if self.compare_op(op) {
                        self.pc = op.p2;
                    }
                }
                OP_ElseEq => {
                    if self.i_compare == 0 {
                        self.pc = op.p2;
                    }
                }
                OP_Permutation => {}
                OP_Compare => self.op_compare(op, pc.checked_sub(1).map(|i| &a_op[i]))?,
                OP_Jump => {
                    self.pc = if self.i_compare < 0 {
                        op.p1
                    } else if self.i_compare == 0 {
                        op.p2
                    } else {
                        op.p3
                    };
                }
                OP_And | OP_Or => {
                    const AND: [u8; 9] = [0, 0, 0, 0, 1, 2, 0, 2, 2];
                    const OR: [u8; 9] = [0, 1, 2, 1, 1, 1, 2, 1, 2];
                    let v1 = bool_value3(&self.a_mem[op.p1 as usize], 2);
                    let v2 = bool_value3(&self.a_mem[op.p2 as usize], 2);
                    let k = (v1 * 3 + v2) as usize;
                    let v = if op.opcode == OP_And { AND[k] } else { OR[k] };
                    let out = &mut self.a_mem[op.p3 as usize];
                    if v == 2 {
                        mem_set_type_flag(out, MEM_NULL);
                    } else {
                        out.i = v as i64;
                        mem_set_type_flag(out, MEM_INT);
                    }
                }
                OP_IsTrue => {
                    let v = self.a_mem[op.p1 as usize].boolean_value(op.p3 != 0) as i64
                        ^ p4_int(&op.p4) as i64;
                    self.a_mem[op.p2 as usize].set_int(v);
                }
                OP_Not => {
                    let m = &self.a_mem[op.p1 as usize];
                    if m.flags & MEM_NULL == 0 {
                        let v = !m.boolean_value(false) as i64;
                        self.a_mem[op.p2 as usize].set_int(v);
                    } else {
                        self.a_mem[op.p2 as usize].set_null();
                    }
                }
                OP_BitNot => {
                    let m = &self.a_mem[op.p1 as usize];
                    if m.flags & MEM_NULL == 0 {
                        let v = !m.int_value();
                        self.a_mem[op.p2 as usize].set_int(v);
                    } else {
                        self.a_mem[op.p2 as usize].set_null();
                    }
                }
                OP_Once => {
                    let tag = self.s.once_tag();
                    if self.s.once[pc] == tag {
                        self.pc = op.p2;
                    } else {
                        self.s.once[pc] = tag;
                    }
                }
                OP_If => {
                    if self.a_mem[op.p1 as usize].boolean_value(op.p3 != 0) {
                        self.pc = op.p2;
                    }
                }
                OP_IfNot => {
                    if !self.a_mem[op.p1 as usize].boolean_value(op.p3 == 0) {
                        self.pc = op.p2;
                    }
                }
                OP_IsNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL != 0 {
                        self.pc = op.p2;
                    }
                }
                OP_NotNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL == 0 {
                        self.pc = op.p2;
                    }
                }
                OP_ZeroOrNull => {
                    if self.a_mem[op.p1 as usize].flags & MEM_NULL != 0
                        || self.a_mem[op.p3 as usize].flags & MEM_NULL != 0
                    {
                        self.a_mem[op.p2 as usize].set_null();
                    } else {
                        self.a_mem[op.p2 as usize].set_int(0);
                    }
                }
                OP_IsType => {
                    if self.op_is_type(op)? {
                        self.pc = op.p2;
                    }
                }
                OP_IfNullRow => {
                    let null_row = self
                        .cursors
                        .get(op.p1 as usize)
                        .and_then(|c| c.as_deref())
                        .is_some_and(|c| c.null_row);
                    if null_row {
                        self.a_mem[op.p3 as usize].set_null();
                        self.pc = op.p2;
                    }
                }
                OP_Column => self.op_column(op, env)?,
                OP_TypeCheck => self.op_type_check(op)?,
                OP_Affinity => self.op_affinity(op),
                OP_MakeRecord => self.op_make_record(op),
                OP_Count => {
                    let c = cur!(self.cursors, op.p1);
                    let_pg!(pg, c, env);
                    let n = c.bt.count(pg)?;
                    c.cache_status = CACHE_STALE;
                    self.a_mem[op.p2 as usize].set_int(n);
                }
                OP_Transaction => self.ool_op_transaction(op, env)?,
                OP_ReadCookie if op.p3 == 0 || op.p3 == 15 => {
                    self.ool_op_read_cookie_ddl(op, env)?
                }
                // A TEMP database graphitesql has not created yet is empty:
                // every header field reads 0.
                OP_ReadCookie if op.p1 == 1 && !env.has_db(1) => {
                    self.a_mem[op.p2 as usize].set_int(0);
                }
                OP_ReadCookie => {
                    if !env.has_db(op.p1) {
                        return Err(Error::Unsupported("vm: attached/temp databases"));
                    }
                    let h = main_pg(env.db(op.p1)).header();
                    let v = match op.p3 {
                        1 => h.schema_cookie,
                        2 => h.schema_format,
                        3 => h.default_cache_size,
                        4 => h.largest_root_page,
                        5 => match h.text_encoding {
                            TextEncoding::Utf8 => 1,
                            TextEncoding::Utf16Le => 2,
                            TextEncoding::Utf16Be => 3,
                        },
                        6 => h.user_version,
                        7 => h.incremental_vacuum,
                        8 => h.application_id,
                        _ => 0,
                    };
                    self.a_mem[op.p2 as usize].set_int(v as i32 as i64);
                }
                OP_SetCookie => {
                    if !env.has_db(op.p1) {
                        return Err(Error::Unsupported("vm: attached/temp databases"));
                    }
                    let PagerRef::Write(wp) = env.db_mut(op.p1) else {
                        return Err(Error::Error("attempt to write a readonly database".into()));
                    };
                    let h = wp.header_mut();
                    let v = op.p3 as u32;
                    match op.p2 {
                        1 => h.schema_cookie = v,
                        2 => h.schema_format = v,
                        3 => h.default_cache_size = v,
                        4 => h.largest_root_page = v,
                        // `BTREE_TEXT_ENCODING`, stamped together with the
                        // file format when a schema-less file gets its first
                        // table.
                        5 => {
                            h.text_encoding = match v {
                                2 => TextEncoding::Utf16Le,
                                3 => TextEncoding::Utf16Be,
                                _ => TextEncoding::Utf8,
                            }
                        }
                        6 => h.user_version = v,
                        7 => h.incremental_vacuum = v,
                        8 => h.application_id = v,
                        // The code generator writes only these fields.
                        _ => return Err(crate::vm::codegen::internal_error("SetCookie field")),
                    }
                }
                // A TEMP database graphitesql has not created yet is empty.
                OP_OpenRead if op.p3 == 1 && !env.has_db(1) => self.ool_op_open_read_temp(op)?,
                // ALTER TABLE's rewrite of the (empty) TEMP schema table.
                OP_OpenWrite if op.p3 == 1 && op.p2 == 1 && !env.has_db(1) => {
                    self.ool_op_open_read_temp(op)?
                }
                OP_ReopenIdx | OP_OpenRead | OP_OpenWrite => {
                    if op.opcode == OP_ReopenIdx
                        && let Some(Some(c)) = self.cursors.get_mut(op.p1 as usize)
                        && c.bt.root == op.p2 as u32
                    {
                        c.bt.clear();
                        c.null_row = true;
                        c.cache_status = CACHE_STALE;
                        c.seek_eq = op.p5 & OPFLAG_SEEKEQ != 0;
                        continue;
                    }
                    self.op_open_btree(op, env)?;
                }
                OP_OpenEphemeral | OP_OpenAutoindex => {
                    if op.p3 > 0 {
                        let m = &mut self.a_mem[op.p3 as usize];
                        m.z.clear();
                    }
                    let ki = match &op.p4 {
                        P4::KeyInfo(k) => Some(k.clone()),
                        _ => None,
                    };
                    // An ephemeral table already open on the cursor (and
                    // not shared through OP_OpenDup) is emptied rather than
                    // created again.
                    if !self.reuse_ephemeral(op.p1, op.p2 as u16, ki.is_some())? {
                        let wp = ephemeral_pager()?;
                        self.open_ephemeral(op.p1, op.p2 as u16, ki, wp)?;
                    }
                    let c = cur!(self.cursors, op.p1);
                    if op.opcode == OP_OpenAutoindex {
                        c.seek_eq = true;
                    }
                }
                OP_SorterOpen => {
                    let ki = match &op.p4 {
                        P4::KeyInfo(k) => k.clone(),
                        _ => return Err(corrupt()),
                    };
                    let sorter = Sorter::new(&ki);
                    let mut c = VdbeCursor::new(
                        CURTYPE_SORTER,
                        -1,
                        op.p2 as u16,
                        BtCursor::new(0, Some(ki)),
                    );
                    c.sorter = Some(sorter);
                    self.alloc_cursor(op.p1, c);
                }
                OP_SequenceTest => {
                    let c = cur!(self.cursors, op.p1);
                    c.seq_count += 1;
                    if c.seq_count == 1 {
                        self.pc = op.p2;
                    }
                }
                OP_OpenPseudo => {
                    let mut c =
                        VdbeCursor::new(CURTYPE_PSEUDO, -1, op.p3 as u16, BtCursor::new(0, None));
                    c.null_row = true;
                    c.seek_result = op.p2;
                    c.is_table = true;
                    self.alloc_cursor(op.p1, c);
                }
                OP_Close => self.op_close(op),
                OP_ColumnsUsed | OP_SeekScan | OP_CursorHint | OP_Noop | OP_Explain
                | OP_Abortable | OP_ReleaseReg | OP_Trace | OP_DbLock | OP_NoWriter | OP_Expire => {
                }
                // sqlite3BtreeCursorPin / sqlite3BtreeCursorUnpin.
                OP_CursorLock | OP_CursorUnlock => {
                    if let Some(Some(c)) = self.cursors.get_mut(op.p1 as usize) {
                        c.bt.pinned = op.opcode == OP_CursorLock;
                    }
                }
                OP_TableLock => super::exec_lock::op_table_lock(op, env)?,
                OP_SeekLT | OP_SeekLE | OP_SeekGE | OP_SeekGT => {
                    if self.op_seek(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_SeekHit => {
                    let c = cur!(self.cursors, op.p1);
                    if (c.seek_hit as i32) < op.p2 {
                        c.seek_hit = op.p2 as u16;
                    } else if (c.seek_hit as i32) > op.p3 {
                        c.seek_hit = op.p3 as u16;
                    }
                }
                OP_IfNoHope | OP_NoConflict | OP_NotFound | OP_Found => {
                    if op.opcode == OP_IfNoHope
                        && cur!(self.cursors, op.p1).seek_hit as i32 >= p4_int(&op.p4)
                    {
                        continue;
                    }
                    if self.op_found(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_SeekRowid | OP_NotExists => {
                    if self.op_seek_rowid(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_Sequence => {
                    let c = cur!(self.cursors, op.p1);
                    let v = c.seq_count;
                    c.seq_count += 1;
                    self.a_mem[op.p2 as usize].set_int(v);
                }
                OP_NewRowid => self.op_new_rowid(op, env)?,
                OP_Insert => self.op_insert(op, env)?,
                OP_Delete => self.op_delete(op, env)?,
                OP_ResetCount => {
                    self.reset_count_program();
                    self.reset_changes = Some(self.n_change);
                    self.n_change = 0;
                }
                OP_SorterCompare => {
                    let c = cur!(self.cursors, op.p1);
                    let s = c.sorter.as_ref().ok_or_else(corrupt)?;
                    let ki = c.key_info.clone().ok_or_else(corrupt)?;
                    let cur = s.get(s.pos).ok_or_else(corrupt)?;
                    let n_key = p4_int(&op.p4).max(0) as usize;
                    record_unpack(&ki, cur, &mut self.s.unpacked);
                    let res = if self.s.unpacked[..n_key.min(self.s.unpacked.len())]
                        .iter()
                        .any(|m| m.flags & MEM_NULL != 0)
                    {
                        -1
                    } else {
                        let n = n_key.min(self.s.unpacked.len()) as u16;
                        let mut r = UnpackedRecord::new(&ki, &self.s.unpacked, n, 0);
                        let v = &mut self.a_mem[op.p3 as usize];
                        v.expand_blob();
                        sqlite3_vdbe_record_compare(&v.z, &mut r)
                    };
                    if res != 0 {
                        self.pc = op.p2;
                    }
                }
                OP_SorterData => self.op_sorter_data(op)?,
                OP_RowData => self.op_row_data(op, env)?,
                OP_Rowid if self.is_vtab_cursor(op.p1) => self.ool_op_rowid_vtab(op, env)?,
                OP_Rowid => self.op_rowid(op, env)?,
                OP_NullRow => self.op_null_row(op)?,
                OP_SeekEnd | OP_Last => {
                    if self.op_last(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_IfSizeBetween => {
                    let c = cur!(self.cursors, op.p1);
                    let_pg!(pg, c, env);
                    let n = c.bt.count(pg)?;
                    let sz: i64 = if n == 0 { -1 } else { log_est(n as u64) as i64 };
                    if sz >= op.p3 as i64 && sz <= p4_int(&op.p4) as i64 {
                        self.pc = op.p2;
                    }
                }
                OP_SorterSort | OP_Sort | OP_Rewind => {
                    if self.op_rewind(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_IfEmpty => {
                    let c = cur!(self.cursors, op.p1);
                    let_pg!(pg, c, env);
                    let nonempty = c.bt.move_to_root(pg)?;
                    if !nonempty {
                        self.pc = op.p2;
                    }
                }
                OP_SorterNext | OP_Next | OP_Prev => {
                    if self.op_next(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_SorterInsert => self.op_sorter_insert(op)?,
                OP_IdxInsert => self.op_idx_insert(op, env)?,
                OP_IdxDelete => self.op_idx_delete(op, env)?,
                OP_DeferredSeek | OP_IdxRowid => self.op_idx_rowid(op, env)?,
                OP_FinishSeek => self.op_finish_seek(op, env)?,
                OP_IdxLE | OP_IdxGT | OP_IdxLT | OP_IdxGE => {
                    if self.op_idx_compare(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_Destroy => {
                    if !env.has_db(op.p3) {
                        return Err(Error::Unsupported("vm: attached/temp databases"));
                    }
                    let PagerRef::Write(wp) = env.db_mut(op.p3) else {
                        return Err(Error::Error("attempt to write a readonly database".into()));
                    };
                    let moved = if wp.header().largest_root_page != 0 {
                        super::exec_ddl::btree_drop_table_autovacuum(wp, op.p1 as u32)?
                    } else {
                        crate::btree::index_writer::free_tree(wp, op.p1 as u32)?;
                        0
                    };
                    self.a_mem[op.p2 as usize].set_int(moved);
                }
                OP_Clear => {
                    if !env.has_db(op.p2) {
                        return Err(Error::Unsupported("vm: attached/temp databases"));
                    }
                    let root = op.p1 as u32;
                    self.save_all_cursors(env, op.p2, root, usize::MAX)?;
                    let n = self.clear_root(env.db_mut(op.p2), root, op.p3 != 0)?;
                    if op.p3 != 0 {
                        self.n_change += n;
                        if op.p3 > 0 {
                            let m = &mut self.a_mem[op.p3 as usize];
                            m.i = m.i.wrapping_add(n);
                        }
                    }
                }
                OP_ResetSorter => {
                    let c = cur!(self.cursors, op.p1);
                    if c.e_cur_type == CURTYPE_SORTER {
                        if let Some(s) = c.sorter.as_mut() {
                            s.clear();
                        }
                    } else {
                        // sqlite3BtreeClearTable: the cursor (and its
                        // OP_Sequence counter) survives.
                        let c = cur!(self.cursors, op.p1);
                        let seq_count = c.seq_count;
                        if c.eph.is_some() {
                            if c.eph_shared() {
                                // The other cursors on the table start over.
                                self.save_dup_cursors(op.p1 as usize, true)?;
                            }
                            let c = cur!(self.cursors, op.p1);
                            let eph = c.eph.take().expect("ephemeral database");
                            let r = clear_ephemeral_table(c, &mut eph.borrow_mut());
                            c.eph = Some(eph);
                            r?;
                        } else {
                            let ki = c.key_info.clone();
                            let n_field = c.n_field;
                            let wp = ephemeral_pager()?;
                            self.open_ephemeral(op.p1, n_field, ki, wp)?;
                        }
                        cur!(self.cursors, op.p1).seq_count = seq_count;
                    }
                }
                OP_CreateBtree => {
                    if !env.has_db(op.p1) {
                        return Err(Error::Unsupported("vm: attached/temp databases"));
                    }
                    let PagerRef::Write(wp) = env.db_mut(op.p1) else {
                        return Err(Error::Error("attempt to write a readonly database".into()));
                    };
                    let root = if op.p3 & 1 != 0 {
                        crate::btree::create_table_root(wp)?
                    } else {
                        crate::btree::index_writer::create_index_root(wp)?
                    };
                    self.a_mem[op.p2 as usize].set_int(root as i64);
                }
                OP_RowSetAdd => {
                    let v = self.a_mem[op.p2 as usize].i;
                    self.rowset(op.p1 as usize).pending.push(v);
                }
                OP_RowSetRead => {
                    let r = op.p1 as usize;
                    let val = if self.a_mem[r].flags & MEM_BLOB != 0 {
                        self.s.rowsets.get_mut(&r).and_then(|rs| {
                            if rs.read.is_none() {
                                let mut v = core::mem::take(&mut rs.pending);
                                v.extend(rs.forest.iter().copied());
                                v.sort_unstable();
                                v.dedup();
                                rs.forest.clear();
                                rs.read = Some((v, 0));
                            }
                            let (v, i) = rs.read.as_mut().unwrap();
                            let out = v.get(*i).copied();
                            *i += 1;
                            out
                        })
                    } else {
                        None
                    };
                    match val {
                        Some(v) => self.a_mem[op.p3 as usize].set_int(v),
                        None => {
                            self.s.rowsets.remove(&r);
                            self.a_mem[r].set_null();
                            self.pc = op.p2;
                        }
                    }
                }
                OP_RowSetTest => {
                    let i_set = p4_int(&op.p4);
                    let v = self.a_mem[op.p3 as usize].i;
                    let rs = self.rowset(op.p1 as usize);
                    if i_set != 0 {
                        if i_set != rs.batch {
                            for x in rs.pending.drain(..) {
                                rs.forest.insert(x);
                            }
                            rs.batch = i_set;
                        }
                        if rs.forest.contains(&v) {
                            self.pc = op.p2;
                            continue;
                        }
                    }
                    if i_set >= 0 {
                        rs.pending.push(v);
                    }
                }
                OP_IfPos => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i > 0 {
                        m.i -= op.p3 as i64;
                        self.pc = op.p2;
                    }
                }
                OP_OffsetLimit => {
                    let x = self.a_mem[op.p1 as usize].i;
                    let y = self.a_mem[op.p3 as usize].i;
                    let v = if x <= 0 {
                        -1
                    } else {
                        x.checked_add(y.max(0)).unwrap_or(-1)
                    };
                    self.a_mem[op.p2 as usize].set_int(v);
                }
                OP_IfNotZero => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i != 0 {
                        if m.i > 0 {
                            m.i -= 1;
                        }
                        self.pc = op.p2;
                    }
                }
                OP_DecrJumpZero => {
                    let m = &mut self.a_mem[op.p1 as usize];
                    if m.i > i64::MIN {
                        m.i -= 1;
                    }
                    if m.i == 0 {
                        self.pc = op.p2;
                    }
                }
                OP_MemMax => {
                    // Inside a trigger frame, P1 is a register of the root
                    // frame (the AUTOINCREMENT counters of the statement).
                    self.a_mem[op.p2 as usize].integerify();
                    let v = self.a_mem[op.p2 as usize].i;
                    let a = match self.s.prog.root_mem() {
                        Some(m) => &mut m[op.p1 as usize],
                        None => &mut self.a_mem[op.p1 as usize],
                    };
                    a.integerify();
                    if a.i < v {
                        a.i = v;
                    }
                }
                OP_Pagecount => {
                    // A TEMP database not open yet, and a file no write
                    // transaction has initialized, have no pages.
                    let n = if !env.has_db(op.p1) {
                        0
                    } else {
                        let pg = main_pg(env.db(op.p1));
                        if pg.is_unwritten() {
                            0
                        } else {
                            pg.page_count()
                        }
                    };
                    self.a_mem[op.p2 as usize].set_int(n as i64);
                }
                OP_ClrSubtype => {
                    self.a_mem[op.p1 as usize].flags &= !MEM_SUBTYPE;
                }
                OP_GetSubtype => {
                    let m = &self.a_mem[op.p1 as usize];
                    let v = (m.flags & MEM_SUBTYPE != 0).then_some(m.e_subtype as i64);
                    match v {
                        Some(v) => self.a_mem[op.p2 as usize].set_int(v),
                        None => self.a_mem[op.p2 as usize].set_null(),
                    }
                }
                OP_SetSubtype => {
                    let m = &self.a_mem[op.p1 as usize];
                    let v = (m.flags & MEM_NULL == 0).then(|| m.int_value());
                    let out = &mut self.a_mem[op.p2 as usize];
                    match v {
                        Some(v) => {
                            out.e_subtype = (v & 0xff) as u8;
                            out.flags |= MEM_SUBTYPE;
                        }
                        None => out.flags &= !MEM_SUBTYPE,
                    }
                }
                OP_Filter | OP_FilterAdd => {
                    let h = filter_hash(&self.a_mem, op);
                    let m = &mut self.a_mem[op.p1 as usize];
                    m.expand_blob();
                    let n = m.z.len() as u64 * 8;
                    if n == 0 {
                        continue;
                    }
                    let h = h % n;
                    let (byte, bit) = ((h / 8) as usize, 1u8 << (h & 7));
                    if op.opcode == OP_FilterAdd {
                        m.z[byte] |= bit;
                    } else if m.z[byte] & bit == 0 {
                        self.pc = op.p2;
                    }
                }
                OP_Stale => {
                    cur!(self.cursors, op.p1).cache_status = CACHE_STALE;
                }
                OP_Offset => {
                    // sqlite_offset(X): the file offset of the row's payload.
                    let c = cur!(self.cursors, op.p1);
                    let mut v = None;
                    if c.e_cur_type == CURTYPE_BTREE {
                        if c.deferred_moveto {
                            finish_moveto(c, env)?;
                        }
                        if !c.bt.eof() {
                            let (pg, pl) = c.bt.payload_info(c.bt.usable())?;
                            let size = pg.data().len() as i64;
                            v = Some((i64::from(pg.number()) - 1) * size + pl.local_offset as i64);
                        }
                    }
                    match v {
                        Some(v) => self.a_mem[op.p3 as usize].set_int(v),
                        None => self.a_mem[op.p3 as usize].set_null(),
                    }
                }
                OP_Function if special_func(op) && super::exec_ddl::is_attach_call(op) => {
                    self.ool_op_attach(op)?
                }
                OP_Function if special_func(op) && super::exec_analyze::is_stat_call(op) => {
                    self.ool_op_stat_func(op)?
                }
                OP_Function
                    if special_func(op)
                        && matches!(&op.p4, P4::FuncCtx(d, _) if crate::vm::rename::is_rename_func(&d.name)) =>
                {
                    self.ool_op_rename_func(op, env)?
                }
                // The statistics are reloaded by the caller after ANALYZE.
                OP_LoadAnalysis => {}
                OP_Function | OP_PureFunc => {
                    self.ool_op_function(op, env)?;
                    if self.p.enc > SQLITE_UTF8 {
                        // sqlite3VdbeChangeEncoding(pOut, encoding).
                        self.a_mem[op.p3 as usize].text_round_trip(self.p.enc);
                    }
                }
                OP_AggStep | OP_AggStep1 | OP_AggInverse => self.op_agg_step(op, env)?,
                OP_AggValue | OP_AggFinal => self.ool_op_agg_final(op, env)?,
                OP_OpenDup => self.ool_op_open_dup(op)?,
                // Only the VACUUM transfer without the pre-update hook codes
                // OP_RowCell; this build has the hook (OP_RowData instead).
                OP_RowCell => return Err(crate::vm::codegen::internal_error("opcode RowCell")),
                OP_IFindKey => self.op_ifind_key(op),
                OP_IntegrityCk => self.ool_op_integrity_ck(op, env)?,
                OP_VOpen => self.ool_op_vopen(op)?,
                OP_VFilter => {
                    if self.ool_op_vfilter(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_VColumn => self.ool_op_vcolumn(op, env)?,
                OP_VBegin => self.ool_op_vbegin(op, env)?,
                OP_VCreate => self.ool_op_vcreate(op, env)?,
                OP_VDestroy => self.ool_op_vdestroy(op, env)?,
                OP_VUpdate => self.ool_op_vupdate(op, env)?,
                OP_VRename => self.ool_op_vrename(op, env)?,
                OP_VCheck => self.ool_op_vcheck(op, env)?,
                OP_VNext => {
                    if self.ool_op_vnext(op, env)? {
                        self.pc = op.p2;
                    }
                }
                OP_Program => {
                    if self.ool_op_program(op, pc as i32, env)? {
                        a_op = self.cur_ops();
                    }
                }
                OP_Param => self.ool_op_param(op)?,
                OP_AutoCommit => return self.op_auto_commit(op),
                OP_Savepoint => self.op_savepoint(op),
                OP_Vacuum => self.ool_op_vacuum(op)?,
                OP_JournalMode => self.ool_op_journal_mode(op)?,
                OP_Checkpoint => self.op_checkpoint(op, env)?,
                OP_IncrVacuum => self.op_incr_vacuum(op, env)?,
                OP_SqlExec => self.op_sql_exec(op)?,
                OP_MaxPgcnt => self.ool_op_max_pgcnt(op, env)?,
                OP_ParseSchema | OP_DropTable | OP_DropIndex | OP_DropTrigger => {
                    self.op_schema_changed()
                }
                _ => {
                    // Every opcode the code generator emits is implemented.
                    return Err(crate::vm::codegen::internal_error("opcode not implemented"));
                }
            }
        }
    }

    /// `OP_Variable`.
    #[inline(never)]
    /// `OP_Concat` of `r[p2] || r[p1]` with a blob operand in a UTF-16
    /// database: C joins the operands' bytes — a text's in the database
    /// encoding, a blob's as they are — so the blob is read as UTF-16 (an
    /// odd byte at the end is dropped). `buf` gets the UTF-8 result.
    #[cold]
    fn concat_utf16(&self, p1: usize, p2: usize, buf: &mut Vec<u8>) {
        let enc = self.p.enc;
        let mut z = Vec::new();
        for r in [p2, p1] {
            let m = &self.a_mem[r];
            if m.flags & MEM_BLOB != 0 {
                z.extend_from_slice(&m.z);
            } else {
                super::mem::sqlite3_vdbe_mem_translate(&m.z, SQLITE_UTF8, enc, &mut z);
            }
        }
        z.truncate(z.len() & !1);
        super::mem::sqlite3_vdbe_mem_translate(&z, enc, SQLITE_UTF8, buf);
    }

    pub(super) fn op_variable(&mut self, op: &VdbeOp, env: &mut VdbeEnv) {
        let v = env.vars.get(op.p1 as usize - 1).unwrap_or(&Value::Null);
        let m = &mut self.a_mem[op.p2 as usize];
        m.set_value(v);
        m.flags |= MEM_FROMBIND;
        // A parameter bound to an array (carray): the pointer.
        if matches!(v, Value::Null)
            && let Some(h) = env.func_host
            && h.vm_pointer_param(op.p1)
        {
            crate::vtab::vm_carray::mark_pointer(m, op.p1);
        }
    }

    #[inline(never)]
    fn rowset(&mut self, reg: usize) -> &mut RowSet {
        let m = &mut self.a_mem[reg];
        if m.flags & MEM_BLOB == 0 {
            m.z.clear();
            m.flags = MEM_BLOB;
            self.s.rowsets.insert(reg, RowSet::default());
        }
        self.s.rowsets.entry(reg).or_default()
    }

    #[inline(never)]
    pub(super) fn open_ephemeral(
        &mut self,
        i: i32,
        n_field: u16,
        ki: Option<Rc<KeyInfo>>,
        wp: EphDb,
    ) -> Result<()> {
        let root = if ki.is_some() {
            crate::btree::index_writer::create_index_root_on(&mut *wp.borrow_mut())?
        } else {
            1
        };
        let mut c = VdbeCursor::new(CURTYPE_BTREE, -1, n_field, BtCursor::new(root, ki));
        c.is_ephemeral = true;
        c.eph = Some(wp);
        c.null_row = true;
        self.alloc_cursor(i, c);
        Ok(())
    }

    /// `OP_OpenEphemeral` on a cursor that already holds an ephemeral table
    /// (`pCx && !pCx->noReuse && pOp->p2<=pCx->nField`): the table is
    /// emptied (`sqlite3BtreeClearTable`) and the cursor reset, keeping its
    /// private database. Returns `false` when the cursor cannot be reused.
    #[inline(never)]
    fn reuse_ephemeral(&mut self, i: i32, n_field: u16, index: bool) -> Result<bool> {
        let iu = i as usize;
        let Some(Some(c)) = self.cursors.get_mut(iu) else {
            return Ok(false);
        };
        // noReuse: the cursors of an OP_OpenDup group share the table.
        if !c.is_ephemeral
            || c.e_cur_type != CURTYPE_BTREE
            || c.eph_shared()
            || c.key_info.is_some() != index
            || n_field > c.n_field
        {
            return Ok(false);
        }
        let Some(eph) = c.eph.take() else {
            return Ok(false);
        };
        let r = clear_ephemeral_table(c, &mut eph.borrow_mut());
        c.eph = Some(eph);
        r?;
        c.seq_count = 0;
        Ok(true)
    }

    /// `sqlite3BtreeClearTable`, returning the number of rows (table) or
    /// entries (index) removed when `count` is set.
    #[inline(never)]
    fn clear_root(&mut self, main: &mut PagerRef, root: u32, count: bool) -> Result<i64> {
        let pg = main_pg(main);
        let page = crate::btree::page::BtreePage::parse(pg.page(root)?)?;
        let is_table = page.page_type().is_table();
        let n = if count {
            let ki = if is_table {
                None
            } else {
                Some(Rc::new(KeyInfo::alloc(0, 0)))
            };
            BtCursor::new(root, ki).count(pg)?
        } else {
            0
        };
        let PagerRef::Write(wp) = main else {
            return Err(Error::Error("attempt to write a readonly database".into()));
        };
        if is_table {
            crate::btree::clear_table(wp, root)?;
        } else {
            crate::btree::index_writer::clear_index(wp, root)?;
        }
        Ok(n)
    }

    /// `OP_Add` .. `OP_Remainder`.
    fn arith(&mut self, op: &VdbeOp) {
        let (p1, p2) = (op.p1 as usize, op.p2 as usize);
        let opc = op.opcode;
        let t1 = self.a_mem[p1].flags;
        let t2 = self.a_mem[p2].flags;
        let int_math = |i_a: i64, i_b: i64| -> Option<Option<i64>> {
            // Some(Some(v)) result, Some(None) NULL, None -> fp_math.
            match opc {
                OP_Add => i_b.checked_add(i_a).map(Some),
                OP_Subtract => i_b.checked_sub(i_a).map(Some),
                OP_Multiply => i_b.checked_mul(i_a).map(Some),
                OP_Divide => {
                    if i_a == 0 {
                        Some(None)
                    } else if i_a == -1 && i_b == i64::MIN {
                        None
                    } else {
                        Some(Some(i_b / i_a))
                    }
                }
                _ => {
                    if i_a == 0 {
                        Some(None)
                    } else {
                        let i_a = if i_a == -1 { 1 } else { i_a };
                        Some(Some(i_b % i_a))
                    }
                }
            }
        };
        let mut try_int = t1 & t2 & MEM_INT != 0;
        if !try_int {
            if (t1 | t2) & MEM_NULL != 0 {
                self.a_mem[op.p3 as usize].set_null();
                return;
            }
            let n1 = self.a_mem[p1].numeric_type();
            let n2 = self.a_mem[p2].numeric_type();
            try_int = n1 & n2 & MEM_INT != 0;
        }
        if try_int {
            match int_math(self.a_mem[p1].i, self.a_mem[p2].i) {
                Some(Some(v)) => {
                    let out = &mut self.a_mem[op.p3 as usize];
                    out.i = v;
                    mem_set_type_flag(out, MEM_INT);
                    return;
                }
                Some(None) => {
                    self.a_mem[op.p3 as usize].set_null();
                    return;
                }
                None => {}
            }
        }
        // fp_math
        let r_a = self.a_mem[p1].real_value();
        let r_b = self.a_mem[p2].real_value();
        let r = match opc {
            OP_Add => r_b + r_a,
            OP_Subtract => r_b - r_a,
            OP_Multiply => r_b * r_a,
            OP_Divide => {
                if r_a == 0.0 {
                    self.a_mem[op.p3 as usize].set_null();
                    return;
                }
                r_b / r_a
            }
            _ => {
                let i_a = self.a_mem[p1].int_value();
                let i_b = self.a_mem[p2].int_value();
                if i_a == 0 {
                    self.a_mem[op.p3 as usize].set_null();
                    return;
                }
                let i_a = if i_a == -1 { 1 } else { i_a };
                (i_b % i_a) as f64
            }
        };
        let out = &mut self.a_mem[op.p3 as usize];
        if r.is_nan() {
            out.set_null();
        } else {
            out.r = r;
            mem_set_type_flag(out, MEM_REAL);
        }
    }

    /// `OP_Eq` .. `OP_Ge`: returns whether to jump.
    fn compare_op(&mut self, op: &VdbeOp) -> bool {
        // (LT, EQ, GT) jump tables per opcode.
        let (lt, eq, gt) = match op.opcode {
            OP_Eq => (false, true, false),
            OP_Ne => (true, false, true),
            OP_Lt => (true, false, false),
            OP_Le => (true, true, false),
            OP_Gt => (false, false, true),
            _ => (false, true, true),
        };
        let (p1, p3) = (op.p1 as usize, op.p3 as usize);
        let p5 = op.p5 as u8;
        let flags1 = self.a_mem[p1].flags;
        let mut flags3 = self.a_mem[p3].flags;
        if flags1 & flags3 & MEM_INT != 0 {
            let (a, b) = (self.a_mem[p3].i, self.a_mem[p1].i);
            if a > b {
                if gt {
                    return true;
                }
                self.i_compare = 1;
            } else if a < b {
                if lt {
                    return true;
                }
                self.i_compare = -1;
            } else {
                if eq {
                    return true;
                }
                self.i_compare = 0;
            }
            return false;
        }
        let res;
        let mut flags1 = flags1;
        // Two strings (no number, no zero-blob) under the BINARY collation
        // in a UTF-8 database, with no numeric affinity to apply: the
        // `sqlite3MemCompare` of that case, a byte comparison.
        if flags1 & flags3 & MEM_STR != 0
            && (flags1 | flags3) & (MEM_NULL | MEM_INT | MEM_REAL | MEM_INTREAL | MEM_ZERO) == 0
            && p5 & SQLITE_AFF_MASK < SQLITE_AFF_NUMERIC
            && self.p.enc <= SQLITE_UTF8
            && match &op.p4 {
                P4::CollSeq(c) => {
                    c.enc <= SQLITE_UTF8 && matches!(c.coll, crate::Collation::Binary)
                }
                _ => true,
            }
        {
            res = match bytes_cmp(&self.a_mem[p3].z, &self.a_mem[p1].z) {
                core::cmp::Ordering::Less => -1,
                core::cmp::Ordering::Equal => 0,
                core::cmp::Ordering::Greater => 1,
            };
            self.i_compare = res;
            return if res < 0 {
                lt
            } else if res == 0 {
                eq
            } else {
                gt
            };
        }
        if (flags1 | flags3) & MEM_NULL != 0 {
            if p5 & SQLITE_NULLEQ != 0 {
                res = if flags1 & flags3 & MEM_NULL != 0 && flags3 & MEM_CLEARED == 0 {
                    0
                } else if flags3 & MEM_NULL != 0 {
                    -1
                } else {
                    1
                };
            } else {
                if p5 & SQLITE_JUMPIFNULL != 0 {
                    return true;
                }
                self.i_compare = 1;
                return false;
            }
        } else {
            let affinity = p5 & SQLITE_AFF_MASK;
            if affinity >= SQLITE_AFF_NUMERIC {
                if (flags1 | flags3) & MEM_STR != 0 {
                    if flags1 & (MEM_INT | MEM_INTREAL | MEM_REAL | MEM_STR) == MEM_STR {
                        self.a_mem[p1].apply_numeric_affinity(false);
                        flags3 = self.a_mem[p3].flags;
                    }
                    if flags3 & (MEM_INT | MEM_INTREAL | MEM_REAL | MEM_STR) == MEM_STR {
                        self.a_mem[p3].apply_numeric_affinity(false);
                    }
                }
            } else if affinity == SQLITE_AFF_TEXT && (flags1 | flags3) & MEM_STR != 0 {
                if flags1 & MEM_STR != 0 {
                    self.a_mem[p1].flags &= !(MEM_INT | MEM_REAL | MEM_INTREAL);
                } else if flags1 & (MEM_INT | MEM_REAL | MEM_INTREAL) != 0 {
                    self.a_mem[p1].stringify(true);
                    flags1 = (self.a_mem[p1].flags & !MEM_TYPEMASK) | (flags1 & MEM_TYPEMASK);
                    if p1 == p3 {
                        flags3 = flags1 | MEM_STR;
                    }
                }
                if flags3 & MEM_STR != 0 {
                    self.a_mem[p3].flags &= !(MEM_INT | MEM_REAL | MEM_INTREAL);
                } else if flags3 & (MEM_INT | MEM_REAL | MEM_INTREAL) != 0 {
                    self.a_mem[p3].stringify(true);
                    flags3 = (self.a_mem[p3].flags & !MEM_TYPEMASK) | (flags3 & MEM_TYPEMASK);
                }
            }
            let coll = match &op.p4 {
                P4::CollSeq(c) => Some(c),
                _ => None,
            };
            res = sqlite3_mem_compare_enc(&self.a_mem[p3], &self.a_mem[p1], coll, self.p.enc);
        }
        let jump = if res < 0 {
            lt
        } else if res == 0 {
            eq
        } else {
            gt
        };
        self.i_compare = res;
        // Undo any changes made by applyAffinity() to the input registers.
        self.a_mem[p3].flags = flags3;
        self.a_mem[p1].flags = flags1;
        jump
    }

    /// `OP_Column`.
    ///
    /// As in vdbe.c: the row's header is parsed lazily into `aType[]` /
    /// `aOffset[]` (only as far as the requested column) and kept while the
    /// cursor's `cacheStatus` matches `cacheCtr`; a cache miss locates the
    /// cell's payload on the leaf page without copying it.
    #[inline]
    fn op_column(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let mut ci = op.p1 as usize;
        let mut p2 = op.p2 as usize;
        let p3 = op.p3 as usize;
        let cache_ctr = self.cache_ctr;
        let enc = self.p.enc;
        loop {
            let a_mem = &mut self.a_mem;
            let c = match self.cursors.get_mut(ci) {
                Some(Some(c)) => &mut **c,
                _ => return Err(Error::Error("vm: cursor is not open".into())),
            };
            if c.cache_status != cache_ctr {
                if c.null_row {
                    if c.e_cur_type == CURTYPE_PSEUDO && c.seek_result > 0 {
                        load_pseudo_row(c, &a_mem[c.seek_result as usize]);
                    } else {
                        a_mem[p3].set_null();
                        return Ok(());
                    }
                } else {
                    if c.deferred_moveto {
                        if let Some(&m) = c.a_alt_map.get(p2)
                            && m > 0
                            && let Some(alt) = c.alt_cursor
                        {
                            ci = alt;
                            p2 = m as usize - 1;
                            continue;
                        }
                        finish_moveto(c, env)?;
                    } else if c.bt.has_moved() {
                        handle_moved(c, env)?;
                        continue;
                    }
                    let (page, pl) = c.bt.payload_info(c.bt.usable())?;
                    if pl.overflow == 0 {
                        if pl.local_offset + pl.local_len > page.data().len() {
                            return Err(corrupt());
                        }
                        // Keep the page (`aRow` points into it); the same
                        // page as the previous row needs no new reference.
                        if !c.row.page.as_ref().is_some_and(|p| p.same_page(page)) {
                            c.row.page = Some(page.clone());
                        }
                        c.row.start = pl.local_offset;
                        c.row.len = pl.local_len;
                    } else {
                        let_pg!(pg, c, env);
                        let data = crate::btree::cursor::read_payload(pg, page.data(), &pl)?;
                        c.row.page = None;
                        c.row.buf = data;
                    }
                    c.payload_size = pl.total_len as u32;
                }
                c.cache_status = cache_ctr;
                c.col_memo.0 = usize::MAX;
                let row = c.row.row();
                let (hdr, n) = match row.first() {
                    None => (0, 0),
                    Some(&b) if b < 0x80 => (b as u32, 1),
                    Some(_) => get_varint32(row),
                };
                if c.a_offset.is_empty() {
                    c.a_offset.push(0);
                }
                c.a_offset[0] = hdr;
                c.i_hdr_offset = n as u32;
                c.n_hdr_parsed = 0;
                if hdr > c.payload_size && (hdr > 98307 || hdr > c.payload_size) {
                    return Err(corrupt());
                }
            } else if c.e_cur_type == CURTYPE_BTREE {
                if c.bt.has_moved() {
                    handle_moved(c, env)?;
                    continue;
                }
            } else if c.e_cur_type == CURTYPE_PSEUDO {
                // The record register of a pseudo cursor may have been
                // rewritten without the cursor being told: the parsed header
                // is kept only while the register holds the bytes it was
                // parsed from.
                let reg = &a_mem[c.seek_result as usize];
                if reg.flags & MEM_ZERO != 0 || !hot::same_bytes(&reg.z, &c.row.buf) {
                    c.cache_status = CACHE_STALE;
                    continue;
                }
            }

            if (c.n_hdr_parsed as usize) <= p2 {
                let end_hdr = c.a_offset[0] as usize;
                if (c.i_hdr_offset as usize) < end_hdr {
                    let row = c.row.row();
                    if end_hdr > row.len() {
                        return Err(corrupt());
                    }
                    let hdr = &row[..end_hdr];
                    let mut i = c.n_hdr_parsed as usize;
                    // `aType[]` / `aOffset[]` are written by index (sized
                    // for the widest column asked for so far).
                    if c.a_type.len() <= p2 {
                        let n = (p2 + 1).max(c.n_field as usize);
                        c.a_type.resize(n, 0);
                        c.a_offset.resize(n + 1, 0);
                    }
                    let a_type = &mut c.a_type[..];
                    let a_offset = &mut c.a_offset[..];
                    let mut offset64 = a_offset[i] as u64;
                    let mut z = c.i_hdr_offset as usize;
                    loop {
                        let b = hdr[z];
                        let tt = if b < 0x80 {
                            z += 1;
                            offset64 += SMALL_SERIAL_LEN[b as usize] as u64;
                            b as u32
                        } else {
                            let (tt, n) = get_varint32(&hdr[z..]);
                            z += n;
                            offset64 += serial_type_len(tt) as u64;
                            tt
                        };
                        a_type[i] = tt;
                        i += 1;
                        a_offset[i] = offset64 as u32;
                        if !(i <= p2 && z < end_hdr) {
                            break;
                        }
                    }
                    let psz = c.payload_size as u64;
                    if (z >= end_hdr && (z > end_hdr || offset64 != psz)) || offset64 > psz {
                        if a_offset[0] == 0 {
                            i = 0;
                            z = end_hdr;
                        } else {
                            return Err(corrupt());
                        }
                    }
                    c.n_hdr_parsed = i as u16;
                    c.i_hdr_offset = z as u32;
                }
                if (c.n_hdr_parsed as usize) <= p2 {
                    let dest = &mut a_mem[p3];
                    match &op.p4 {
                        P4::Mem(m) => dest.copy_from(m),
                        _ => dest.set_null(),
                    }
                    return Ok(());
                }
            }
            let t = c.a_type[p2];
            let off = c.a_offset[p2] as usize;
            let row = c.row.row();
            let dest = &mut a_mem[p3];
            if t < 12 {
                let len = SMALL_SERIAL_LEN[t as usize] as usize;
                let Some(b) = row.get(off..off + len) else {
                    return Err(corrupt());
                };
                match t {
                    1..=6 => dest.set_int(decode_int(t, b)),
                    8 | 9 => dest.set_int(t as i64 - 8),
                    10 => {
                        dest.flags = MEM_NULL | MEM_ZERO;
                        dest.i = 0;
                        dest.z.clear();
                    }
                    _ => serial_get(b, t, dest),
                }
            } else {
                let len = ((t - 12) / 2) as usize;
                let Some(b) = row.get(off..off + len) else {
                    return Err(corrupt());
                };
                if t & 1 == 1 {
                    dest.set_str(b);
                    if enc > SQLITE_UTF8 {
                        dest.text_from_enc(enc);
                    }
                } else {
                    dest.set_blob(b);
                }
            }
            return Ok(());
        }
    }

    /// `OP_TypeCheck`.
    #[inline(never)]
    fn op_type_check(&mut self, op: &VdbeOp) -> Result<()> {
        let tab: &Rc<Table> = match &op.p4 {
            P4::Table(t) => t,
            _ => return Err(corrupt()),
        };
        let (mut i, n_col) = if op.p3 < 2 {
            (0usize, tab.a_col.len())
        } else {
            let i = op.p3 as usize - 2;
            (i, i + 1)
        };
        let mut r = op.p1 as usize;
        while i < n_col {
            let col = &tab.a_col[i];
            if col.col_flags & COLFLAG_GENERATED != 0 && op.p3 < 2 {
                if col.col_flags & COLFLAG_VIRTUAL != 0 {
                    i += 1;
                    continue;
                }
                if op.p3 != 0 {
                    r += 1;
                    i += 1;
                    continue;
                }
            }
            let m = &mut self.a_mem[r];
            m.apply_affinity(col.affinity);
            if m.flags & MEM_NULL == 0 {
                let ct = strict_ctype(col.std_type());
                let bad = match ct {
                    1 => m.flags & MEM_BLOB == 0,
                    2 | 3 => m.flags & MEM_INT == 0,
                    5 => m.flags & MEM_STR == 0,
                    4 => {
                        if m.flags & MEM_INT != 0 {
                            if (-140737488355328..=140737488355327).contains(&m.i) && op.p3 < 2 {
                                m.flags |= MEM_INTREAL;
                                m.flags &= !(MEM_INT | MEM_STR);
                            } else {
                                m.r = m.i as f64;
                                m.flags |= MEM_REAL;
                                m.flags &= !(MEM_INT | MEM_STR);
                            }
                            false
                        } else {
                            m.flags & (MEM_REAL | MEM_INTREAL) == 0
                        }
                    }
                    _ => false,
                };
                if bad {
                    const STD: [&str; 6] = ["ANY", "BLOB", "INT", "INTEGER", "REAL", "TEXT"];
                    self.rc = 3091;
                    return Err(Error::ConstraintCode(
                        format!(
                            "cannot store {} value in {} column {}.{}",
                            mem_type_name(m),
                            STD[ct as usize],
                            tab.name,
                            col.name
                        ),
                        3091,
                    ));
                }
            }
            r += 1;
            i += 1;
        }
        Ok(())
    }

    /// `OP_SeekLT` .. `OP_SeekGT`: returns whether to jump to P2.
    fn op_seek(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        let mut oc = op.opcode;
        let p3 = op.p3 as usize;
        let i = op.p1 as usize;
        let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
        c.null_row = false;
        c.deferred_moveto = false;
        c.cache_status = CACHE_STALE;
        let mut eq_only = false;
        let mut res: i32;
        let_pg!(pg, c, env);
        if c.is_table {
            let m = &mut self.a_mem[p3];
            let flags3 = m.flags;
            if flags3 & (MEM_INT | MEM_REAL | MEM_INTREAL | MEM_STR) == MEM_STR {
                m.apply_numeric_affinity(false);
            }
            let i_key = m.int_value();
            let new_type = m.flags;
            m.flags = flags3;
            if new_type & (MEM_INT | MEM_INTREAL) == 0 {
                if new_type & MEM_REAL == 0 {
                    if new_type & MEM_NULL != 0 || oc >= OP_SeekGE {
                        return Ok(true);
                    }
                    let empty = c.bt.last(pg)?;
                    return Ok(empty);
                }
                let cmp = sqlite3_int_float_compare(i_key, m.r);
                if cmp > 0 {
                    if (oc & 1) == (OP_SeekGT & 1) {
                        oc -= 1;
                    }
                } else if cmp < 0 && (oc & 1) == (OP_SeekLT & 1) {
                    oc += 1;
                }
            }
            res = c.bt.table_moveto(pg, i_key, false)?;
            c.moveto_target = i_key;
        } else {
            if c.seek_eq {
                eq_only = true;
            }
            let ki = c.key_info.clone().ok_or_else(corrupt)?;
            let n = p4_int(&op.p4) as u16;
            let default_rc = if (1 & (oc.wrapping_sub(OP_SeekLT))) != 0 {
                -1
            } else {
                1
            };
            let mut r = UnpackedRecord::new(&ki, &self.a_mem[p3..], n, default_rc);
            res = c.bt.index_moveto(pg, &mut r)?;
            if eq_only && !r.eq_seen {
                return Ok(true);
            }
        }
        if oc >= OP_SeekGE {
            if res < 0 || (res == 0 && oc == OP_SeekGT) {
                res = if c.bt.next(pg)? { 0 } else { 1 };
            } else {
                res = 0;
            }
        } else if res > 0 || (res == 0 && oc == OP_SeekLT) {
            res = if c.bt.previous(pg)? { 0 } else { 1 };
        } else {
            res = c.bt.eof() as i32;
        }
        if res != 0 {
            return Ok(true);
        }
        if eq_only {
            // Skip the following OP_IdxGT/OP_IdxLT.
            self.pc += 1;
        }
        Ok(false)
    }

    /// `OP_IfNoHope`/`OP_NoConflict`/`OP_NotFound`/`OP_Found`: returns
    /// whether to jump to P2.
    fn op_found(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        let i = op.p1 as usize;
        let p3 = op.p3 as usize;
        let n = p4_int(&op.p4);
        let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
        let ki = c.key_info.clone().ok_or_else(corrupt)?;
        let_pg!(pg, c, env);
        let mut take_jump = false;
        let res = if n > 0 {
            let mems = &self.a_mem[p3..];
            if op.opcode == OP_NoConflict {
                take_jump = mems[..n as usize].iter().any(|m| m.flags & MEM_NULL != 0);
            }
            let mut r = UnpackedRecord::new(&ki, mems, n as u16, 0);
            c.bt.index_moveto(pg, &mut r)?
        } else {
            let m = &mut self.a_mem[p3];
            m.expand_blob();
            record_unpack(&ki, &m.z, &mut self.s.unpacked);
            if op.opcode == OP_NoConflict {
                take_jump = self.s.unpacked.iter().any(|m| m.flags & MEM_NULL != 0);
            }
            let nf = self.s.unpacked.len() as u16;
            let mut r = UnpackedRecord::new(&ki, &self.s.unpacked, nf, 0);
            c.bt.index_moveto(pg, &mut r)?
        };
        c.seek_result = res;
        let exists = res == 0;
        c.null_row = !exists;
        c.deferred_moveto = false;
        c.cache_status = CACHE_STALE;
        if op.opcode == OP_Found {
            return Ok(exists);
        }
        if take_jump || !exists {
            return Ok(true);
        }
        if op.opcode == OP_IfNoHope {
            c.seek_hit = n as u16;
        }
        Ok(false)
    }

    /// `OP_Compare` (`prev`: the instruction before it, an
    /// `OP_Permutation` when P5 has `OPFLAG_PERMUTE`).
    #[inline(never)]
    pub(super) fn op_compare(&mut self, op: &VdbeOp, prev: Option<&VdbeOp>) -> Result<()> {
        let P4::KeyInfo(ki) = &op.p4 else {
            return Err(corrupt());
        };
        let perm: Option<&[u32]> = if op.p5 & OPFLAG_PERMUTE != 0 {
            match prev.map(|o| &o.p4) {
                Some(P4::IntArray(a)) => Some(a),
                _ => None,
            }
        } else {
            None
        };
        let (p1, p2) = (op.p1 as usize, op.p2 as usize);
        for i in 0..op.p3.max(0) as usize {
            let idx = perm.map_or(i, |a| a[i] as usize);
            let coll = ki.a_coll.get(i).and_then(|c| c.as_ref());
            let flags = ki.a_sort_flags.get(i).copied().unwrap_or(0);
            let (m1, m2) = (&self.a_mem[p1 + idx], &self.a_mem[p2 + idx]);
            let mut c = sqlite3_mem_compare_enc(m1, m2, coll, ki.enc);
            self.i_compare = c;
            if c != 0 {
                if flags & KEYINFO_ORDER_BIGNULL != 0
                    && (m1.flags & MEM_NULL != 0 || m2.flags & MEM_NULL != 0)
                {
                    c = -c;
                }
                if flags & KEYINFO_ORDER_DESC != 0 {
                    c = -c;
                }
                self.i_compare = c;
                break;
            }
        }
        Ok(())
    }

    /// `OP_RowData`.
    #[inline(never)]
    pub(super) fn op_row_data(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let c = cur!(self.cursors, op.p1);
        cursor_restore(c, env)?;
        let_pg!(pg, c, env);
        let out = &mut self.a_mem[op.p2 as usize];
        c.bt.payload_into(pg, &mut out.z)?;
        out.flags = MEM_BLOB;
        Ok(())
    }

    /// `OP_NewRowid`.
    #[inline(never)]
    fn op_new_rowid(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let mut use_random = false;
        let mut v: i64;
        {
            let c = cur!(self.cursors, op.p1);
            let_pg!(pg, c, env);
            if c.bt.last(pg)? {
                v = 1;
            } else {
                v = c.bt.integer_key()?;
                if v == MAX_ROWID {
                    use_random = true;
                } else {
                    v += 1;
                }
            }
            c.deferred_moveto = false;
            c.cache_status = CACHE_STALE;
        }
        if op.p3 != 0 {
            // The AUTOINCREMENT counter: inside a trigger frame, a register
            // of the root frame.
            let m = match self.s.prog.root_mem() {
                Some(mem) => &mut mem[op.p3 as usize],
                None => &mut self.a_mem[op.p3 as usize],
            };
            m.integerify();
            if m.i == MAX_ROWID || use_random {
                return Err(Error::Error("database or disk is full".into()));
            }
            if v < m.i + 1 {
                v = m.i + 1;
            }
            m.i = v;
        }
        if use_random {
            let mut found = false;
            for _ in 0..100 {
                let cand = (self.next_random() & 0x7fff_ffff_ffff_ffff).max(1);
                let c = cur!(self.cursors, op.p1);
                let_pg!(pg, c, env);
                if c.bt.table_moveto(pg, cand, false)? != 0 {
                    v = cand;
                    found = true;
                    break;
                }
            }
            if !found {
                return Err(Error::Error("database or disk is full".into()));
            }
        }
        self.a_mem[op.p2 as usize].set_int(v);
        Ok(())
    }

    /// `OP_Concat`.
    #[inline(never)]
    pub(super) fn op_concat(&mut self, op: &VdbeOp) {
        let (p1, p2, p3) = (op.p1 as usize, op.p2 as usize, op.p3 as usize);
        if (self.a_mem[p1].flags | self.a_mem[p2].flags) & MEM_NULL != 0 {
            self.a_mem[p3].set_null();
            return;
        }
        for &r in &[p1, p2] {
            let m = &mut self.a_mem[r];
            let f = m.flags;
            if f & (MEM_STR | MEM_BLOB) == 0 {
                m.stringify(false);
                m.flags &= !MEM_STR;
                // Keep the rendering in `z` but restore the type.
                m.flags |= f & MEM_TYPEMASK;
            } else if f & MEM_ZERO != 0 {
                m.expand_blob();
            }
        }
        let mut buf = core::mem::take(&mut self.s.rec_buf);
        buf.clear();
        if self.p.enc > SQLITE_UTF8 && (self.a_mem[p1].flags | self.a_mem[p2].flags) & MEM_BLOB != 0
        {
            self.concat_utf16(p1, p2, &mut buf);
        } else {
            buf.extend_from_slice(&self.a_mem[p2].z);
            buf.extend_from_slice(&self.a_mem[p1].z);
        }
        let out = &mut self.a_mem[p3];
        core::mem::swap(&mut out.z, &mut buf);
        self.s.rec_buf = buf;
        mem_set_type_flag(out, MEM_STR);
        out.flags |= MEM_TERM;
    }

    /// `OP_String8` / `OP_String`.
    #[inline(never)]
    pub(super) fn op_string(&mut self, op: &VdbeOp) {
        let z = p4_bytes(&op.p4).unwrap_or(b"");
        // OP_String8 becomes OP_String on first use in C.
        let blob = op.p3 > 0 && self.a_mem[op.p3 as usize].i == op.p5 as i64;
        let m = &mut self.a_mem[op.p2 as usize];
        m.set_str(z);
        if blob {
            m.flags = MEM_BLOB;
        }
    }

    /// `OP_NullRow`.
    #[inline(never)]
    pub(super) fn op_null_row(&mut self, op: &VdbeOp) -> Result<()> {
        if self.cursors.get(op.p1 as usize).is_none_or(|c| c.is_none()) {
            let mut c = VdbeCursor::new(CURTYPE_PSEUDO, -1, 1, BtCursor::new(0, None));
            c.seek_result = 0;
            c.is_table = true;
            self.alloc_cursor(op.p1, c);
        }
        let c = cur!(self.cursors, op.p1);
        c.null_row = true;
        c.cache_status = CACHE_STALE;
        if c.e_cur_type == CURTYPE_BTREE {
            c.bt.clear();
        }
        Ok(())
    }

    /// `OP_SeekEnd` / `OP_Last`: returns whether to jump.
    #[inline(never)]
    pub(super) fn op_last(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        let c = cur!(self.cursors, op.p1);
        if op.opcode == OP_SeekEnd {
            c.seek_result = -1;
            if c.bt.e_state == CURSOR_VALID {
                return Ok(false);
            }
        }
        let_pg!(pg, c, env);
        let empty = c.bt.last(pg)?;
        c.null_row = empty;
        c.deferred_moveto = false;
        c.cache_status = CACHE_STALE;
        Ok(op.p2 > 0 && empty)
    }

    /// `OP_SorterSort` / `OP_Sort` / `OP_Rewind`: returns whether to jump.
    #[inline(never)]
    pub(super) fn op_rewind(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<bool> {
        let c = cur!(self.cursors, op.p1);
        let empty = if c.e_cur_type == CURTYPE_SORTER {
            let ki = c.key_info.clone().ok_or_else(corrupt)?;
            let s = c.sorter.as_mut().ok_or_else(corrupt)?;
            s.sort(&ki);
            s.is_empty()
        } else {
            let_pg!(pg, c, env);
            let e = c.bt.first(pg)?;
            c.deferred_moveto = false;
            c.cache_status = CACHE_STALE;
            e
        };
        c.null_row = empty;
        Ok(op.p2 > 0 && empty)
    }

    /// `OP_FinishSeek`.
    #[inline(never)]
    pub(super) fn op_finish_seek(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let c = cur!(self.cursors, op.p1);
        if c.deferred_moveto {
            finish_moveto(c, env)?;
        }
        Ok(())
    }

    /// `OP_Close`.
    #[inline(never)]
    pub(super) fn op_close(&mut self, op: &VdbeOp) {
        if let Some(c) = self.cursors.get_mut(op.p1 as usize) {
            *c = None;
        }
        // A virtual-table cursor is closed (`xClose`) too.
        self.s.vtab.close(op.p1);
    }

    /// `OP_OpenRead` / `OP_OpenWrite` (and `OP_ReopenIdx` opening anew) of
    /// a b-tree cursor.
    #[inline(never)]
    fn op_open_btree(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        if !env.has_db(op.p3) {
            return Err(Error::Unsupported("vm: attached/temp databases"));
        }
        let h = main_pg(env.db(op.p3)).header();
        if op.opcode == OP_OpenWrite {
            let ff = h.schema_format.min(255) as u8;
            if ff < self.min_write_file_format {
                self.min_write_file_format = ff;
            }
        }
        let mut root = op.p2 as u32;
        if op.p5 & OPFLAG_P2ISREG != 0 {
            let m = &mut self.a_mem[op.p2 as usize];
            m.integerify();
            root = m.i as u32;
        }
        let (ki, n_field) = match &op.p4 {
            P4::KeyInfo(k) => (Some(k.clone()), k.n_all_field),
            P4::Int32(n) => (None, *n as u16),
            _ => (None, 0),
        };
        let read_only = op.opcode != OP_OpenWrite && matches!(env.db(op.p3), PagerRef::Read(_));
        let multiple = self.btree_shared(op.p1 as usize, op.p3, root);
        let c = self.alloc_btree_cursor(op.p1, op.p3, n_field, root, ki);
        c.bt.multiple = multiple;
        c.seek_eq = op.p5 & OPFLAG_SEEKEQ != 0;
        c.bt.bulk = op.opcode == OP_OpenWrite && op.p5 & super::OPFLAG_BULKCSR != 0;
        // A read-only statement cannot change the b-tree under
        // the cursor: its descents may reuse interior pages.
        c.bt.reuse_pages = read_only;
        Ok(())
    }

    /// `OP_Insert`.
    #[inline(never)]
    fn op_insert(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        if self.s.hook.pre_update.is_some() {
            self.pre_update_insert(op, op.p5 & super::OPFLAG_ISUPDATE != 0);
        }
        if op.p5 & OPFLAG_ISNOOP != 0 {
            return Ok(());
        }
        let key = self.a_mem[op.p3 as usize].i;
        if op.p5 & OPFLAG_NCHANGE != 0 {
            self.n_change += 1;
            if op.p5 & OPFLAG_LASTROWID != 0 {
                env.last_insert_rowid.set(key);
            }
        }
        let i = op.p1 as usize;
        let (root, is_main) = {
            let c = cur!(self.cursors, op.p1);
            (c.bt.root, shared_kind(c))
        };
        if is_main == SHARED_MAIN {
            self.save_all_cursors(env, self.cur_db(i), root, i)?;
        } else if is_main == SHARED_EPH {
            self.save_dup_cursors(i, false)?;
        }
        let data = &mut self.a_mem[op.p2 as usize];
        data.expand_blob();
        let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
        let payload: &[u8] = if data.flags & (MEM_STR | MEM_BLOB) != 0 {
            &data.z
        } else {
            &[]
        };
        c.row.page = None;
        let seek = (op.p5 & super::OPFLAG_USESEEKRESULT != 0).then_some(c.seek_result);
        with_wp!(c, env, wp => c.bt.insert_table_row_on(wp, key, payload, seek))?;
        c.deferred_moveto = false;
        c.cache_status = CACHE_STALE;
        if let (Some(changes), P4::Table(t)) = (env.row_changes.as_deref_mut(), &op.p4) {
            let code = if op.p5 & super::OPFLAG_ISUPDATE != 0 {
                SQLITE_UPDATE
            } else {
                SQLITE_INSERT
            };
            changes.push((code, Rc::clone(t), key));
        }
        Ok(())
    }

    /// `OP_Delete`.
    #[inline(never)]
    fn op_delete(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        if self.s.hook.pre_update.is_some() {
            self.pre_update_delete(op, op.p2 as u16 & super::OPFLAG_ISUPDATE != 0, env)?;
        }
        if op.p2 as u16 & OPFLAG_ISNOOP != 0 {
            return Ok(());
        }
        let i = op.p1 as usize;
        let (root, is_main) = {
            let c = cur!(self.cursors, op.p1);
            if c.deferred_moveto {
                finish_moveto(c, env)?;
            }
            cursor_restore(c, env)?;
            if c.bt.e_state != CURSOR_VALID {
                return Err(corrupt());
            }
            (c.bt.root, shared_kind(c))
        };
        if self.cursors[i].as_deref().is_some_and(|c| c.bt.is_intkey()) {
            return self.op_delete_row(op, env, i, root, is_main);
        }
        // The key of the index entry under the cursor.
        let mut key_buf = core::mem::take(&mut self.s.rec_buf);
        {
            let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
            key_buf.clear();
            if !c.bt.is_intkey() && !c.bt.delete_keeps_leaf() {
                let_pg!(pg, c, env);
                c.bt.payload_into(pg, &mut key_buf)?;
            }
        }
        if is_main == SHARED_MAIN {
            self.save_all_cursors(env, self.cur_db(i), root, i)?;
        } else if is_main == SHARED_EPH {
            self.save_dup_cursors(i, false)?;
        }
        let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
        c.row.page = None;
        with_wp!(c, env, wp => c.bt.delete_index_entry_on(wp, &key_buf, &c.colls, &c.descs))?;
        self.s.rec_buf = key_buf;
        c.cache_status = CACHE_STALE;
        c.seek_result = 0;
        if op.p2 as u16 & OPFLAG_NCHANGE != 0 {
            self.n_change += 1;
        }
        Ok(())
    }

    /// [`op_delete`](Self::op_delete) of the row under a valid table
    /// cursor `i` (on the b-tree rooted at `root`, shared as `is_main`).
    #[inline(always)]
    fn op_delete_row(
        &mut self,
        op: &VdbeOp,
        env: &mut VdbeEnv,
        i: usize,
        root: u32,
        is_main: u8,
    ) -> Result<()> {
        if is_main == SHARED_MAIN {
            self.save_all_cursors(env, self.cur_db(i), root, i)?;
        } else if is_main == SHARED_EPH {
            self.save_dup_cursors(i, false)?;
        }
        let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
        c.row.page = None;
        let rowid = c.bt.integer_key()?;
        with_wp!(c, env, wp => c.bt.delete_table_row_on(wp))?;
        if op.p2 as u16 & OPFLAG_NCHANGE != 0
            && let (Some(changes), P4::Table(t)) = (env.row_changes.as_deref_mut(), &op.p4)
        {
            changes.push((SQLITE_DELETE, Rc::clone(t), rowid));
        }
        c.cache_status = CACHE_STALE;
        c.seek_result = 0;
        if op.p2 as u16 & OPFLAG_NCHANGE != 0 {
            self.n_change += 1;
        }
        Ok(())
    }

    /// `OP_IdxInsert`.
    #[inline(never)]
    fn op_idx_insert(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let i = op.p1 as usize;
        if op.p5 & OPFLAG_NCHANGE != 0 {
            self.n_change += 1;
        }
        let (root, is_main) = {
            let c = cur!(self.cursors, op.p1);
            (c.bt.root, shared_kind(c))
        };
        if is_main == SHARED_MAIN {
            self.save_all_cursors(env, self.cur_db(i), root, i)?;
        } else if is_main == SHARED_EPH {
            self.save_dup_cursors(i, false)?;
        }
        self.a_mem[op.p2 as usize].expand_blob();
        let (mems_before, mems_after) = self.a_mem.split_at_mut(op.p2 as usize);
        let key = &mems_after[0];
        let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
        c.row.page = None;
        let mut seek = (op.p5 & super::OPFLAG_USESEEKRESULT != 0).then_some(c.seek_result);
        // `sqlite3BtreeInsert` with `x.nMem = P4`: unless the seek result
        // already places the cursor, seek on the P4-field prefix in
        // registers P3.. (only the nKeyCol PRIMARY KEY columns of a WITHOUT
        // ROWID table); an entry with an equal prefix is replaced in place.
        let n = p4_int(&op.p4);
        let placed = matches!(seek, Some(l) if l != 0) && c.bt.e_state == CURSOR_VALID;
        let mut at_entry = false;
        if op.p5 & super::OPFLAG_SAVEPOSITION != 0 && !placed && c.bt.e_state == CURSOR_VALID {
            // BTREE_SAVEPOSITION: the cursor is on the entry the key
            // replaces (a one-pass UPDATE, whose OP_Delete was a no-op), and
            // `sqlite3BtreeInsert` writes there without a seek.
            seek = Some(0);
            at_entry = true;
        } else if n > 0
            && !placed
            && let Some(ki) = c.key_info.as_deref()
        {
            let p3 = op.p3 as usize;
            let mems: &[Mem] = if p3 < mems_before.len() {
                &mems_before[p3..]
            } else {
                &mems_after[p3 - mems_before.len()..]
            };
            let mut r = UnpackedRecord::new(ki, mems, n as u16, 0);
            let_pg!(pg, c, env);
            // Re-inserting where an OP_Delete just removed an entry (the
            // conflicting key of a REPLACE): its slot, when the neighbours
            // there bound the key, without a descent.
            let res = match c.bt.slot_after_delete(pg, &mut r)? {
                Some(res) => res,
                None => c.bt.index_moveto(pg, &mut r)?,
            };
            at_entry = res == 0;
            seek = Some(res);
        }
        let unpacked = &mut self.s.unpacked;
        with_wp!(c, env, wp => c.bt.insert_index_entry_on(
            wp,
            &key.z,
            &c.colls,
            &c.descs,
            seek,
            at_entry,
            unpacked,
        ))?;
        c.cache_status = CACHE_STALE;
        Ok(())
    }

    /// `OP_IdxDelete`.
    #[inline(never)]
    fn op_idx_delete(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let i = op.p1 as usize;
        let (root, is_main, res) = {
            let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
            let ki = c.key_info.clone().ok_or_else(corrupt)?;
            let_pg!(pg, c, env);
            let mut r = UnpackedRecord::new(&ki, &self.a_mem[op.p2 as usize..], op.p5, 0);
            let res = c.bt.index_moveto(pg, &mut r)?;
            (c.bt.root, shared_kind(c), res)
        };
        if res == 0 {
            let mut key_buf = core::mem::take(&mut self.s.rec_buf);
            {
                let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
                let_pg!(pg, c, env);
                c.bt.payload_into(pg, &mut key_buf)?;
            }
            if is_main == SHARED_MAIN {
                self.save_all_cursors(env, self.cur_db(i), root, i)?;
            } else if is_main == SHARED_EPH {
                self.save_dup_cursors(i, false)?;
            }
            let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
            c.row.page = None;
            with_wp!(c, env, wp => c.bt.delete_index_entry_on(wp, &key_buf, &c.colls, &c.descs))?;
            self.s.rec_buf = key_buf;
        } else {
            // `sqlite3VdbeFindIndexKey` is only for expression indexes (not
            // ported), so a missing key is corruption.
            self.rc = crate::error::SQLITE_CORRUPT_INDEX;
            return Err(Error::CorruptCode(
                "index corruption".into(),
                crate::error::SQLITE_CORRUPT_INDEX,
            ));
        }
        let c = self.cursors[i].as_deref_mut().ok_or_else(corrupt)?;
        c.cache_status = CACHE_STALE;
        c.seek_result = 0;
        Ok(())
    }
}

/// `sqlite3LogEst`.
fn log_est(mut x: u64) -> i16 {
    const A: [i16; 8] = [0, 2, 3, 5, 6, 7, 8, 9];
    let mut y: i16 = 40;
    if x < 8 {
        if x < 2 {
            return 0;
        }
        while x < 8 {
            y -= 10;
            x <<= 1;
        }
    } else {
        while x > 255 {
            y += 40;
            x >>= 4;
        }
        while x > 15 {
            y += 10;
            x >>= 1;
        }
    }
    A[(x & 7) as usize] + y - 10
}

#[cfg(test)]
#[path = "exec_tests.rs"]
mod tests;

#[path = "exec_program.rs"]
mod program;

#[path = "exec_hot.rs"]
mod hot;
