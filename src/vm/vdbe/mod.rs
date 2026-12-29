//! The VDBE: program representation (`VdbeOp`, `P4`, `Vdbe`), the program
//! builder and EXPLAIN listing (`vdbeaux`), registers (`mem`), records
//! (`record`), cursors (`cursor`) and the interpreter (`exec`).
//!
//! See the `crate::vm` module docs for the overall design.

pub mod cursor;
pub mod exec;
pub mod exec_agg;
pub mod exec_analyze;
pub mod exec_ddl;
pub mod exec_func;
pub mod exec_hook;
pub mod exec_lock;
pub(crate) mod exec_native;
pub mod exec_pragma;
pub mod exec_sort;
pub mod exec_vtab;
pub mod host;
pub mod mem;
pub mod record;
pub mod scanstatus;
pub mod vdbeaux;

use crate::vm::schema::{CollSeq, FuncDef, Index, KeyInfo, Table};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
pub use mem::Mem;

/// The P4 operand of an instruction (`union p4union` + `Op.p4type`).
///
/// Each variant is one `P4_*` type of vdbeInt.h; `NotUsed` is `P4_NOTUSED`.
/// Strings are byte vectors because SQLite's are `char*` and may hold any
/// bytes (an `OP_Blob` operand, non-UTF-8 text literals).
#[derive(Debug, Clone, Default)]
pub enum P4 {
    /// `P4_NOTUSED`.
    #[default]
    NotUsed,
    /// `P4_INT32`.
    Int32(i32),
    /// `P4_STATIC`: a static string.
    Static(&'static str),
    /// `P4_DYNAMIC` / `P4_TRANSIENT`: an owned string (or blob bytes).
    Dynamic(Vec<u8>),
    /// `P4_COLLSEQ`.
    CollSeq(CollSeq),
    /// `P4_FUNCDEF`.
    FuncDef(Rc<FuncDef>),
    /// `P4_KEYINFO`.
    KeyInfo(Rc<KeyInfo>),
    /// `P4_MEM`.
    Mem(Box<Mem>),
    /// `P4_INTARRAY` (the C array's leading count element is implicit).
    IntArray(Vec<u32>),
    /// `P4_TABLE` / `P4_TABLEREF`.
    Table(Rc<Table>),
    /// `P4_INDEX`.
    Index(Rc<Index>),
    /// `P4_SUBPROGRAM` (trigger programs): the index of the sub-program in
    /// the top-level program's [`Vdbe::a_sub`] (the C code points at a
    /// `SubProgram` linked into the top-level `Vdbe`).
    SubProgram(usize),
    /// `P4_FUNCCTX`: the `sqlite3_context` of an `OP_Function` /
    /// `OP_PureFunc` (expressions/functions area): the function and the
    /// number of arguments of this call (`pCtx->argc`), with the body that
    /// runs on the registers, if it has one.
    FuncCtx(Rc<FuncDef>, FuncCall),
    /// `P4_VTAB`: the virtual table of an `OP_VOpen` (virtual-table area).
    Vtab(Rc<crate::vm::codegen::vtab::VTable>),
}

/// The call of a `P4_FUNCCTX` operand: `pCtx->argc`, and the function's
/// body on the argument registers (`exec_native`) when the call can take
/// it, resolved once when the program is prepared.
#[derive(Clone, Copy)]
pub struct FuncCall {
    /// The number of arguments (`pCtx->argc`).
    pub argc: i32,
    /// The body of an ordinary built-in (`SQLITE_FUNC_BUILTIN`, neither
    /// internal nor a virtual table's overload) in a UTF-8 database, whose
    /// result register is not one of its arguments.
    pub(crate) native: Option<exec_native::NativeFn>,
}

impl core::fmt::Debug for FuncCall {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.argc)
    }
}

/// One instruction (`struct VdbeOp`, vdbe.h).
#[derive(Debug, Clone)]
pub struct VdbeOp {
    /// What operation to perform (`OP_*` from `crate::vm::opcodes`).
    pub opcode: u8,
    /// Fifth parameter: an unsigned 16-bit value.
    pub p5: u16,
    /// First operand.
    pub p1: i32,
    /// Second operand, often a jump destination (negative = unresolved label).
    pub p2: i32,
    /// Third operand.
    pub p3: i32,
    /// Fourth operand.
    pub p4: P4,
    /// `zComment` (SQLITE_ENABLE_EXPLAIN_COMMENTS): rendered by
    /// `sqlite3VdbeDisplayComment`. Boxed so that an instruction is 72
    /// bytes (the interpreter's `&aOp[pc]` is then a `lea` rather than a
    /// multiply).
    pub comment: Option<Box<String>>,
}

// An instruction stays 72 bytes on 64-bit targets (see `comment`).
#[cfg(target_pointer_width = "64")]
const _: () = assert!(core::mem::size_of::<VdbeOp>() == 72);

/// A prepared statement's program (`struct Vdbe`, the compile-time half).
///
/// The run-time half (registers, cursors, program counter) lives in
/// `exec::VdbeExec`, which borrows a `Vdbe`; a program is immutable once
/// `Vdbe::resolve_p2_values` has resolved its labels, so one compiled program can
/// be run many times.
#[derive(Debug, Clone, Default)]
pub struct Vdbe {
    /// `aOp[]` (`nOp` is `a_op.len()`).
    pub a_op: Vec<VdbeOp>,
    /// `nMem`: number of registers, including the unused register 0.
    pub n_mem: i32,
    /// `nCursor`: number of cursor slots.
    pub n_cursor: i32,
    /// `aColName[]` names of result columns (`COLNAME_NAME` only).
    pub a_col_name: Vec<String>,
    /// `aColName[]`'s `COLNAME_DECLTYPE` entries: the declared type of each
    /// result column (`sqlite3_column_decltype`), `None` for an expression.
    /// Empty when the program sets none (only a `SELECT`'s result does).
    pub a_col_decltype: Vec<Option<String>>,
    /// `explain`: 0 normal, 1 `EXPLAIN`, 2 `EXPLAIN QUERY PLAN`.
    pub explain: u8,
    /// `readOnly`: true if the program writes nothing.
    pub read_only: bool,
    /// `bIsReader`: true if the program reads the database.
    pub b_is_reader: bool,
    /// `usesStmtJournal`.
    pub uses_stmt_journal: bool,
    /// `nVar`: highest parameter index used.
    pub n_var: i32,
    /// `azVar` names for `?NNN`/`:name` parameters (`Parse.pVList`), by index-1.
    pub az_var: Vec<Option<String>>,
    // -- triggers/foreign-keys area --
    /// `pProgram` list (`sqlite3VdbeLinkSubProgram`): the trigger and
    /// foreign-key action sub-programs, referenced by `P4::SubProgram`.
    pub a_sub: Vec<SubProgram>,
    // -- virtual-table area --
    /// `db->aDb[i].zDbSName` when the program was prepared (set only for a
    /// program using a virtual table: the modules resolve schema names).
    pub vtab_db_names: Vec<alloc::string::String>,
    /// The virtual tables the program's `OP_VDestroy` drops.
    pub vtab_destroy: Vec<Rc<crate::vm::codegen::vtab::VTable>>,
    /// `db->flags` when the program was prepared (for the modules).
    pub vtab_db_flags: u32,
    // -- text encoding (field appended at the end) --
    /// `ENC(db)` when the program was prepared: `SQLITE_UTF8` (or 0), or
    /// `SQLITE_UTF16LE` / `SQLITE_UTF16BE`, the encoding of the text in the
    /// records the program reads and writes.
    pub enc: u8,
    // -- DDL area (PRAGMA) --
    /// The changes `sqlite3Pragma` made to the connection while compiling
    /// the program, for the router to carry out.
    pub pragma_effects: Vec<crate::vm::codegen::pragma::PragmaEffect>,
    // -- registered modules (field appended at the end) --
    /// The connection's registered virtual-table modules (`db->aModule`),
    /// for an `OP_VCreate` whose module is not one of the VM's own.
    pub app_modules: Option<Rc<crate::vtab::vm_app::AppModules>>,
    // -- scan status (fields appended at the end) --
    /// `aScan[]`: the `sqlite3_stmt_scanstatus` entries recorded while
    /// coding with `SQLITE_StmtScanStatus`.
    pub a_scan: Vec<scanstatus::ScanStatus>,
    /// The entries resolved against the finished program, with its
    /// instruction counters; `None` unless compiled with scan status.
    pub scan: Option<Rc<scanstatus::ScanState>>,
}

/// A trigger sub-program (`struct SubProgram`, vdbeInt.h), run by
/// `OP_Program` in its own frame of registers and cursors.
#[derive(Debug, Clone, Default)]
pub struct SubProgram {
    /// `aOp[]`.
    pub a_op: Vec<VdbeOp>,
    /// `nMem`: registers used by the sub-program.
    pub n_mem: i32,
    /// `nCsr`: cursors used by the sub-program.
    pub n_csr: i32,
    /// `token`: identifies the trigger (or foreign-key action) the program
    /// implements, for the recursive-trigger check of `OP_Program`.
    pub token: usize,
}

/// `OPFLAG_NCHANGE`: `OP_Insert`/`OP_Delete` count the change.
pub const OPFLAG_NCHANGE: u16 = 0x01;
/// `OPFLAG_EPHEM`: `OP_Column` ephemeral output is ok.
pub const OPFLAG_EPHEM: u16 = 0x01;
/// `OPFLAG_LASTROWID`: `OP_Insert` sets `db->lastRowid`.
pub const OPFLAG_LASTROWID: u16 = 0x20;
/// `OPFLAG_ISUPDATE`: this `OP_Insert` is an SQL UPDATE.
pub const OPFLAG_ISUPDATE: u16 = 0x04;
/// `OPFLAG_APPEND`: likely an append.
pub const OPFLAG_APPEND: u16 = 0x08;
/// `OPFLAG_USESEEKRESULT`: avoid a seek in `BtreeInsert`.
pub const OPFLAG_USESEEKRESULT: u16 = 0x10;
/// `OPFLAG_ISNOOP`: `OP_Delete` does the pre-update hook only.
pub const OPFLAG_ISNOOP: u16 = 0x40;
/// `OPFLAG_LENGTHARG`: `OP_Column` only used for `length()`.
pub const OPFLAG_LENGTHARG: u16 = 0x40;
/// `OPFLAG_TYPEOFARG`: `OP_Column` only used for `typeof()`.
pub const OPFLAG_TYPEOFARG: u16 = 0x80;
/// `OPFLAG_BULKCSR`.
pub const OPFLAG_BULKCSR: u16 = 0x01;
/// `OPFLAG_SEEKEQ`: the cursor uses EQ seeks only.
pub const OPFLAG_SEEKEQ: u16 = 0x02;
/// `OPFLAG_FORDELETE`.
pub const OPFLAG_FORDELETE: u16 = 0x08;
/// `OPFLAG_P2ISREG`.
pub const OPFLAG_P2ISREG: u16 = 0x10;
/// `OPFLAG_PERMUTE`.
pub const OPFLAG_PERMUTE: u16 = 0x01;
/// `OPFLAG_SAVEPOSITION`: `OP_Delete`/`OP_Insert` save the cursor position.
pub const OPFLAG_SAVEPOSITION: u16 = 0x02;
/// `OPFLAG_AUXDELETE`: `OP_Delete` of an index entry in a DELETE.
pub const OPFLAG_AUXDELETE: u16 = 0x04;
/// `OPFLAG_NOCHNG_MAGIC`.
pub const OPFLAG_NOCHNG_MAGIC: u16 = 0x6d;
/// `OPFLAG_PREFORMAT`.
pub const OPFLAG_PREFORMAT: u16 = 0x80;
/// `SQLITE_STMTSTATUS_FULLSCAN_STEP` (an `OP_Next`/`OP_Prev` p5).
pub const SQLITE_STMTSTATUS_FULLSCAN_STEP: u16 = 1;
/// `BTREE_UNORDERED` (an `OP_OpenEphemeral` p5).
pub const BTREE_UNORDERED: u16 = 8;

/// What `sqlite3VdbeHalt` does with the changes of a statement inside a
/// transaction: keep them (`SAVEPOINT_RELEASE`), undo the statement alone
/// (`SAVEPOINT_ROLLBACK`), or roll back the whole transaction
/// (`sqlite3RollbackAll`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum HaltOp {
    Release,
    Rollback,
    RollbackAll,
}

/// [`HaltOp`] for a statement that ended with `err` (`None`: success) under
/// the conflict resolution `error_action` (`OE_*`), with or without a
/// statement journal. As `sqlite3VdbeHalt`: the special errors (NOMEM,
/// IOERR, INTERRUPT, FULL) roll the transaction back — NOMEM and FULL undo
/// just the statement when it has a statement journal; otherwise `OR FAIL`
/// keeps the statement's changes, `OR ROLLBACK` rolls the transaction
/// back, and `OR ABORT` (the default) undoes the statement (which, without
/// a statement journal, leaves whatever it wrote).
pub(crate) fn halt_op(
    err: Option<&crate::error::Error>,
    error_action: u8,
    stmt_journal: bool,
) -> HaltOp {
    let Some(e) = err else {
        return HaltOp::Release;
    };
    let msg = match e {
        crate::error::Error::Error(m) | crate::error::Error::ErrorAt(m, _) => m.as_str(),
        _ => "",
    };
    let nomem_full = msg == "out of memory" || msg == "database or disk is full";
    if nomem_full || msg == "interrupted" || matches!(e, crate::error::Error::Io(_)) {
        return if nomem_full && stmt_journal {
            HaltOp::Rollback
        } else {
            HaltOp::RollbackAll
        };
    }
    match error_action {
        crate::vm::schema::OE_FAIL => HaltOp::Release,
        crate::vm::schema::OE_ROLLBACK => HaltOp::RollbackAll,
        _ => HaltOp::Rollback,
    }
}
