//! `PRAGMA` (pragma.c `sqlite3Pragma`, with the `aPragmaName` table of the
//! generated pragma.h).
//!
//! The prologue is SQLite's: `sqlite3VdbeRunOnlyOnce`, `pParse->nMem = 2`,
//! the pragma lookup (an unknown pragma compiles to an empty program), and
//! `setPragmaResultColumnNames`. Ported cases:
//!
//! * `PragTyp_HEADER_VALUE` (`application_id`, `data_version`,
//!   `freelist_count`, `schema_version`, `user_version`);
//! * the schema introspection pragmas: `table_info` / `table_xinfo`,
//!   `index_list`, `index_info` / `index_xinfo`, `foreign_key_list`,
//!   `table_list`, `pragma_list`;
//! * `integrity_check` / `quick_check` and `foreign_key_check`, which visit
//!   the tables in `tblHash` order ([`sqlite_hash_order`] ports hash.c);
//! * `page_count`, `journal_mode` (query), `default_cache_size` (query);
//! * the pragmas whose program only returns a value the connection holds
//!   (`returnSingleInt` / `returnSingleText` / a list of
//!   `sqlite3VdbeMultiLoad` rows): the value is read from the connection by
//!   the router ([`DdlParse::pragma_rows`](super::ddl::DdlParse)), exactly
//!   where `sqlite3Pragma` reads `db` at compile time.
//!
//! Every other pragma (and every setter whose effect is on the connection)
//! returns `Unsupported`, which keeps it on the legacy engine.

use super::Parse;
use super::delete::{XN_EXPR, sqlite3_generate_index_key_part, sqlite3_resolve_part_idx_label};
use super::expr::{
    sqlite3_column_default, sqlite3_expr_code_get_column_of_table, sqlite3_expr_if_false,
    sqlite3_expr_if_true,
};
use crate::error::{Error, Result};
use crate::schema::ObjectType;
use crate::sql::ast::{self, Expr, Literal, UnaryOp};
use crate::value::Value;
use crate::vm::opcodes::*;
use crate::vm::schema::{
    COLFLAG_VIRTUAL, Index, OE_NONE, SQLITE_AFF_BLOB, SQLITE_AFF_NUMERIC, SQLITE_AFF_TEXT,
    TF_STRICT, Table,
};
use crate::vm::vdbe::P4;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// `PragFlg_NeedSchema`: force schema load before running.
const PRAGFLG_NEED_SCHEMA: u8 = 0x01;
/// `PragFlg_NoColumns`: `OP_ResultRow` called with zero columns.
const PRAGFLG_NO_COLUMNS: u8 = 0x02;
/// `PragFlg_NoColumns1`: zero columns if RHS argument is present.
const PRAGFLG_NO_COLUMNS1: u8 = 0x04;
/// `PragFlg_ReadOnly`: read-only HEADER_VALUE.
const PRAGFLG_READ_ONLY: u8 = 0x08;
/// `PragFlg_Result0`: acts as query when no argument.
const PRAGFLG_RESULT0: u8 = 0x10;
/// `PragFlg_Result1`: acts as query when has one argument.
const PRAGFLG_RESULT1: u8 = 0x20;
/// `PragFlg_SchemaOpt`: schema restricts name search if present.
const PRAGFLG_SCHEMA_OPT: u8 = 0x40;
/// `PragFlg_SchemaReq`: schema required - "main" is default.
const PRAGFLG_SCHEMA_REQ: u8 = 0x80;

/// `PragTyp_*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum PragTyp {
    AnalysisLimit,
    AutoVacuum,
    BusyTimeout,
    CacheSize,
    CacheSpill,
    CaseSensitiveLike,
    CollationList,
    CompileOptions,
    DatabaseList,
    DefaultCacheSize,
    Encoding,
    Flag,
    ForeignKeyCheck,
    ForeignKeyList,
    FunctionList,
    HardHeapLimit,
    HeaderValue,
    IncrementalVacuum,
    IndexInfo,
    IndexList,
    IntegrityCheck,
    JournalMode,
    JournalSizeLimit,
    LockingMode,
    MmapSize,
    ModuleList,
    Optimize,
    PageCount,
    PageSize,
    PragmaList,
    SecureDelete,
    ShrinkMemory,
    SoftHeapLimit,
    Synchronous,
    TableInfo,
    TableList,
    TempStore,
    TempStoreDirectory,
    Threads,
    WalAutocheckpoint,
    WalCheckpoint,
}

/// `struct PragmaName`.
#[derive(Debug)]
pub struct PragmaName {
    /// `zName`.
    pub z_name: &'static str,
    /// `ePragTyp`.
    pub e_prag_typ: PragTyp,
    /// `mPragFlg`.
    pub m_prag_flg: u8,
    /// `iPragCName`: start of the column names in `pragCName[]`.
    pub i_prag_cname: u8,
    /// `nPragCName`: number of column names (0: the pragma's own name).
    pub n_prag_cname: u8,
    /// `iArg`.
    pub i_arg: u64,
}

macro_rules! pragma_table {
    ($($name:literal, $typ:ident, $flg:expr, $ci:literal, $cn:literal, $arg:expr;)*) => {
        /// `aPragmaName` (pragma.h), for the oracle's build options.
        const A_PRAGMA_NAME: &[PragmaName] = &[
            $(PragmaName {
                z_name: $name,
                e_prag_typ: PragTyp::$typ,
                m_prag_flg: $flg,
                i_prag_cname: $ci,
                n_prag_cname: $cn,
                i_arg: $arg,
            },)*
        ];
    };
}

/// `pragCName`.
const PRAG_CNAME: &[&str] = &[
    "id",
    "seq",
    "table",
    "from",
    "to",
    "on_update",
    "on_delete",
    "match",
    "cid",
    "name",
    "type",
    "notnull",
    "dflt_value",
    "pk",
    "hidden",
    "name",
    "builtin",
    "type",
    "enc",
    "narg",
    "flags",
    "schema",
    "name",
    "type",
    "ncol",
    "wr",
    "strict",
    "seqno",
    "cid",
    "name",
    "desc",
    "coll",
    "key",
    "seq",
    "name",
    "unique",
    "origin",
    "partial",
    "tbl",
    "idx",
    "wdth",
    "hght",
    "flgs",
    "table",
    "rowid",
    "parent",
    "fkid",
    "busy",
    "log",
    "checkpointed",
    "seq",
    "name",
    "file",
    "database",
    "status",
    "cache_size",
    "timeout",
];

const R0: u8 = PRAGFLG_RESULT0;
const R1: u8 = PRAGFLG_RESULT1;
const NS: u8 = PRAGFLG_NEED_SCHEMA;
const NC: u8 = PRAGFLG_NO_COLUMNS;
const NC1: u8 = PRAGFLG_NO_COLUMNS1;
const RO: u8 = PRAGFLG_READ_ONLY;
const SO: u8 = PRAGFLG_SCHEMA_OPT;
const SR: u8 = PRAGFLG_SCHEMA_REQ;

pragma_table! {
    "analysis_limit", AnalysisLimit, R0, 0, 0, 0;
    "application_id", HeaderValue, NC1 | R0, 0, 0, 8;
    "auto_vacuum", AutoVacuum, NS | R0 | SR | NC1, 0, 0, 0;
    "automatic_index", Flag, R0 | NC1, 0, 0, 0x8000;
    "busy_timeout", BusyTimeout, R0, 56, 1, 0;
    "cache_size", CacheSize, NS | R0 | SR | NC1, 0, 0, 0;
    "cache_spill", CacheSpill, R0 | SR | NC1, 0, 0, 0;
    "case_sensitive_like", CaseSensitiveLike, NC, 0, 0, 0;
    "cell_size_check", Flag, R0 | NC1, 0, 0, 0x20_0000;
    "checkpoint_fullfsync", Flag, R0 | NC1, 0, 0, 0x10;
    "collation_list", CollationList, R0, 33, 2, 0;
    "compile_options", CompileOptions, R0, 0, 0, 0;
    "count_changes", Flag, R0 | NC1, 0, 0, 0x1_0000_0000;
    "data_version", HeaderValue, RO | R0, 0, 0, 15;
    "database_list", DatabaseList, R0, 50, 3, 0;
    "default_cache_size", DefaultCacheSize, NS | R0 | SR | NC1, 55, 1, 0;
    "defer_foreign_keys", Flag, R0 | NC1, 0, 0, 0x8_0000;
    "empty_result_callbacks", Flag, R0 | NC1, 0, 0, 0x100;
    "encoding", Encoding, R0 | NC1, 0, 0, 0;
    "foreign_key_check", ForeignKeyCheck, NS | R0 | R1 | SO, 43, 4, 0;
    "foreign_key_list", ForeignKeyList, NS | R1 | SO, 0, 8, 0;
    "foreign_keys", Flag, R0 | NC1, 0, 0, 0x4000;
    "freelist_count", HeaderValue, RO | R0, 0, 0, 0;
    "full_column_names", Flag, R0 | NC1, 0, 0, 0x4;
    "fullfsync", Flag, R0 | NC1, 0, 0, 0x8;
    "function_list", FunctionList, R0, 15, 6, 0;
    "hard_heap_limit", HardHeapLimit, R0, 0, 0, 0;
    "ignore_check_constraints", Flag, NC1, 0, 0, 0x200;
    "incremental_vacuum", IncrementalVacuum, NS | NC, 0, 0, 0;
    "index_info", IndexInfo, NS | R1 | SO, 27, 3, 0;
    "index_list", IndexList, NS | R1 | SO, 33, 5, 0;
    "index_xinfo", IndexInfo, NS | R1 | SO, 27, 6, 1;
    "integrity_check", IntegrityCheck, NS | R0 | R1 | SO, 0, 0, 0;
    "journal_mode", JournalMode, NS | R0 | SR, 0, 0, 0;
    "journal_size_limit", JournalSizeLimit, R0 | SR, 0, 0, 0;
    "legacy_alter_table", Flag, R0 | NC1, 0, 0, 0x400_0000;
    "locking_mode", LockingMode, R0 | SR, 0, 0, 0;
    "max_page_count", PageCount, NS | R0 | SR, 0, 0, 0;
    "mmap_size", MmapSize, 0, 0, 0, 0;
    "module_list", ModuleList, R0, 9, 1, 0;
    "optimize", Optimize, R1 | NS, 0, 0, 0;
    "page_count", PageCount, NS | R0 | SR, 0, 0, 0;
    "page_size", PageSize, R0 | SR | NC1, 0, 0, 0;
    "pragma_list", PragmaList, R0, 9, 1, 0;
    "query_only", Flag, R0 | NC1, 0, 0, 0x10_0000;
    "quick_check", IntegrityCheck, NS | R0 | R1 | SO, 0, 0, 0;
    "read_uncommitted", Flag, R0 | NC1, 0, 0, 0x4_0000_0000;
    "recursive_triggers", Flag, R0 | NC1, 0, 0, 0x2000;
    "reverse_unordered_selects", Flag, R0 | NC1, 0, 0, 0x1000;
    "schema_version", HeaderValue, NC1 | R0, 0, 0, 1;
    "secure_delete", SecureDelete, R0, 0, 0, 0;
    "short_column_names", Flag, R0 | NC1, 0, 0, 0x40;
    "shrink_memory", ShrinkMemory, NC, 0, 0, 0;
    "soft_heap_limit", SoftHeapLimit, R0, 0, 0, 0;
    "synchronous", Synchronous, NS | R0 | SR | NC1, 0, 0, 0;
    "table_info", TableInfo, NS | R1 | SO, 8, 6, 0;
    "table_list", TableList, NC1 | R1, 21, 6, 0;
    "table_xinfo", TableInfo, NS | R1 | SO, 8, 7, 1;
    "temp_store", TempStore, R0 | NC1, 0, 0, 0;
    "temp_store_directory", TempStoreDirectory, NC1, 0, 0, 0;
    "threads", Threads, R0, 0, 0, 0;
    "trusted_schema", Flag, R0 | NC1, 0, 0, 0x80;
    "user_version", HeaderValue, NC1 | R0, 0, 0, 6;
    "wal_autocheckpoint", WalAutocheckpoint, 0, 0, 0, 0;
    "wal_checkpoint", WalCheckpoint, NS, 47, 3, 0;
    "writable_schema", Flag, R0 | NC1, 0, 0, 0x0000_0001 | 0x0800_0000;
}

/// `pragCName[i..i + n]`: result column names of a pragma (virtual-table
/// area: the columns `pragmaVtabConnect` declares).
pub fn prag_cname(i: usize, n: usize) -> &'static [&'static str] {
    &PRAG_CNAME[i..i + n]
}

/// `PragFlg_Result0 | PragFlg_Result1 | PragFlg_SchemaOpt |
/// PragFlg_SchemaReq` of a pragma (virtual-table area).
pub fn prag_flags(pp: &PragmaName) -> (bool, bool, bool, bool) {
    (
        pp.m_prag_flg & PRAGFLG_RESULT0 != 0,
        pp.m_prag_flg & PRAGFLG_RESULT1 != 0,
        pp.m_prag_flg & PRAGFLG_SCHEMA_OPT != 0,
        pp.m_prag_flg & PRAGFLG_SCHEMA_REQ != 0,
    )
}

/// `pragmaLocate`: the table entry of `z_name` (case-insensitive).
pub fn pragma_locate(z_name: &str) -> Option<&'static PragmaName> {
    A_PRAGMA_NAME
        .iter()
        .find(|p| p.z_name.eq_ignore_ascii_case(z_name))
}

/// Whether the program of `PRAGMA name` (with or without an argument)
/// carries a value the connection holds at compile time: the router then
/// supplies the connection's answer in `DdlParse::pragma_rows`.
pub fn pragma_reads_connection(name: &str, has_arg: bool) -> bool {
    let Some(pp) = pragma_locate(name) else {
        return false;
    };
    !has_arg
        && matches!(
            pp.e_prag_typ,
            PragTyp::PageSize
                | PragTyp::SecureDelete
                | PragTyp::LockingMode
                | PragTyp::JournalSizeLimit
                | PragTyp::AutoVacuum
                | PragTyp::CacheSize
                | PragTyp::CacheSpill
                | PragTyp::TempStore
                | PragTyp::Synchronous
                | PragTyp::Flag
                | PragTyp::Encoding
                | PragTyp::BusyTimeout
                | PragTyp::SoftHeapLimit
                | PragTyp::HardHeapLimit
                | PragTyp::Threads
                | PragTyp::AnalysisLimit
                | PragTyp::WalAutocheckpoint
                | PragTyp::DatabaseList
                | PragTyp::CompileOptions
                | PragTyp::CollationList
        )
}

/// `BTREE_*` header-field numbers used here.
const BTREE_SCHEMA_VERSION: u64 = 1;
const BTREE_DEFAULT_CACHE_SIZE: i32 = 3;
/// `SQLITE_DEFAULT_CACHE_SIZE`.
const SQLITE_DEFAULT_CACHE_SIZE: i32 = -2000;
/// `SQLITE_INTEGRITY_CHECK_ERROR_MAX`.
const SQLITE_INTEGRITY_CHECK_ERROR_MAX: i32 = 100;
/// `OPFLAG_TYPEOFARG`.
const OPFLAG_TYPEOFARG: u16 = 0x80;
/// `SQLITE_JUMPIFNULL`.
const SQLITE_JUMPIFNULL: u8 = 0x10;

/// `sqlite3NameFromToken(pValue)` (or `-%T` after a minus sign): the text
/// of the pragma argument. `None` for shapes whose token text the AST does
/// not keep.
fn pragma_right(e: &Expr) -> Option<String> {
    match e {
        Expr::Column {
            schema: None,
            table: None,
            column,
            ..
        } => Some(column.clone()),
        Expr::Literal(Literal::Str(s)) => Some(s.clone()),
        Expr::Literal(Literal::Integer(n)) if *n >= 0 => Some(format!("{n}")),
        Expr::Literal(Literal::Boolean(b)) => Some(String::from(if *b { "true" } else { "false" })),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
        } => match &**expr {
            Expr::Literal(Literal::Integer(n)) if *n >= 0 => Some(format!("-{n}")),
            _ => None,
        },
        _ => None,
    }
}

/// The `P3` of `PRAGMA max_page_count = <e>`'s `OP_MaxPgcnt`
/// (`case PragTyp_PAGE_COUNT`): `sqlite3DecOrHexToI64` of the argument
/// text, clamped to `0..=0xfffffffe`; 0 (a query) when it is not an integer.
pub fn max_page_count_arg(e: &Expr) -> u32 {
    pragma_right(e).map_or(0, |z| max_page_count_of(&z))
}

/// [`max_page_count_arg`] over the argument text.
fn max_page_count_of(z: &str) -> u32 {
    // sqlite3DecOrHexToI64
    let x: Option<i64> = if let Some(h) = z.strip_prefix("0x").or_else(|| z.strip_prefix("0X")) {
        let h = h.trim_start_matches('0');
        (h.len() <= 16 && h.bytes().all(|c| c.is_ascii_hexdigit()))
            .then(|| u64::from_str_radix(if h.is_empty() { "0" } else { h }, 16).ok())
            .flatten()
            .map(|u| u as i64)
    } else {
        // sqlite3Atoi64: leading/trailing spaces, an optional sign, digits.
        let t = z.trim_matches(|c: char| c.is_ascii_whitespace());
        let digits = t.strip_prefix(['+', '-']).unwrap_or(t);
        (!digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()))
            .then(|| t.parse::<i64>().ok())
            .flatten()
    };
    match x {
        Some(x) if x < 0 => 0,
        Some(x) => x.min(0xffff_fffe) as u32,
        None => 0,
    }
}

/// `sqlite3GetInt32`: `z` as a 32-bit integer (an optional sign, decimal
/// digits, nothing else).
fn sqlite3_get_int32(z: &str) -> Option<i32> {
    let (neg, digits) = match z.as_bytes().first() {
        Some(b'-') => (true, &z[1..]),
        Some(b'+') => (false, &z[1..]),
        _ => (false, z),
    };
    let digits = digits.trim_start_matches('0');
    if !z
        .bytes()
        .skip(usize::from(neg || z.starts_with('+')))
        .all(|c| c.is_ascii_digit())
        || z.len() == usize::from(neg || z.starts_with('+'))
        || digits.len() > 11
    {
        return None;
    }
    let v: i64 = if digits.is_empty() {
        0
    } else {
        digits.parse().ok()?
    };
    let v = if neg { -v } else { v };
    i32::try_from(v).ok()
}

/// `sqlite3Atoi`.
fn sqlite3_atoi(z: &str) -> Option<i32> {
    sqlite3_get_int32(z)
}

/// One value of `sqlite3VdbeMultiLoad`: `OP_Integer`, or `OP_String8` /
/// `OP_Null`.
enum Load<'a> {
    I(i32),
    S(Option<&'a str>),
}

/// `sqlite3VdbeMultiLoad(v, iDest, …)`; with `result_row` (a type string
/// not ending in `X`), the trailing `OP_ResultRow`.
fn multi_load_x(p: &mut Parse, i_dest: i32, vals: &[Load], result_row: bool) {
    for (i, v) in vals.iter().enumerate() {
        let reg = i_dest + i as i32;
        match v {
            Load::I(n) => {
                p.v.add_op2(OP_Integer, *n, reg);
            }
            Load::S(Some(z)) => {
                p.v.add_op4_str(OP_String8, 0, reg, 0, z);
            }
            Load::S(None) => {
                p.v.add_op2(OP_Null, 0, reg);
            }
        }
    }
    if result_row {
        p.v.add_op2(OP_ResultRow, i_dest, vals.len() as i32);
    }
}

/// `sqlite3VdbeMultiLoad(v, iDest, …)` + the trailing `OP_ResultRow`.
fn multi_load(p: &mut Parse, i_dest: i32, vals: &[Load]) {
    multi_load_x(p, i_dest, vals, true);
}

/// `setPragmaResultColumnNames`.
fn set_pragma_result_column_names(p: &mut Parse, pp: &PragmaName) {
    let n = pp.n_prag_cname as usize;
    p.v.a_col_name = if n == 0 {
        alloc::vec![String::from(pp.z_name)]
    } else {
        let i = pp.i_prag_cname as usize;
        PRAG_CNAME[i..i + n]
            .iter()
            .map(|s| String::from(*s))
            .collect()
    };
}

/// `returnSingleInt`.
fn return_single_int(p: &mut Parse, value: i64) {
    p.v.add_int64(1, value);
    p.v.add_op2(OP_ResultRow, 1, 1);
}

/// `returnSingleText`.
fn return_single_text(p: &mut Parse, z: Option<&str>) {
    if let Some(z) = z {
        p.v.load_string(1, z);
        p.v.add_op2(OP_ResultRow, 1, 1);
    }
}

/// `sqlite3Pragma`.
pub fn sqlite3_pragma(p: &mut Parse, pr: &ast::Pragma) -> Result<()> {
    let unsupported = || Error::Unsupported("vm: PRAGMA not ported");
    // sqlite3TwoPartName.
    let i_db = match pr.schema.as_deref() {
        None => 0,
        Some(s) => match p.find_db_name(s) {
            Some(i) => i,
            None => {
                p.error_msg(alloc::format!("unknown database {s}"));
                return Ok(());
            }
        },
    };
    let has_id2 = pr.schema.is_some();
    // The pragmas that address another database.
    let other_db_ok = pragma_locate(&pr.name).is_some_and(|pp| {
        matches!(
            pp.e_prag_typ,
            PragTyp::HeaderValue
                | PragTyp::PageCount
                | PragTyp::TableInfo
                | PragTyp::IndexInfo
                | PragTyp::IndexList
                | PragTyp::ForeignKeyList
        )
    });
    if i_db != 0 && !other_db_ok {
        return Err(unsupported());
    }
    // `zDb = pId2->n>0 ? pDb->zDbSName : 0`.
    let z_db_name = has_id2.then(|| String::from(p.db_name(i_db)));
    let z_db_opt = z_db_name.as_deref();
    // (Only main's `zDb` is read by the other pragmas.)
    let z_db = has_id2.then_some("main");
    let z_right = match &pr.value {
        None => None,
        Some(v) => Some(pragma_right(v).ok_or_else(unsupported)?),
    };
    // sqlite3VdbeRunOnlyOnce
    p.v.add_op2(OP_Expire, 1, 1);
    p.n_mem = 2;
    let z_left = pr.name.clone();
    if !super::auth::auth_check(
        p,
        super::auth::action::PRAGMA,
        Some(&z_left),
        z_right.as_deref(),
        z_db_opt,
    )? {
        return Ok(());
    }
    // An unknown pragma is a no-op (sqlite3_file_control is not ported:
    // graphitesql's VFS handles no pragmas).
    let Some(pp) = pragma_locate(&pr.name) else {
        return Ok(());
    };
    if pp.m_prag_flg & PRAGFLG_NO_COLUMNS == 0
        && (pp.m_prag_flg & PRAGFLG_NO_COLUMNS1 == 0 || z_right.is_none())
    {
        set_pragma_result_column_names(p, pp);
    }
    let z_right = z_right.as_deref();
    match pp.e_prag_typ {
        PragTyp::HeaderValue => pragma_header_value(p, pp, z_right, i_db),
        PragTyp::TableInfo => match z_right {
            Some(z) => pragma_table_info(p, z, z_db_opt, pp.i_arg != 0),
            None => Ok(()),
        },
        PragTyp::IndexInfo => match z_right {
            Some(z) => pragma_index_info(p, z, z_db_opt, pp.i_arg != 0),
            None => Ok(()),
        },
        PragTyp::IndexList => match z_right {
            Some(z) => pragma_index_list(p, z, z_db_opt),
            None => Ok(()),
        },
        PragTyp::ForeignKeyList => match z_right {
            Some(z) => pragma_foreign_key_list(p, z, z_db_opt),
            None => Ok(()),
        },
        PragTyp::PragmaList => {
            for pn in A_PRAGMA_NAME {
                multi_load(p, 1, &[Load::S(Some(pn.z_name))]);
            }
            Ok(())
        }
        PragTyp::TableList => pragma_table_list(p, z_db, z_right),
        PragTyp::PageCount => {
            p.code_verify_schema(i_db);
            p.n_mem += 1;
            let i_reg = p.n_mem;
            if pr.name.as_bytes()[0].eq_ignore_ascii_case(&b'p') {
                p.v.add_op2(OP_Pagecount, i_db, i_reg);
            } else {
                let x = z_right.map_or(0, max_page_count_of);
                p.v.add_op3(OP_MaxPgcnt, i_db, i_reg, x as i32);
            }
            p.v.add_op2(OP_ResultRow, i_reg, 1);
            Ok(())
        }
        PragTyp::DefaultCacheSize => {
            if z_right.is_some() {
                return Err(unsupported());
            }
            // getCacheSize (sqlite3VdbeAddOpList: no comments).
            p.n_mem += 2;
            let base = p.v.current_addr();
            p.v.add_op2(OP_Transaction, i_db, 0);
            p.v.add_op3(OP_ReadCookie, i_db, 1, BTREE_DEFAULT_CACHE_SIZE);
            p.v.add_op2(OP_IfPos, 1, base + 8);
            p.v.add_op2(OP_Integer, 0, 2);
            p.v.add_op3(OP_Subtract, 1, 2, 1);
            p.v.add_op2(OP_IfPos, 1, base + 8);
            p.v.add_op2(OP_Integer, SQLITE_DEFAULT_CACHE_SIZE, 1);
            p.v.add_op0(OP_Noop);
            p.v.add_op2(OP_ResultRow, 1, 1);
            for a in base..p.v.current_addr() {
                p.v.get_op(a).comment = None;
            }
            Ok(())
        }
        PragTyp::JournalMode => {
            // PAGER_JOURNALMODE_QUERY, or the index of the named mode.
            const MODES: [&str; 6] = ["delete", "persist", "off", "truncate", "memory", "wal"];
            let e_mode = match z_right {
                None => -1,
                Some(z) => {
                    let n = z.len();
                    match MODES.iter().position(|m| {
                        m.len() >= n && m.as_bytes()[..n].eq_ignore_ascii_case(z.as_bytes())
                    }) {
                        // `SQLITE_Defensive` (OFF becomes a query) is not
                        // modelled.
                        Some(2) => return Err(unsupported()),
                        Some(i) => i as i32,
                        None => -1,
                    }
                }
            };
            // Only `main` is open (`db->nDb == 1` here): a query, `main.`, or
            // the unqualified change of every database all code one
            // OP_JournalMode on database 0. The mode change itself is the
            // connection's (`OP_JournalMode` declines it at run time).
            p.v.add_op3(OP_JournalMode, 0, 1, e_mode);
            p.v.add_op2(OP_ResultRow, 1, 1);
            Ok(())
        }
        PragTyp::IntegrityCheck => pragma_integrity_check(p, pr, has_id2, z_right),
        PragTyp::ForeignKeyCheck => pragma_foreign_key_check(p, z_right),
        _ if pragma_reads_connection(pp.z_name, z_right.is_some()) => {
            pragma_connection_value(p, pp)
        }
        _ => Err(unsupported()),
    }
}

/// The pragmas whose program returns what the connection holds: the rows
/// the router read from it (`DdlParse::pragma_rows`).
fn pragma_connection_value(p: &mut Parse, pp: &PragmaName) -> Result<()> {
    let rows = p
        .ddl
        .pragma_rows
        .clone()
        .ok_or(Error::Unsupported("vm: pragma value not supplied"))?;
    let text = |v: &Value| match v {
        Value::Text(t) => Some(String::from_utf8_lossy(t.as_bytes()).into_owned()),
        _ => None,
    };
    match pp.e_prag_typ {
        PragTyp::CompileOptions => {
            p.n_mem = 1;
            for r in &rows {
                let z = r
                    .first()
                    .and_then(text)
                    .ok_or(Error::Unsupported("vm: option"))?;
                p.v.load_string(1, &z);
                p.v.add_op2(OP_ResultRow, 1, 1);
            }
            // sqlite3VdbeReusable
            p.v.change_opcode(1, OP_Noop);
        }
        PragTyp::CollationList | PragTyp::DatabaseList => {
            p.n_mem = if pp.e_prag_typ == PragTyp::CollationList {
                2
            } else {
                3
            };
            for r in &rows {
                let owned: Vec<Option<String>> = r.iter().map(text).collect();
                let mut vals = Vec::new();
                for (v, t) in r.iter().zip(&owned) {
                    vals.push(match v {
                        Value::Integer(n) => {
                            Load::I(i32::try_from(*n).map_err(|_| Error::Unsupported("vm: value"))?)
                        }
                        Value::Null => Load::S(None),
                        Value::Text(_) => Load::S(t.as_deref()),
                        _ => return Err(Error::Unsupported("vm: pragma row value")),
                    });
                }
                multi_load(p, 1, &vals);
            }
        }
        PragTyp::Encoding | PragTyp::LockingMode => {
            let z = rows
                .first()
                .and_then(|r| r.first())
                .and_then(text)
                .ok_or(Error::Unsupported("vm: pragma value"))?;
            return_single_text(p, Some(&z));
        }
        _ => {
            let [row] = rows.as_slice() else {
                return Err(Error::Unsupported("vm: pragma value"));
            };
            let Some(Value::Integer(n)) = row.first() else {
                return Err(Error::Unsupported("vm: pragma value"));
            };
            if pp.e_prag_typ == PragTyp::Flag {
                // setPragmaResultColumnNames (again) + returnSingleInt.
                set_pragma_result_column_names(p, pp);
            }
            return_single_int(p, *n);
        }
    }
    Ok(())
}

/// `case PragTyp_HEADER_VALUE`.
fn pragma_header_value(
    p: &mut Parse,
    pp: &PragmaName,
    z_right: Option<&str>,
    i_db: i32,
) -> Result<()> {
    let unsupported = || Error::Unsupported("vm: PRAGMA header value shape");
    let i_cookie = pp.i_arg as i32;
    match z_right {
        Some(z) if pp.m_prag_flg & PRAGFLG_READ_ONLY == 0 => {
            // Writing schema_version also changes how the connection
            // reloads its catalog: left to the legacy engine.
            if pp.i_arg == BTREE_SCHEMA_VERSION {
                return Err(unsupported());
            }
            let n = sqlite3_atoi(z).ok_or_else(unsupported)?;
            p.v.add_op2(OP_Transaction, i_db, 1);
            p.v.add_op3(OP_SetCookie, i_db, i_cookie, n);
            p.v.change_p5(1);
        }
        // A value on a read-only header pragma is ignored by SQLite but
        // still parsed; keep the odd shape on the legacy engine.
        Some(_) => return Err(unsupported()),
        None => {
            p.v.add_op2(OP_Transaction, i_db, 0);
            p.v.add_op3(OP_ReadCookie, i_db, 1, i_cookie);
            p.v.add_op2(OP_ResultRow, 1, 1);
            // sqlite3VdbeReusable
            p.v.change_opcode(1, OP_Noop);
        }
    }
    Ok(())
}

/// `sqlite3LocateTable(pParse, LOCATE_NOERR, z, zDb)` for the pragmas:
/// `Ok(None)` for a missing table; `Unsupported` for an object the VM
/// schema does not model (views, virtual tables, the catalog tables).
/// Whether `name` is an eponymous virtual table (usable without
/// `CREATE VIRTUAL TABLE`).
fn is_eponymous_vtab(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    matches!(
        l.as_str(),
        "dbstat" | "json_each" | "json_tree" | "jsonb_each" | "jsonb_tree" | "generate_series"
    ) || l.starts_with("pragma_")
}

fn locate_table_noerr(p: &Parse, z: &str, z_db: Option<&str>) -> Result<Option<Rc<Table>>> {
    let order = p.db_search_order(z_db);
    for &i in &order {
        let s = p.db_schema(i);
        if let Some(t) = s.find_table(z) {
            return Ok(Some(Rc::clone(t)));
        }
        if s.has_unported(z) {
            return Err(Error::Unsupported("vm: PRAGMA on an unmodelled table"));
        }
    }
    match () {
        _ if z.len() >= 7 && z[..7].eq_ignore_ascii_case("sqlite_") => {
            Err(Error::Unsupported("vm: PRAGMA on an unmodelled table"))
        }
        // An eponymous virtual table (`dbstat`, `json_each`, `pragma_*`, …),
        // which the VM's catalog does not model.
        _ if is_eponymous_vtab(z) => Err(Error::Unsupported(
            "vm: PRAGMA on an eponymous virtual table",
        )),
        _ => Ok(None),
    }
}

/// `case PragTyp_TABLE_INFO` (`table_info`, and `table_xinfo` when
/// `xinfo`).
fn pragma_table_info(p: &mut Parse, z_right: &str, z_db: Option<&str>, xinfo: bool) -> Result<()> {
    use crate::vm::schema::{COLFLAG_GENERATED, COLFLAG_HIDDEN, COLFLAG_PRIMKEY};
    let unsupported = || Error::Unsupported("vm: PRAGMA table_info shape not ported");
    let tab = locate_table_noerr(p, z_right, z_db)?;
    // Generated / hidden columns are the legacy engine's.
    if tab.as_ref().is_some_and(|t| {
        t.a_col
            .iter()
            .any(|c| c.col_flags & (COLFLAG_HIDDEN | COLFLAG_GENERATED) != 0)
    }) {
        return Err(unsupported());
    }
    super::ddl::sqlite3_code_verify_named_schema(p, z_db);
    let Some(tab) = tab else {
        return Ok(());
    };
    let pk = tab.p_index.iter().find(|ix| ix.is_primary_key()).cloned();
    p.n_mem = 7;
    for (i, col) in tab.a_col.iter().enumerate() {
        let k = if col.col_flags & COLFLAG_PRIMKEY == 0 {
            0
        } else if let Some(pk) = &pk {
            let mut k = 1;
            while k <= tab.a_col.len() && pk.ai_column.get(k - 1).copied() != Some(i as i16) {
                k += 1;
            }
            k as i32
        } else {
            1
        };
        let mut vals = alloc::vec![
            Load::I(i as i32),
            Load::S(Some(&col.name)),
            Load::S(Some(column_type(col.z_type.as_deref()))),
            Load::I(i32::from(col.not_null != OE_NONE)),
            Load::S(col.default_text.as_deref()),
            Load::I(k),
        ];
        if xinfo {
            vals.push(Load::I(0));
        }
        multi_load(p, 1, &vals);
    }
    Ok(())
}

/// `sqlite3ColumnType(pCol, "")`: a declared type that is one of the
/// standard (STRICT) type names is kept in its canonical spelling.
fn column_type(z: Option<&str>) -> &str {
    match z {
        None => "",
        Some(z) => SQLITE_STD_TYPE
            .iter()
            .find(|s| s.eq_ignore_ascii_case(z))
            .copied()
            .unwrap_or(z),
    }
}

/// `sqlite3StdType`.
const SQLITE_STD_TYPE: [&str; 6] = ["ANY", "BLOB", "INT", "INTEGER", "REAL", "TEXT"];

/// `pCol->eCType` of a STRICT table's column (`COLTYPE_*`, 0 = custom).
fn col_e_ctype(z: Option<&str>) -> usize {
    z.and_then(|z| {
        SQLITE_STD_TYPE
            .iter()
            .position(|s| s.eq_ignore_ascii_case(z))
    })
    .map_or(0, |i| i + 1)
}

/// `sqlite3FindIndex` (main database), over the indexes the VM models.
/// `Unsupported` when the name is an index the VM schema does not model.
fn find_index(p: &Parse, z: &str, z_db: Option<&str>) -> Result<Option<(Rc<Table>, Rc<Index>)>> {
    for i in p.db_search_order(z_db) {
        for t in &p.db_schema(i).tables {
            if let Some(ix) = t.p_index.iter().find(|ix| ix.name.eq_ignore_ascii_case(z)) {
                return Ok(Some((Rc::clone(t), Rc::clone(ix))));
            }
        }
        if super::ddl::db_objects(p, i)
            .iter()
            .any(|o| o.obj_type == ObjectType::Index && o.name.eq_ignore_ascii_case(z))
        {
            return Err(Error::Unsupported("vm: index not modelled"));
        }
    }
    Ok(None)
}

/// `case PragTyp_INDEX_INFO` (`index_info`, and `index_xinfo` when
/// `xinfo`).
fn pragma_index_info(p: &mut Parse, z_right: &str, z_db: Option<&str>, xinfo: bool) -> Result<()> {
    let found = match find_index(p, z_right, z_db)? {
        Some(x) => Some(x),
        None => match locate_table_noerr(p, z_right, z_db)? {
            Some(t) if !t.has_rowid() => {
                let pk = t
                    .pk_index()
                    .cloned()
                    .ok_or(Error::Unsupported("vm: WITHOUT ROWID without PK"))?;
                Some((t, pk))
            }
            _ => None,
        },
    };
    let Some((tab, idx)) = found else {
        return Ok(());
    };
    let mx = if xinfo {
        p.n_mem = 6;
        idx.n_column
    } else {
        p.n_mem = 3;
        idx.n_key_col
    } as usize;
    p.code_verify_schema(tab.i_db.max(0));
    for i in 0..mx {
        let cnum = idx.ai_column[i];
        let name = (cnum >= 0).then(|| tab.a_col[cnum as usize].name.clone());
        multi_load_x(
            p,
            1,
            &[
                Load::I(i as i32),
                Load::I(cnum.into()),
                Load::S(name.as_deref()),
            ],
            false,
        );
        if xinfo {
            multi_load_x(
                p,
                4,
                &[
                    Load::I(idx.a_sort_order[i].into()),
                    Load::S(Some(idx.coll_name(i))),
                    Load::I(i32::from(i < idx.n_key_col as usize)),
                ],
                false,
            );
        }
        let n = p.n_mem;
        p.v.add_op2(OP_ResultRow, 1, n);
    }
    Ok(())
}

/// `case PragTyp_INDEX_LIST`.
fn pragma_index_list(p: &mut Parse, z_right: &str, z_db: Option<&str>) -> Result<()> {
    // sqlite3FindTable (no error for a missing table).
    let Some(tab) = locate_table_noerr(p, z_right, z_db)? else {
        return Ok(());
    };
    p.n_mem = 5;
    p.code_verify_schema(tab.i_db.max(0));
    for (i, ix) in tab.p_index.iter().enumerate() {
        const AZ_ORIGIN: [&str; 3] = ["c", "u", "pk"];
        multi_load(
            p,
            1,
            &[
                Load::I(i as i32),
                Load::S(Some(&ix.name)),
                Load::I(i32::from(ix.is_unique())),
                Load::S(Some(AZ_ORIGIN[ix.idx_type as usize])),
                Load::I(i32::from(ix.p_part_idx_where.is_some())),
            ],
        );
    }
    Ok(())
}

/// `actionName`.
fn action_name(action: u8) -> &'static str {
    use crate::vm::schema::{OE_CASCADE, OE_RESTRICT, OE_SETDFLT, OE_SETNULL};
    match action {
        OE_SETNULL => "SET NULL",
        OE_SETDFLT => "SET DEFAULT",
        OE_CASCADE => "CASCADE",
        OE_RESTRICT => "RESTRICT",
        _ => "NO ACTION",
    }
}

/// `case PragTyp_FOREIGN_KEY_LIST`.
fn pragma_foreign_key_list(p: &mut Parse, z_right: &str, z_db: Option<&str>) -> Result<()> {
    let Some(tab) = locate_table_noerr(p, z_right, z_db)? else {
        return Ok(());
    };
    if tab.p_fkey.is_empty() {
        return Ok(());
    }
    p.n_mem = 8;
    p.code_verify_schema(tab.i_db.max(0));
    for (i, fk) in tab.p_fkey.iter().enumerate() {
        for j in 0..fk.child_cols.len() {
            let i_from = tab
                .column_index(&fk.child_cols[j])
                .ok_or(Error::Unsupported("vm: foreign key column"))?;
            let from = tab.a_col[i_from].name.clone();
            multi_load(
                p,
                1,
                &[
                    Load::I(i as i32),
                    Load::I(j as i32),
                    Load::S(Some(&fk.z_to)),
                    Load::S(Some(&from)),
                    Load::S(fk.parent_cols.get(j).map(String::as_str)),
                    Load::S(Some(action_name(fk.a_action[1]))),
                    Load::S(Some(action_name(fk.a_action[0]))),
                    Load::S(Some("NONE")),
                ],
            );
        }
    }
    Ok(())
}

/// `strHash` (hash.c).
fn str_hash(z: &str) -> u32 {
    let mut h: u32 = 0;
    for &c in z.as_bytes() {
        h = h.wrapping_add(u32::from(0xdf & c));
        h = h.wrapping_mul(0x9e37_79b1);
    }
    h
}

/// `PRAGMA collation_list`'s names: the `db->aCollSeq` hash order of the
/// collations `openDatabase` registers (`BINARY`, `NOCASE`, `RTRIM`).
pub fn collation_list_names() -> Vec<&'static str> {
    const BUILTIN: [&str; 3] = ["BINARY", "NOCASE", "RTRIM"];
    sqlite_hash_order(&BUILTIN)
        .into_iter()
        .map(|i| BUILTIN[i])
        .collect()
}

/// The iteration order (`sqliteHashFirst` / `sqliteHashNext`) of a hash.c
/// `Hash` into which `keys` were inserted in order: indexes into `keys`.
pub fn sqlite_hash_order(keys: &[&str]) -> Vec<usize> {
    struct H {
        h: Vec<u32>,
        next: Vec<Option<usize>>,
        prev: Vec<Option<usize>>,
        first: Option<usize>,
        /// `ht[]`: (count, chain).
        ht: Vec<(u32, Option<usize>)>,
    }
    impl H {
        fn insert_element(&mut self, entry: Option<usize>, new: usize) {
            let head = match entry {
                Some(b) => {
                    let head = if self.ht[b].0 != 0 {
                        self.ht[b].1
                    } else {
                        None
                    };
                    self.ht[b].0 += 1;
                    self.ht[b].1 = Some(new);
                    head
                }
                None => None,
            };
            match head {
                Some(hd) => {
                    self.next[new] = Some(hd);
                    self.prev[new] = self.prev[hd];
                    match self.prev[hd] {
                        Some(pv) => self.next[pv] = Some(new),
                        None => self.first = Some(new),
                    }
                    self.prev[hd] = Some(new);
                }
                None => {
                    self.next[new] = self.first;
                    if let Some(f) = self.first {
                        self.prev[f] = Some(new);
                    }
                    self.prev[new] = None;
                    self.first = Some(new);
                }
            }
        }
        fn rehash(&mut self, mut new_size: usize) {
            // SQLITE_MALLOC_SOFT_LIMIT (1024) / sizeof(struct _ht) (16).
            if new_size * 16 > 1024 {
                new_size = 1024 / 16;
            }
            if new_size == self.ht.len() {
                return;
            }
            self.ht = alloc::vec![(0, None); new_size];
            let mut elem = self.first.take();
            while let Some(e) = elem {
                elem = self.next[e];
                let b = self.h[e] as usize % new_size;
                self.insert_element(Some(b), e);
            }
        }
    }
    let n = keys.len();
    let mut hs = H {
        h: keys.iter().map(|k| str_hash(k)).collect(),
        next: alloc::vec![None; n],
        prev: alloc::vec![None; n],
        first: None,
        ht: Vec::new(),
    };
    for i in 0..n {
        let count = i + 1;
        if count >= 5 && count > 2 * hs.ht.len() {
            hs.rehash(count * 3);
        }
        let entry = (!hs.ht.is_empty()).then(|| hs.h[i] as usize % hs.ht.len());
        hs.insert_element(entry, i);
    }
    let mut out = Vec::with_capacity(n);
    let mut e = hs.first;
    while let Some(i) = e {
        out.push(i);
        e = hs.next[i];
    }
    out
}

/// An entry of `db->aDb[iDb].pSchema->tblHash`.
#[derive(Clone)]
pub(super) enum HashTab {
    /// An ordinary table the VM schema models.
    Table(Rc<Table>),
    /// A view (only its name and `nCol` are used).
    View(String),
    /// A virtual table of a module the VM implements (it "has a rowid"
    /// and a zero root page, like a view).
    Vtab(Rc<Table>),
}

impl HashTab {
    fn name(&self) -> &str {
        match self {
            HashTab::Table(t) | HashTab::Vtab(t) => &t.name,
            HashTab::View(n) => n,
        }
    }
}

/// The schema table of database `i_db` (`sqlite_master` /
/// `sqlite_temp_master`), as `sqlite3InitOne` defines it.
fn schema_table(i_db: i32) -> Result<Table> {
    let name = if i_db == 1 {
        "sqlite_temp_master"
    } else {
        "sqlite_master"
    };
    let def =
        format!("CREATE TABLE {name}(type text,name text,tbl_name text,rootpage int,sql text)");
    match crate::sql::parse_one(&def)? {
        ast::Statement::CreateTable(ct) => {
            let mut t = crate::vm::schema::start_table(&ct, 1)
                .ok_or(Error::Unsupported("vm: schema table"))?;
            t.i_db = i_db;
            Ok(t)
        }
        _ => Err(Error::Unsupported("vm: schema table")),
    }
}

/// `tblHash` of database `i_db`, in hash iteration order, as a fresh
/// connection loads it (`sqlite3InitOne`: the schema table first, then
/// every table and view in `sqlite_schema` rowid order). `Unsupported`
/// when the main schema holds a table the VM does not model (virtual
/// tables included).
pub(super) fn tbl_hash(p: &Parse, i_db: i32) -> Result<Vec<HashTab>> {
    let mut list = alloc::vec![HashTab::Table(Rc::new(schema_table(i_db)?))];
    if i_db == 0 {
        for o in &p.ddl.objects {
            match o.obj_type {
                ObjectType::Table => match p.schema.find_table(&o.name) {
                    Some(t) => list.push(HashTab::Table(Rc::clone(t))),
                    None => {
                        let t = p
                            .schema
                            .find_vtab(&o.name)
                            .ok_or(Error::Unsupported("vm: table not modelled"))?;
                        list.push(HashTab::Vtab(Rc::clone(t)));
                    }
                },
                ObjectType::View => list.push(HashTab::View(o.name.clone())),
                _ => {}
            }
        }
        // Every index of the catalog must be modelled too.
        for o in p
            .ddl
            .objects
            .iter()
            .filter(|o| o.obj_type == ObjectType::Index)
        {
            if !list.iter().any(|t| match t {
                HashTab::Table(t) => t
                    .p_index
                    .iter()
                    .any(|ix| ix.name.eq_ignore_ascii_case(&o.name)),
                HashTab::View(_) | HashTab::Vtab(_) => false,
            }) {
                return Err(Error::Unsupported("vm: index not modelled"));
            }
        }
    }
    let names: Vec<&str> = list.iter().map(HashTab::name).collect();
    let order = sqlite_hash_order(&names);
    Ok(order.into_iter().map(|i| list[i].clone()).collect())
}

/// `sqlite3PreferredTableName`.
fn preferred_table_name(z: &str) -> &str {
    if z.eq_ignore_ascii_case("sqlite_master") {
        "sqlite_schema"
    } else if z.eq_ignore_ascii_case("sqlite_temp_master") {
        "sqlite_temp_schema"
    } else {
        z
    }
}

/// `case PragTyp_TABLE_LIST`.
fn pragma_table_list(p: &mut Parse, z_db: Option<&str>, z_right: Option<&str>) -> Result<()> {
    use crate::vm::schema::TF_WITHOUT_ROWID;
    p.n_mem = 6;
    // sqlite3CodeVerifyNamedSchema: every open database (TEMP is closed).
    p.code_verify_schema(0);
    for (ii, z_db_name) in [(0, "main"), (1, "temp")] {
        if z_db.is_some_and(|z| !z.eq_ignore_ascii_case(z_db_name)) {
            continue;
        }
        for t in tbl_hash(p, ii)? {
            if z_right.is_some_and(|z| !z.eq_ignore_ascii_case(t.name())) {
                continue;
            }
            // A view's nCol needs its SELECT compiled (not ported here).
            let HashTab::Table(tab) = t else {
                return Err(Error::Unsupported("vm: table_list of a view"));
            };
            multi_load(
                p,
                1,
                &[
                    Load::S(Some(z_db_name)),
                    Load::S(Some(preferred_table_name(&tab.name))),
                    Load::S(Some("table")),
                    Load::I(tab.n_col()),
                    Load::I(i32::from(tab.tab_flags & TF_WITHOUT_ROWID != 0)),
                    Load::I(i32::from(tab.tab_flags & TF_STRICT != 0)),
                ],
            );
        }
    }
    Ok(())
}

/// The parent of one foreign key in `PRAGMA foreign_key_check`: the table
/// (`None` when missing), its index (`None`: the rowid) and `aiCols`.
type FkParent = (Option<Rc<Table>>, Option<Rc<Index>>, Option<Vec<i32>>);

/// `case PragTyp_FOREIGN_KEY_CHECK`.
fn pragma_foreign_key_check(p: &mut Parse, z_right: Option<&str>) -> Result<()> {
    use super::build::{
        sqlite3_index_affinity_str, sqlite3_open_table, sqlite3_vdbe_set_p4_key_info,
    };
    use super::fkey::sqlite3_fk_locate_index;
    let i_db = 0;
    let reg_result = p.n_mem + 1;
    p.n_mem += 4;
    p.n_mem += 1;
    let reg_row = p.n_mem;
    let tables: Vec<Rc<Table>> = match z_right {
        Some(z) => match locate_table_noerr(p, z, None)? {
            Some(t) => alloc::vec![t],
            None => return Err(Error::Error(format!("no such table: {z}"))),
        },
        None => tbl_hash(p, i_db)?
            .into_iter()
            .filter_map(|t| match t {
                HashTab::Table(t) => Some(t),
                HashTab::View(_) | HashTab::Vtab(_) => None,
            })
            .collect(),
    };
    for tab in tables {
        if tab.p_fkey.is_empty() {
            continue;
        }
        p.code_verify_schema(i_db);
        p.touch_register(tab.n_col() + reg_row);
        sqlite3_open_table(p, 0, i_db, &tab, OP_OpenRead);
        p.v.load_string(reg_result, &tab.name);
        let mut parents: Vec<FkParent> = Vec::new();
        for (k, fk) in tab.p_fkey.iter().enumerate() {
            let i = k as i32 + 1;
            let Some(parent) = p.schema.find_table(&fk.z_to).cloned() else {
                if p.schema.has_unported(&fk.z_to) {
                    return Err(Error::Unsupported("vm: FK parent not modelled"));
                }
                parents.push((None, None, None));
                continue;
            };
            match sqlite3_fk_locate_index(p, &parent, fk, true)? {
                Some((idx, ai_cols)) => {
                    match &idx {
                        None => sqlite3_open_table(p, i, i_db, &parent, OP_OpenRead),
                        Some(ix) => {
                            p.v.add_op3(OP_OpenRead, i, ix.tnum as i32, i_db);
                            sqlite3_vdbe_set_p4_key_info(p, ix)?;
                        }
                    }
                    parents.push((Some(parent), idx, ai_cols));
                }
                // "foreign key mismatch": the legacy engine reports it.
                None => return Err(Error::Unsupported("vm: foreign key mismatch")),
            }
        }
        let n_fk = tab.p_fkey.len() as i32;
        if p.n_tab < n_fk + 1 {
            p.n_tab = n_fk + 1;
        }
        let addr_top = p.v.add_op1(OP_Rewind, 0);
        for (k, fk) in tab.p_fkey.iter().enumerate() {
            let i = k as i32 + 1;
            let (parent, idx, ai_cols) = &parents[k];
            let addr_ok = p.make_label();
            let n_col = fk.child_cols.len() as i32;
            p.touch_register(reg_row + n_col);
            for j in 0..n_col as usize {
                let i_col = match ai_cols {
                    Some(a) => a[j],
                    None => tab
                        .column_index(&fk.child_cols[j])
                        .ok_or(Error::Unsupported("vm: foreign key column"))?
                        as i32,
                };
                sqlite3_expr_code_get_column_of_table(p, &tab, 0, i_col, reg_row + j as i32)?;
                p.v.add_op2(OP_IsNull, reg_row + j as i32, addr_ok);
            }
            if let Some(ix) = idx {
                let parent = parent.as_ref().expect("parent of an index");
                let mut aff = sqlite3_index_affinity_str(parent, ix);
                aff.truncate(n_col as usize);
                p.v.add_op4(OP_Affinity, reg_row, n_col, 0, P4::Dynamic(aff));
                p.v.add_op4_int(OP_Found, i, addr_ok, reg_row, n_col);
            } else if parent.is_some() {
                let jmp = p.v.current_addr() + 2;
                p.v.add_op3(OP_SeekRowid, i, jmp, reg_row);
                p.v.goto(addr_ok);
            }
            if tab.has_rowid() {
                p.v.add_op2(OP_Rowid, 0, reg_result + 1);
            } else {
                p.v.add_op2(OP_Null, 0, reg_result + 1);
            }
            multi_load_x(
                p,
                reg_result + 2,
                &[Load::S(Some(&fk.z_to)), Load::I(i - 1)],
                false,
            );
            p.v.add_op2(OP_ResultRow, reg_result, 4);
            p.resolve_label(addr_ok);
        }
        p.v.add_op2(OP_Next, 0, addr_top + 1);
        p.v.jump_here(addr_top);
    }
    Ok(())
}

/// `integrityCheckResultRow`.
fn integrity_check_result_row(p: &mut Parse, i_cur: i32, i_col: i32) -> i32 {
    p.v.add_op2(OP_ResultRow, 3, 1);
    let here = p.v.current_addr();
    let addr = p.v.add_op3(OP_IfPos, 1, here + 2, 1);
    p.v.add_op0(OP_Halt);
    if i_col >= 0 {
        p.v.add_op3(OP_Column, i_cur, i_col, 3);
        sqlite3_vdbe_typeof_column(p, 3);
    }
    addr
}

/// `sqlite3VdbeTypeofColumn`.
fn sqlite3_vdbe_typeof_column(p: &mut Parse, i_dest: i32) {
    let op = p.v.get_last_op();
    if op.p3 == i_dest && op.opcode == OP_Column {
        op.p5 |= OPFLAG_TYPEOFARG;
    }
}

/// `sqlite3OpenTableAndIndices(pParse, pTab, OP_OpenRead, 0, 1, 0, …)` on
/// database `i_db`: returns `(iDataCur, iIdxCur)`.
fn open_table_and_indices(p: &mut Parse, tab: &Table, i_db: i32) -> Result<(i32, i32)> {
    let mut i_base = 1;
    let mut i_data_cur = i_base;
    i_base += 1;
    if tab.has_rowid() {
        p.v.add_op4_int(
            OP_OpenRead,
            i_data_cur,
            tab.tnum as i32,
            i_db,
            tab.n_nv_col(),
        );
        p.v.comment(tab.name.clone());
    }
    let i_idx_cur = i_base;
    for ix in &tab.p_index {
        let c = i_base;
        i_base += 1;
        if ix.is_primary_key() && !tab.has_rowid() {
            i_data_cur = c;
        }
        p.v.add_op3(OP_OpenRead, c, ix.tnum as i32, i_db);
        super::build::sqlite3_vdbe_set_p4_key_info(p, ix)?;
        p.v.comment(ix.name.clone());
    }
    if i_base > p.n_tab {
        p.n_tab = i_base;
    }
    Ok((i_data_cur, i_idx_cur))
}

/// `sqlite3ValueFromExpr` of a column's `DEFAULT` (or generated
/// expression), as its `sqlite3_value_type` (`SQLITE_NULL` when no value
/// can be computed at compile time).
fn default_value_type(tab: &Table, j: usize) -> Result<i32> {
    use crate::vm::vdbe::mem::{MEM_INT, MEM_NULL, MEM_REAL, MEM_STR, Mem};
    let col = &tab.a_col[j];
    let d = match &col.generated {
        Some(g) => super::generated::gen_value_expr(g),
        None => col.default.as_ref(),
    };
    let Some(mut e) = d else {
        return Ok(5);
    };
    while let Expr::Paren(inner) = e {
        e = inner;
    }
    let (lit, neg) = match e {
        Expr::Literal(l) => (l, false),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
        } => match &**expr {
            Expr::Literal(l @ (Literal::Integer(_) | Literal::Real(_))) => (l, true),
            _ => return Err(Error::Unsupported("vm: non-literal DEFAULT")),
        },
        _ => return Err(Error::Unsupported("vm: non-literal DEFAULT")),
    };
    let mut m = Mem::default();
    match lit {
        Literal::Null => return Ok(5),
        Literal::Integer(i) => {
            m.flags = MEM_INT;
            m.i = if neg { i.wrapping_neg() } else { *i };
        }
        Literal::Real(r) => {
            m.flags = MEM_REAL;
            m.r = if neg { -r } else { *r };
        }
        Literal::Str(s) => {
            m.flags = MEM_STR;
            m.z = s.as_bytes().to_vec();
        }
        _ => return Err(Error::Unsupported("vm: DEFAULT blob/boolean")),
    }
    let is_num = matches!(lit, Literal::Integer(_) | Literal::Real(_));
    m.apply_affinity(if is_num && col.affinity == SQLITE_AFF_BLOB {
        SQLITE_AFF_NUMERIC
    } else {
        col.affinity
    });
    if m.flags & MEM_NULL != 0 {
        return Ok(5);
    }
    Ok(m.value_type())
}

/// `case PragTyp_INTEGRITY_CHECK` (`integrity_check` / `quick_check`).
fn pragma_integrity_check(
    p: &mut Parse,
    pr: &ast::Pragma,
    has_id2: bool,
    z_right: Option<&str>,
) -> Result<()> {
    let is_quick = pr.name.as_bytes()[0].eq_ignore_ascii_case(&b'q');
    p.n_mem = 6;
    let mut mx_err = SQLITE_INTEGRITY_CHECK_ERROR_MAX;
    // pObjTab: the one table to check.
    let mut obj_tab: Option<String> = None;
    if let Some(z) = z_right {
        // sqlite3GetInt32(pValue->z): the token text, so a minus-signed
        // value is not a number here.
        let tok = match &pr.value {
            Some(Expr::Literal(Literal::Integer(n))) => Some(*n),
            _ => None,
        };
        match tok.and_then(|n| i32::try_from(n).ok()) {
            Some(n) => {
                mx_err = if n <= 0 {
                    SQLITE_INTEGRITY_CHECK_ERROR_MAX
                } else {
                    n
                };
            }
            None if matches!(&pr.value, Some(Expr::Literal(Literal::Integer(_)))) => {
                return Err(Error::Unsupported("vm: integrity_check limit"));
            }
            None => {
                if z.parse::<i64>().is_ok() || z.starts_with('-') {
                    return Err(Error::Unsupported("vm: integrity_check argument"));
                }
                // sqlite3LocateTable (the catalog tables have aliases).
                let found = tbl_hash(p, 0)?
                    .into_iter()
                    .find(|t| t.name().eq_ignore_ascii_case(z))
                    .map(|t| String::from(t.name()));
                match found {
                    Some(n) => obj_tab = Some(n),
                    None => {
                        if z.len() >= 7 && z[..7].eq_ignore_ascii_case("sqlite_") {
                            return Err(Error::Unsupported("vm: catalog table alias"));
                        }
                        return Err(Error::Error(format!("no such table: {z}")));
                    }
                }
            }
        }
    }
    p.v.add_op2(OP_Integer, mx_err - 1, 1);
    let skip = |t: &HashTab| match &obj_tab {
        Some(n) => !t.name().eq_ignore_ascii_case(n),
        None => false,
    };
    let dbs: &[(i32, &str)] = if has_id2 {
        &[(0, "main")]
    } else {
        &[(0, "main"), (1, "temp")]
    };
    for &(i, z_db_sname) in dbs {
        let tbls = tbl_hash(p, i)?;
        p.code_verify_schema(i);
        p.ok_const_factor = false;
        // The root pages of every table and index.
        let mut a_root: Vec<u32> = Vec::new();
        if obj_tab.is_some() {
            a_root.push(0);
        }
        for t in &tbls {
            if skip(t) {
                continue;
            }
            match t {
                HashTab::Table(tab) => {
                    if tab.has_rowid() {
                        a_root.push(tab.tnum);
                    }
                    for ix in &tab.p_index {
                        a_root.push(ix.tnum);
                    }
                }
                // A view or virtual table "has a rowid" and a zero root
                // page.
                HashTab::View(_) | HashTab::Vtab(_) => a_root.push(0),
            }
        }
        let cnt = a_root.len() as i32 - i32::from(obj_tab.is_some());
        if cnt == 0 {
            continue;
        }
        let cnt = a_root.len() as i32;
        p.touch_register(8 + cnt);
        p.v.add_op3(OP_Null, 0, 8, 8 + cnt);
        p.clear_temp_reg_cache();
        p.v.add_op4(OP_IntegrityCk, 1, cnt, 8, P4::IntArray(a_root));
        p.v.change_p5(i as u16);
        let addr = p.v.add_op1(OP_IsNull, 2);
        p.v.add_op4_str(
            OP_String8,
            0,
            3,
            0,
            &format!("*** in database {z_db_sname} ***\n"),
        );
        p.v.add_op3(OP_Concat, 2, 3, 3);
        integrity_check_result_row(p, 0, -1);
        p.v.jump_here(addr);

        // Check that the indexes all have the right number of rows.
        let mut cnt = i32::from(obj_tab.is_some());
        p.v.load_string(2, "wrong # of entries in index ");
        for t in &tbls {
            if skip(t) {
                continue;
            }
            let HashTab::Table(tab) = t else {
                cnt += 1;
                continue;
            };
            let i_tab = if tab.has_rowid() {
                cnt += 1;
                cnt - 1
            } else {
                cnt + tab
                    .p_index
                    .iter()
                    .position(|ix| ix.is_primary_key())
                    .ok_or(Error::Unsupported("vm: WITHOUT ROWID without PK"))?
                    as i32
            };
            for ix in &tab.p_index {
                if ix.p_part_idx_where.is_none() {
                    let addr = p.v.add_op3(OP_Eq, 8 + cnt, 0, 8 + i_tab);
                    p.v.load_string(4, &ix.name);
                    p.v.add_op3(OP_Concat, 4, 2, 3);
                    integrity_check_result_row(p, 0, -1);
                    p.v.jump_here(addr);
                }
                cnt += 1;
            }
        }

        // Make sure all the indices are constructed correctly.
        let mut cnt = i32::from(obj_tab.is_some());
        for t in &tbls {
            if skip(t) {
                continue;
            }
            let HashTab::Table(tab) = t else {
                cnt += 1;
                continue;
            };
            if tab.has_rowid() {
                cnt += 1;
            }
            let reg_idx_cnt = 8 + cnt;
            let mut n_part_idx = 0;
            for ix in &tab.p_index {
                cnt += 1;
                if ix.p_part_idx_where.is_some() {
                    n_part_idx += 1;
                }
            }
            integrity_check_table(p, tab, i, is_quick, reg_idx_cnt, n_part_idx)?;
        }

        // Second pass to invoke the xIntegrity method on all virtual
        // tables.
        for t in &tbls {
            if skip(t) {
                continue;
            }
            let HashTab::Vtab(tab) = t else {
                continue;
            };
            if !tab.vtab.as_ref().is_some_and(|v| v.module.has_integrity()) {
                continue;
            }
            p.v.add_op4(
                OP_VCheck,
                i,
                3,
                i32::from(is_quick),
                P4::Table(Rc::clone(tab)),
            );
            let a1 = p.v.add_op1(OP_IsNull, 3);
            integrity_check_result_row(p, 0, -1);
            p.v.jump_here(a1);
        }
    }
    // endCode (sqlite3VdbeAddOpList: no comments).
    let base = p.v.current_addr();
    p.v.add_op2(OP_AddImm, 1, 1 - mx_err);
    p.v.add_op2(OP_IfNotZero, 1, base + 4);
    p.v.add_op4(OP_String8, 0, 3, 0, P4::Static("ok"));
    p.v.add_op2(OP_ResultRow, 3, 1);
    p.v.add_op0(OP_Halt);
    p.v.add_op4(
        OP_String8,
        0,
        3,
        0,
        P4::Static("database disk image is malformed"),
    );
    p.v.add_op2(OP_Goto, 0, base + 3);
    for a in base..p.v.current_addr() {
        p.v.get_op(a).comment = None;
    }
    let here = p.v.current_addr();
    p.v.change_p3(0, here - 2);
    Ok(())
}

/// The per-table part of `PRAGMA integrity_check`: scan the table, check
/// every column's type, the CHECK constraints and (unless `is_quick`) that
/// every index holds the row.
fn integrity_check_table(
    p: &mut Parse,
    tab: &Rc<Table>,
    i_db: i32,
    is_quick: bool,
    reg_idx_cnt: i32,
    n_part_idx: i32,
) -> Result<()> {
    let pk = if tab.has_rowid() {
        None
    } else {
        Some(
            tab.pk_index()
                .cloned()
                .ok_or(Error::Unsupported("vm: WITHOUT ROWID without PK"))?,
        )
    };
    let r2 = match &pk {
        None => 0,
        Some(pk) => {
            let n = pk.n_key_col as i32;
            let r2 = p.get_temp_range(n);
            p.v.add_op3(OP_Null, 1, r2, r2 + n - 1);
            r2
        }
    };
    let (i_data_cur, i_idx_cur) = open_table_and_indices(p, tab, i_db)?;
    p.v.add_op2(OP_Integer, 0, 7);
    let mut reg_part_cnt = 0;
    if !is_quick && n_part_idx > 0 {
        reg_part_cnt = p.get_temp_range(n_part_idx);
        for i_part in 0..n_part_idx {
            p.v.add_op2(OP_Integer, 0, reg_part_cnt + i_part);
        }
    }
    p.v.add_op2(OP_Rewind, i_data_cur, 0);
    let loop_top = p.v.add_op2(OP_AddImm, 7, 1);
    let mx_col = match &pk {
        None => tab.n_nv_col() - 1,
        Some(pk) => pk.n_column as i32 - 1,
    };
    p.v.add_op3(OP_Column, i_data_cur, mx_col, 3);
    sqlite3_vdbe_typeof_column(p, 3);
    if let Some(pk) = &pk {
        let n_key = pk.n_key_col as i32;
        let a1 = p.v.add_op4_int(OP_IdxGT, i_data_cur, 0, r2, n_key);
        p.v.add_op1(OP_IsNull, r2);
        p.v.add_op4_str(
            OP_String8,
            0,
            3,
            0,
            &format!("row not in PRIMARY KEY order for {}", tab.name),
        );
        integrity_check_result_row(p, i_data_cur, mx_col);
        p.v.jump_here(a1);
        p.v.jump_here(a1 + 1);
        for j in 0..n_key as usize {
            super::delete::sqlite3_expr_code_load_index_column(
                p,
                pk,
                tab,
                i_data_cur,
                j,
                r2 + j as i32,
            )?;
        }
    }
    // Verify datatypes for all columns.
    let b_strict = tab.tab_flags & TF_STRICT != 0;
    for (j, col) in tab.a_col.iter().enumerate() {
        if j as i16 == tab.i_pkey {
            continue;
        }
        let e_ctype = if b_strict {
            col_e_ctype(col.z_type.as_deref())
        } else {
            0
        };
        let do_type_check = if b_strict {
            e_ctype > 1
        } else {
            col.affinity > SQLITE_AFF_BLOB
        };
        if col.not_null == OE_NONE && !do_type_check {
            continue;
        }
        let mut p4 = 5;
        let (p1, p3) = if col.col_flags & COLFLAG_VIRTUAL != 0 {
            sqlite3_expr_code_get_column_of_table(p, tab, i_data_cur, j as i32, 3)?;
            (-1, 3)
        } else {
            if col.default.is_some() || col.generated.is_some() {
                p4 = default_value_type(tab, j)?;
            }
            let p3 = match &pk {
                Some(pk) => pk.table_column_to_index(j as i16),
                None => tab.column_to_storage(j as i16) as i32,
            };
            (i_data_cur, p3)
        };
        let label_error = p.make_label();
        let label_ok = p.make_label();
        if col.not_null != OE_NONE {
            let jmp2 = p.v.add_op4_int(OP_IsType, p1, label_ok, p3, p4);
            let jmp3 = if p1 < 0 {
                p.v.change_p5(0x0f);
                jmp2
            } else {
                p.v.change_p5(0x0d);
                p.v.add_op3(OP_Column, p1, p3, 3);
                sqlite3_column_default(p, tab, j, 3)?;
                p.v.add_op2(OP_NotNull, 3, label_ok)
            };
            p.v.add_op4_str(
                OP_String8,
                0,
                3,
                0,
                &format!("NULL value in {}.{}", tab.name, col.name),
            );
            if do_type_check {
                p.v.goto(label_error);
                p.v.jump_here(jmp2);
                p.v.jump_here(jmp3);
            }
        }
        if b_strict && do_type_check {
            const A_STD_TYPE_MASK: [u16; 6] = [0x1f, 0x18, 0x11, 0x11, 0x13, 0x14];
            p.v.add_op4_int(OP_IsType, p1, label_ok, p3, p4);
            p.v.change_p5(A_STD_TYPE_MASK[e_ctype - 1]);
            p.v.add_op4_str(
                OP_String8,
                0,
                3,
                0,
                &format!(
                    "non-{} value in {}.{}",
                    SQLITE_STD_TYPE[e_ctype - 1],
                    tab.name,
                    col.name
                ),
            );
        } else if !b_strict && col.affinity == SQLITE_AFF_TEXT {
            p.v.add_op4_int(OP_IsType, p1, label_ok, p3, p4);
            p.v.change_p5(0x1c);
            p.v.add_op4_str(
                OP_String8,
                0,
                3,
                0,
                &format!("NUMERIC value in {}.{}", tab.name, col.name),
            );
        } else if !b_strict && col.affinity >= SQLITE_AFF_NUMERIC {
            p.v.add_op4_int(OP_IsType, p1, label_ok, p3, p4);
            p.v.change_p5(0x1b);
            if p1 >= 0 {
                sqlite3_expr_code_get_column_of_table(p, tab, i_data_cur, j as i32, 3)?;
            }
            p.v.add_op4(OP_Affinity, 3, 1, 0, P4::Static("C"));
            p.v.add_op4_int(OP_IsType, -1, label_ok, 3, p4);
            p.v.change_p5(0x1c);
            p.v.add_op4_str(
                OP_String8,
                0,
                3,
                0,
                &format!("TEXT value in {}.{}", tab.name, col.name),
            );
        }
        p.resolve_label(label_error);
        integrity_check_result_row(p, i_data_cur, mx_col);
        p.resolve_label(label_ok);
    }
    // Verify CHECK constraints.
    if !tab.checks.is_empty() && !p.ignore_checks {
        let addr_ck_fault = p.make_label();
        let addr_ck_ok = p.make_label();
        let n = tab.checks.len();
        for k in (1..n).rev() {
            let e = super::delete::index_self_expr(
                p,
                tab,
                &tab.checks[k],
                i_data_cur,
                super::resolve::NC_IsCheck,
            )?;
            sqlite3_expr_if_false(p, &e, addr_ck_fault, 0)?;
        }
        let e = super::delete::index_self_expr(
            p,
            tab,
            &tab.checks[0],
            i_data_cur,
            super::resolve::NC_IsCheck,
        )?;
        sqlite3_expr_if_true(p, &e, addr_ck_ok, SQLITE_JUMPIFNULL)?;
        p.resolve_label(addr_ck_fault);
        p.v.add_op4_str(
            OP_String8,
            0,
            3,
            0,
            &format!("CHECK constraint failed in {}", tab.name),
        );
        integrity_check_result_row(p, 0, -1);
        p.resolve_label(addr_ck_ok);
    }
    if !is_quick {
        // Validate index entries for the current row.
        let mut i_part = 0;
        let mut r1 = -1;
        let mut p_prior: Option<Rc<Index>> = None;
        for (j, ix) in tab.p_index.iter().enumerate() {
            let j = j as i32;
            if pk.as_ref().is_some_and(|pk| Rc::ptr_eq(pk, ix)) {
                continue;
            }
            let ck_uniq = p.make_label();
            let mut jmp3 = 0;
            r1 = sqlite3_generate_index_key_part(
                p,
                ix,
                tab,
                i_data_cur,
                0,
                false,
                Some(&mut jmp3),
                p_prior.as_deref(),
                r1,
            )?;
            p_prior = Some(Rc::clone(ix));
            if ix.p_part_idx_where.is_some() {
                p.v.add_op2(OP_AddImm, reg_part_cnt + i_part, 1);
                i_part += 1;
            }
            p.v.add_op4_int(OP_Found, i_idx_cur + j, ck_uniq, r1, ix.n_column as i32);
            let jmp2 = p.v.add_op3(OP_IFindKey, i_idx_cur + j, ck_uniq, r1);
            p.v.append_p4(P4::Index(Rc::clone(ix)));
            p.v.add_op4_str(
                OP_String8,
                0,
                3,
                0,
                &format!(
                    "index {} stores an imprecise floating-point value for row ",
                    ix.name
                ),
            );
            p.v.add_op3(OP_Concat, 7, 3, 3);
            integrity_check_result_row(p, 0, -1);
            p.v.add_op2(OP_Goto, 0, ck_uniq);

            p.v.jump_here(jmp2);
            p.v.load_string(3, "row ");
            p.v.add_op3(OP_Concat, 7, 3, 3);
            p.v.load_string(4, " missing from index ");
            p.v.add_op3(OP_Concat, 4, 3, 3);
            let jmp5 = p.v.load_string(4, &ix.name);
            p.v.add_op3(OP_Concat, 4, 3, 3);
            let jmp4 = integrity_check_result_row(p, 0, -1);
            p.resolve_label(ck_uniq);

            if tab.has_rowid() {
                p.v.add_op2(OP_IdxRowid, i_idx_cur + j, 3);
                let jmp7 = p.v.add_op3(OP_Eq, 3, 0, r1 + ix.n_column as i32 - 1);
                p.v.load_string(3, "rowid not at end-of-record for row ");
                p.v.add_op3(OP_Concat, 7, 3, 3);
                p.v.load_string(4, " of index ");
                p.v.goto(jmp5 - 1);
                p.v.jump_here(jmp7);
            }

            // Indexed columns with non-BINARY collations must still hold
            // the exact same text value as the table.
            let mut label6 = 0;
            for kk in 0..ix.n_key_col as i32 {
                if ix.coll_name(kk as usize) == "BINARY" {
                    continue;
                }
                if label6 == 0 {
                    label6 = p.make_label();
                }
                p.v.add_op3(OP_Column, i_idx_cur + j, kk, 3);
                p.v.add_op3(OP_Ne, 3, label6, r1 + kk);
            }
            if label6 != 0 {
                let jmp6 = p.v.add_op0(OP_Goto);
                p.resolve_label(label6);
                p.v.load_string(3, "row ");
                p.v.add_op3(OP_Concat, 7, 3, 3);
                p.v.load_string(4, " values differ from index ");
                p.v.goto(jmp5 - 1);
                p.v.jump_here(jmp6);
            }

            if ix.is_unique() {
                let uniq_ok = p.make_label();
                for (kk, &i_col) in ix.ai_column.iter().take(ix.n_key_col as usize).enumerate() {
                    if i_col >= 0 && tab.a_col[i_col as usize].not_null != OE_NONE {
                        continue;
                    }
                    debug_assert!(i_col >= 0 || i_col == XN_EXPR);
                    p.v.add_op2(OP_IsNull, r1 + kk as i32, uniq_ok);
                }
                let jmp6 = p.v.add_op1(OP_Next, i_idx_cur + j);
                p.v.goto(uniq_ok);
                p.v.jump_here(jmp6);
                p.v.add_op4_int(OP_IdxGT, i_idx_cur + j, uniq_ok, r1, ix.n_key_col as i32);
                p.v.load_string(3, "non-unique entry in index ");
                p.v.goto(jmp5);
                p.resolve_label(uniq_ok);
            }
            p.v.jump_here(jmp4);
            sqlite3_resolve_part_idx_label(p, jmp3);
        }
    }
    p.v.add_op2(OP_Next, i_data_cur, loop_top);
    p.v.jump_here(loop_top - 1);
    if reg_part_cnt != 0 {
        p.v.load_string(2, "wrong # of entries in index ");
        let mut i_part = 0;
        for (j, ix) in tab.p_index.iter().enumerate() {
            if ix.p_part_idx_where.is_none() {
                continue;
            }
            let addr =
                p.v.add_op3(OP_Eq, reg_part_cnt + i_part, 0, reg_idx_cnt + j as i32);
            p.v.load_string(4, &ix.name);
            p.v.add_op3(OP_Concat, 4, 2, 3);
            integrity_check_result_row(p, 0, -1);
            p.v.jump_here(addr);
            i_part += 1;
        }
        p.release_temp_range(reg_part_cnt, n_part_idx);
    }
    if let Some(pk) = &pk {
        p.release_temp_range(r2, pk.n_key_col as i32);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_hash_is_reverse_insertion_order() {
        assert_eq!(sqlite_hash_order(&["a", "b", "c"]), alloc::vec![2, 1, 0]);
    }

    #[test]
    fn get_int32() {
        assert_eq!(sqlite3_get_int32("12"), Some(12));
        assert_eq!(sqlite3_get_int32("-7"), Some(-7));
        assert_eq!(sqlite3_get_int32("x"), None);
        assert_eq!(sqlite3_get_int32(""), None);
    }
}
