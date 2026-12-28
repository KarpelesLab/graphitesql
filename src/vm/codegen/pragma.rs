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
//! returns `Unsupported`.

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
    "ignore_check_constraints", Flag, R0 | NC1, 0, 0, 0x200;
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
    "table_list", TableList, NS | R1, 21, 6, 0;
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
    // (The listing pragmas ignore an argument; `encoding` with one sets.)
    match pp.e_prag_typ {
        PragTyp::Encoding => !has_arg,
        PragTyp::DatabaseList | PragTyp::CompileOptions | PragTyp::CollationList => true,
        _ => false,
    }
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
/// of the pragma argument. `tok`: the source text of a numeric argument's
/// token (the AST keeps its value only: `1.50`, `1e3`, `0x10`); without it
/// a number is rendered from its value. `None` for shapes the grammar does
/// not produce.
fn pragma_right_tok(e: &Expr, tok: Option<&str>) -> Option<String> {
    let num = |e: &Expr| matches!(e, Expr::Literal(Literal::Integer(_) | Literal::Real(_), _));
    match (e, tok) {
        // `plus_num ::= PLUS number`: the token without its sign.
        (
            Expr::Unary {
                op: UnaryOp::Identity,
                expr,
            },
            _,
        ) if num(expr) => pragma_right_tok(expr, tok),
        (e, Some(t)) if num(e) => Some(String::from(t)),
        (
            Expr::Unary {
                op: UnaryOp::Negate,
                expr,
            },
            Some(t),
        ) if num(expr) => Some(format!("-{t}")),
        // (NULL is a keyword `nm` does not take.)
        (Expr::Literal(Literal::Null, _), _) => None,
        (
            Expr::Column {
                schema: None,
                table: None,
                column,
                quoted: false,
                ..
            },
            _,
        ) if column.eq_ignore_ascii_case("null") => None,
        _ => pragma_right(e),
    }
}

/// [`pragma_right_tok`] without the token text.
fn pragma_right(e: &Expr) -> Option<String> {
    match e {
        Expr::Column {
            schema: None,
            table: None,
            column,
            ..
        } => Some(column.clone()),
        Expr::Literal(Literal::Str(s), _) => Some(s.clone()),
        Expr::Literal(Literal::Integer(n), _) if *n >= 0 => Some(format!("{n}")),
        Expr::Literal(Literal::Boolean(b), _) => {
            Some(String::from(if *b { "true" } else { "false" }))
        }
        Expr::Literal(Literal::Null, _) => Some(String::from("NULL")),
        // (The token text of a real literal is not kept: its shortest
        // round-trip rendering.)
        Expr::Literal(Literal::Real(r), _) if *r >= 0.0 && r.is_finite() => Some(format!("{r}")),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
        } => match &**expr {
            Expr::Literal(Literal::Integer(n), _) if *n >= 0 => Some(format!("-{n}")),
            Expr::Literal(Literal::Real(r), _) if *r >= 0.0 && r.is_finite() => {
                Some(format!("-{r}"))
            }
            _ => None,
        },
        _ => None,
    }
}

/// The source text of the numeric token of the pragma's argument: the
/// first number after the `=` or `(` of the statement text (`None` when
/// there is none, or no statement text).
fn pragma_value_token(p: &Parse) -> Option<String> {
    use crate::sql::token::Token;
    let z = p.ddl.z_sql.as_deref()?;
    let toks = crate::sql::token::tokenize(z).ok()?;
    let at = toks
        .iter()
        .position(|t| matches!(t.token, Token::Eq | Token::LParen))?;
    let t = toks[at + 1..]
        .iter()
        .find(|t| !matches!(t.token, Token::Plus | Token::Minus))?;
    matches!(
        t.token,
        Token::Integer(_) | Token::Float(_) | Token::Int2Pow63 | Token::HexTooBig(_)
    )
    .then(|| z.get(t.start..t.end).map(String::from))
    .flatten()
}

/// SQLite's syntax error for a pragma argument that is not one name,
/// string or (signed) number: `near "X": syntax error` at the first token
/// the `nmnum` / `plus_num` / `minus_num` rules do not take.
fn pragma_value_syntax_error(p: &Parse) -> Error {
    use crate::sql::token::Token;
    let z = p.ddl.z_sql.as_deref().unwrap_or_default();
    let toks = crate::sql::token::tokenize(z).unwrap_or_default();
    let number = |t: &Token| {
        matches!(
            t,
            Token::Integer(_) | Token::Float(_) | Token::Int2Pow63 | Token::HexTooBig(_)
        )
    };
    let Some(at) = toks
        .iter()
        .position(|t| matches!(t.token, Token::Eq | Token::LParen))
    else {
        return Error::Parse(String::from("incomplete input"));
    };
    let paren = matches!(toks[at].token, Token::LParen);
    let mut i = at + 1;
    let signed = toks
        .get(i)
        .is_some_and(|t| matches!(t.token, Token::Plus | Token::Minus));
    if signed {
        i += 1;
    }
    let ok = toks.get(i).is_some_and(|t| {
        number(&t.token)
            || (!signed
                && match &t.token {
                    Token::Str(_) | Token::Ident(_) => true,
                    Token::Word(w) => !w.eq_ignore_ascii_case("null"),
                    _ => false,
                })
    });
    if ok {
        i += 1;
        if paren
            && toks
                .get(i)
                .is_some_and(|t| matches!(t.token, Token::RParen))
        {
            i += 1;
        }
    }
    match toks.get(i) {
        Some(t) => Error::ParseAt(
            format!("near \"{}\": syntax error", &z[t.start..t.end]),
            t.start,
        ),
        None => Error::Parse(String::from("incomplete input")),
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
    match sqlite3_dec_or_hex_to_i64(z) {
        (0, x) if x < 0 => 0,
        (0, x) => x.min(0xffff_fffe) as u32,
        _ => 0,
    }
}

/// `sqlite3DecOrHexToI64`: `(rc, value)`, `rc` being 0 for a well-formed
/// integer, 1 for trailing text, 2 for an overflow, -1 for no digits (the
/// value is set in every case, as the C function does).
pub fn sqlite3_dec_or_hex_to_i64(z: &str) -> (i32, i64) {
    let b = z.as_bytes();
    if b.len() > 2 && b[0] == b'0' && (b[1] == b'x' || b[1] == b'X') && b[2].is_ascii_hexdigit() {
        let mut i = 2;
        while i < b.len() && b[i] == b'0' {
            i += 1;
        }
        let mut u: u64 = 0;
        let mut k = i;
        while k < b.len() && b[k].is_ascii_hexdigit() {
            u = u
                .wrapping_mul(16)
                .wrapping_add(u64::from((b[k] as char).to_digit(16).unwrap_or(0)));
            k += 1;
        }
        let rc = if k - i > 16 {
            2
        } else if k < b.len() {
            1
        } else {
            0
        };
        return (rc, u as i64);
    }
    sqlite3_atoi64(z)
}

/// `sqlite3Atoi64` over UTF-8 text: `(rc, value)`.
fn sqlite3_atoi64(z: &str) -> (i32, i64) {
    let b = z.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    let mut neg = false;
    if i < b.len() && (b[i] == b'-' || b[i] == b'+') {
        neg = b[i] == b'-';
        i += 1;
    }
    let z_start = i;
    while i < b.len() && b[i] == b'0' {
        i += 1;
    }
    let digits_at = i;
    let mut u: u64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        u = u.wrapping_mul(10).wrapping_add(u64::from(b[i] - b'0'));
        i += 1;
    }
    let n_digits = i - digits_at;
    // Trailing text (other than white space), or no digits at all.
    let mut rc = 0;
    if i == z_start {
        rc = -1;
    } else {
        let mut j = i;
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        if j < b.len() {
            rc = 1;
        }
    }
    if n_digits > 19 || u > i64::MAX as u64 {
        // compare2pow63: exactly 2^63 is in range only when negative.
        let exact = n_digits == 19 && u == 1u64 << 63;
        let value = if neg { i64::MIN } else { i64::MAX };
        return (if exact && neg { rc } else { 2 }, value);
    }
    (rc, if neg { -(u as i64) } else { u as i64 })
}

/// `sqlite3GetInt32`: `Some(v)` when `z` starts with a 32-bit integer
/// (an optional sign or a `0x` prefix, then digits; trailing text is
/// ignored).
fn sqlite3_get_int32(z: &str) -> Option<i32> {
    let b = z.as_bytes();
    let mut i = 0;
    let mut neg = false;
    if b.first() == Some(&b'-') {
        neg = true;
        i = 1;
    } else if b.first() == Some(&b'+') {
        i = 1;
    } else if b.len() > 2
        && b[0] == b'0'
        && (b[1] == b'x' || b[1] == b'X')
        && b[2].is_ascii_hexdigit()
    {
        let mut j = 2;
        while j < b.len() && b[j] == b'0' {
            j += 1;
        }
        let mut u: u32 = 0;
        let mut k = 0;
        while k < 8 && j + k < b.len() && b[j + k].is_ascii_hexdigit() {
            u = u * 16 + (b[j + k] as char).to_digit(16).unwrap_or(0);
            k += 1;
        }
        let more = j + k < b.len() && b[j + k].is_ascii_hexdigit();
        return (u & 0x8000_0000 == 0 && !more).then_some(u as i32);
    }
    if !b.get(i).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    while i < b.len() && b[i] == b'0' {
        i += 1;
    }
    let mut v: i64 = 0;
    let mut n = 0;
    while n < 11 && i + n < b.len() && b[i + n].is_ascii_digit() {
        v = v * 10 + i64::from(b[i + n] - b'0');
        n += 1;
    }
    if n > 10 || v - i64::from(neg) > 2_147_483_647 {
        return None;
    }
    Some(if neg { -v } else { v } as i32)
}

/// `sqlite3Atoi`: [`sqlite3_get_int32`], 0 when `z` is not an integer.
fn sqlite3_atoi(z: &str) -> i32 {
    sqlite3_get_int32(z).unwrap_or(0)
}

/// `getSafetyLevel(z, omitFull, dflt)`.
fn get_safety_level(z: &str, omit_full: bool, dflt: u8) -> u8 {
    if z.as_bytes().first().is_some_and(u8::is_ascii_digit) {
        return u8::from(sqlite3_atoi(z) != 0);
    }
    const KW: [(&str, u8); 8] = [
        ("on", 1),
        ("no", 0),
        ("off", 0),
        ("false", 0),
        ("yes", 1),
        ("true", 1),
        ("extra", 3),
        ("full", 2),
    ];
    for (k, v) in KW {
        if k.eq_ignore_ascii_case(z) && (!omit_full || v <= 1) {
            return v;
        }
    }
    dflt
}

/// `sqlite3GetBoolean`.
fn sqlite3_get_boolean(z: &str, dflt: u8) -> bool {
    get_safety_level(z, true, dflt) != 0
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
            None => return Err(super::ddl::unknown_database(p, s, 1)),
        },
    };
    let has_id2 = pr.schema.is_some();
    // `zDb = pId2->n>0 ? pDb->zDbSName : 0`.
    let z_db_name = has_id2.then(|| String::from(p.db_name(i_db)));
    let z_db_opt = z_db_name.as_deref();
    let z_right = match &pr.value {
        None => None,
        Some(v) => Some(
            match pragma_right_tok(v, pragma_value_token(p).as_deref()) {
                Some(z) => z,
                // The grammar's `nmnum` / `plus_num` / `minus_num` take one
                // token; the parser accepted an expression.
                None => return Err(pragma_value_syntax_error(p)),
            },
        ),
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
    // The SQLITE_FCNTL_PRAGMA file control on a TEMP database named in the
    // pragma: sqlite3OpenTempDatabase does not open it under EXPLAIN, and
    // sqlite3_file_control on a database with no b-tree is SQLITE_ERROR,
    // which fails the statement without a message.
    if has_id2 && i_db == 1 && !p.ddl.temp_open && p.explain != 0 {
        // (`sqlite3Error(db, rc)`: the error offset stays as the last
        // failed prepare left it.)
        return Err(Error::ErrorAt(
            String::from("SQL logic error"),
            super::PRIOR_ERR_OFFSET,
        ));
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
        PragTyp::TableList => pragma_table_list(p, z_db_opt, z_right),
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
        PragTyp::DefaultCacheSize if z_right.is_some() => {
            pragma_conn_case(p, pp, z_right, i_db, has_id2).map(|_| ())
        }
        PragTyp::DefaultCacheSize => {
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
            pragma_journal_mode(p, z_right, i_db, has_id2);
            Ok(())
        }
        PragTyp::IntegrityCheck => pragma_integrity_check(p, pr, has_id2, i_db, z_right),
        PragTyp::ForeignKeyCheck => pragma_foreign_key_check(p, z_right, i_db, z_db_opt),
        PragTyp::Encoding if z_right.is_some() => {
            let z = z_right.unwrap_or_default();
            // Only a database without content takes a new encoding
            // (DBFLAG_EncodingFixed).
            if !conn(p).page_size_fixed {
                const ENC: [&str; 8] = [
                    "UTF8", "UTF-8", "UTF-16le", "UTF-16be", "UTF16le", "UTF16be", "UTF-16",
                    "UTF16",
                ];
                if ENC.iter().any(|e| e.eq_ignore_ascii_case(z)) {
                    p.v.pragma_effects
                        .push(PragmaEffect::Encoding(String::from(z)));
                } else {
                    p.error_msg(format!("unsupported encoding: {z}"));
                }
            }
            Ok(())
        }
        _ if pragma_reads_connection(pp.z_name, z_right.is_some()) => {
            pragma_connection_value(p, pp)
        }
        _ if pragma_conn_case(p, pp, z_right, i_db, has_id2)? => Ok(()),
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
        // (The router supplies them for every pragma_reads_connection.)
        .ok_or_else(|| super::internal_error("pragma rows not supplied"))?;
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
                    .ok_or_else(|| super::internal_error("compile option row"))?;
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
                        Value::Integer(n) => Load::I(
                            i32::try_from(*n)
                                .map_err(|_| super::internal_error("pragma row integer"))?,
                        ),
                        Value::Null => Load::S(None),
                        Value::Text(_) => Load::S(t.as_deref()),
                        _ => return Err(super::internal_error("pragma row value")),
                    });
                }
                multi_load(p, 1, &vals);
            }
        }
        PragTyp::Encoding => {
            let z = rows
                .first()
                .and_then(|r| r.first())
                .and_then(text)
                .ok_or_else(|| super::internal_error("encoding row"))?;
            return_single_text(p, Some(&z));
        }
        _ => {
            // (pragma_reads_connection names no other pragma.)
            let [row] = rows.as_slice() else {
                return Err(super::internal_error("pragma value row"));
            };
            let Some(Value::Integer(n)) = row.first() else {
                return Err(super::internal_error("pragma value row"));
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
    let i_cookie = pp.i_arg as i32;
    match z_right {
        Some(z) if pp.m_prag_flg & PRAGFLG_READ_ONLY == 0 => {
            // (sqlite3VdbeAddOpList: no comments.)
            let n = sqlite3_atoi(z);
            p.v.add_op2(OP_Transaction, i_db, 1);
            p.v.add_op3(OP_SetCookie, i_db, i_cookie, n);
            p.v.change_p5(1);
            if pp.i_arg == BTREE_SCHEMA_VERSION && conn(p).flags & SQLITE_Defensive != 0 {
                // Not in defensive mode: the OP_SetCookie becomes a no-op.
                p.v.change_opcode(p.v.current_addr() - 1, OP_Noop);
            }
        }
        // A read-only header value ignores its argument: a read.
        _ => {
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
/// `Ok(None)` for a missing table; `Unsupported` for a table the VM schema
/// could not model.
fn locate_table_noerr(p: &mut Parse, z: &str, z_db: Option<&str>) -> Result<Option<Rc<Table>>> {
    let order = p.db_search_order(z_db);
    for &i in &order {
        let s = p.db_schema(i);
        if let Some(t) = s.find_table(z) {
            return Ok(Some(Rc::clone(t)));
        }
        // A view: its columns (sqlite3ViewGetColumnNames).
        if let Some(v) = s.find_view(z) {
            let v = v.clone();
            // The view's names resolve in its own database (outside TEMP).
            let saved = core::mem::replace(&mut p.vars.fixed_db, (i != 1).then_some(i));
            let r = super::subquery::view_get_column_names(p, &v);
            p.vars.fixed_db = saved;
            let mut t = r?;
            t.i_db = i;
            return Ok(Some(Rc::new(t)));
        }
        // A virtual table of a module the VM implements.
        if let Some(t) = s.find_vtab(z) {
            return Ok(Some(Rc::clone(t)));
        }
        // A virtual table without a connected instance: sqlite3ViewGetColumnNames
        // fails in sqlite3VtabCallConnect.
        if let Some(e) = super::vtab::unconnected_vtab_error(p, i, z) {
            return Err(e);
        }
        if s.has_unported(z) {
            return Err(Error::Unsupported("vm: PRAGMA on an unmodelled table"));
        }
    }
    // The schema tables (sqlite3FindTable's `sqlite_` aliases).
    if let Some(i) = super::build::schema_table_db(p, z_db, z) {
        return Ok(Some(Rc::new(super::ddl::schema_table_of(i)?)));
    }
    // An eponymous virtual table (`dbstat`, `json_each`, `pragma_*`,
    // `sqlite_dbpage`, …).
    if let Some(t) = super::vtab::sqlite3_vtab_eponymous_table(z, p.vars.conn_ext.as_deref())? {
        return Ok(Some(t));
    }
    if z.len() >= 7 && z[..7].eq_ignore_ascii_case("sqlite_") {
        return Ok(None);
    }
    // (sqlite3_vtab_eponymous_table knows every module graphitesql has:
    // any other name is no table.)
    Ok(None)
}

/// `case PragTyp_TABLE_INFO` (`table_info`, and `table_xinfo` when
/// `xinfo`).
fn pragma_table_info(p: &mut Parse, z_right: &str, z_db: Option<&str>, xinfo: bool) -> Result<()> {
    use crate::vm::schema::{COLFLAG_NOINSERT, COLFLAG_PRIMKEY, COLFLAG_STORED, COLFLAG_VIRTUAL};
    let tab = locate_table_noerr(p, z_right, z_db)?;
    // sqlite3ViewGetColumnNames (a virtual table connects).
    if let Some(t) = &tab {
        super::vtab::sqlite3_vtab_call_connect(p, t)?;
    }
    super::ddl::sqlite3_code_verify_named_schema(p, z_db);
    let Some(tab) = tab else {
        return Ok(());
    };
    let pk = tab.p_index.iter().find(|ix| ix.is_primary_key()).cloned();
    p.n_mem = 7;
    let mut n_hidden = 0;
    for (i, col) in tab.a_col.iter().enumerate() {
        // Hidden and generated columns: only table_xinfo lists them.
        let mut is_hidden = 0;
        if col.col_flags & COLFLAG_NOINSERT != 0 {
            if !xinfo {
                n_hidden += 1;
                continue;
            }
            is_hidden = if col.col_flags & COLFLAG_VIRTUAL != 0 {
                2
            } else if col.col_flags & COLFLAG_STORED != 0 {
                3
            } else {
                1
            };
        }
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
            Load::I((i - n_hidden) as i32),
            Load::S(Some(&col.name)),
            Load::S(Some(column_type(col))),
            Load::I(i32::from(col.not_null != OE_NONE)),
            Load::S(if is_hidden >= 2 {
                None
            } else {
                col.default_text.as_deref()
            }),
            Load::I(k),
        ];
        if xinfo {
            vals.push(Load::I(is_hidden));
        }
        multi_load(p, 1, &vals);
    }
    Ok(())
}

/// `sqlite3ColumnType(pCol, "")`: a custom type as written
/// (COLFLAG_HASTYPE), a standard one in its canonical spelling.
fn column_type(col: &crate::vm::schema::Column) -> &str {
    match col.std_type() {
        Some(z) => z,
        None => col.z_type.as_deref().unwrap_or(""),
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
        if !p.db_schema(i).is_corrupt_object(z)
            && super::ddl::db_objects(p, i)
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
                let pk = t.pk_index().cloned().ok_or_else(|| {
                    super::internal_error("WITHOUT ROWID table without its PRIMARY KEY index")
                })?;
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
                // sqlite3CreateForeignKey checked every child column.
                .ok_or_else(|| super::internal_error("foreign key child column"))?;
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

/// A hash.c `Hash` kept in step with a schema's `tblHash` across the
/// connection's schema changes: its iteration order depends on the history
/// of insertions and removals (the bucket count only grows), not just on
/// the catalog. The keys are lower-cased.
#[derive(Debug, Clone, Default)]
pub struct HashMirror {
    /// The keys in iteration order (the members of a bucket are adjacent).
    list: Vec<String>,
    /// `htsize`.
    htsize: usize,
}

impl HashMirror {
    /// A hash into which `keys` were inserted in order.
    pub fn fresh<'a>(keys: impl IntoIterator<Item = &'a str>) -> HashMirror {
        let mut h = HashMirror::default();
        for k in keys {
            h.insert(k);
        }
        h
    }

    /// `insertElement` of an element of bucket `b` (with `htsize` buckets).
    fn insert_element(&mut self, key: String) {
        if self.htsize > 0 {
            let b = str_hash(&key) as usize % self.htsize;
            if let Some(i) = self
                .list
                .iter()
                .position(|k| str_hash(k) as usize % self.htsize == b)
            {
                self.list.insert(i, key);
                return;
            }
        }
        self.list.insert(0, key);
    }

    /// `sqlite3HashInsert` of a new key (an existing one keeps its place).
    pub fn insert(&mut self, key: &str) {
        let key = key.to_ascii_lowercase();
        if self.list.contains(&key) {
            return;
        }
        let count = self.list.len() + 1;
        if count >= 5 && count > 2 * self.htsize {
            // rehash: SQLITE_MALLOC_SOFT_LIMIT / sizeof(struct _ht).
            let new_size = (count * 3).min(1024 / 16);
            if new_size != self.htsize {
                self.htsize = new_size;
                for k in core::mem::take(&mut self.list) {
                    self.insert_element(k);
                }
            }
        }
        self.insert_element(key);
    }

    /// `sqlite3HashInsert(pH, key, 0)`: remove a key.
    pub fn remove(&mut self, key: &str) {
        let key = key.to_ascii_lowercase();
        self.list.retain(|k| *k != key);
    }

    /// Bring the hash in step with the keys the catalog now holds: the
    /// removed keys leave, the new ones are inserted in catalog order.
    pub fn sync<'a>(&mut self, keys: impl IntoIterator<Item = &'a str> + Clone) {
        let now: Vec<String> = keys
            .clone()
            .into_iter()
            .map(str::to_ascii_lowercase)
            .collect();
        let gone: Vec<String> = self
            .list
            .iter()
            .filter(|k| !now.contains(k))
            .cloned()
            .collect();
        for k in gone {
            self.remove(&k);
        }
        for k in &now {
            self.insert(k);
        }
    }

    /// The keys in iteration order.
    pub fn order(&self) -> &[String] {
        &self.list
    }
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
            // (A fixed, valid definition.)
            let mut t = crate::vm::schema::start_table(&ct, 1)
                .ok_or_else(|| super::internal_error("schema table definition"))?;
            t.i_db = i_db;
            Ok(t)
        }
        _ => Err(super::internal_error("schema table definition")),
    }
}

/// `tblHash` of database `i_db`, in hash iteration order, as a fresh
/// connection loads it (`sqlite3InitOne`: the schema table first, then
/// every table and view in `sqlite_schema` rowid order). `Unsupported`
/// when the main schema holds a table the VM does not model (virtual
/// tables included).
pub(super) fn tbl_hash(p: &Parse, i_db: i32) -> Result<Vec<HashTab>> {
    let mut list = alloc::vec![HashTab::Table(Rc::new(schema_table(i_db)?))];
    let objects: &[crate::schema::SchemaObject] = if i_db == 0 {
        &p.ddl.objects
    } else {
        p.ddl
            .aux_objects
            .get(i_db as usize - 1)
            .map_or(&[], |o| &o[..])
    };
    let schema = p.db_schema(i_db);
    {
        // (An object whose text is corrupt is not in the partial schema
        // `SQLITE_NoSchemaError` loads.)
        for o in objects
            .iter()
            .filter(|o| !schema.is_corrupt_object(&o.name))
        {
            match o.obj_type {
                ObjectType::Table => match schema.find_table(&o.name) {
                    Some(t) => list.push(HashTab::Table(Rc::clone(t))),
                    None => {
                        let t = schema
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
        for o in objects
            .iter()
            .filter(|o| o.obj_type == ObjectType::Index && !schema.is_corrupt_object(&o.name))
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
    // The connection's mirror of this `tblHash` (its history), when it
    // holds every table; else the order of a fresh load.
    let mirrored = p
        .ddl
        .tbl_hash_order
        .get(i_db as usize)
        .and_then(Option::as_ref)
        .and_then(|ord| {
            let pos: Option<Vec<usize>> = names
                .iter()
                .map(|n| ord.iter().position(|k| k.eq_ignore_ascii_case(n)))
                .collect();
            let pos = pos?;
            let mut idx: Vec<usize> = (0..names.len()).collect();
            idx.sort_by_key(|&i| pos[i]);
            Some(idx)
        });
    let order = mirrored.unwrap_or_else(|| sqlite_hash_order(&names));
    Ok(order.into_iter().map(|i| list[i].clone()).collect())
}

/// `sqlite3FindTable(db, z, zDb)` over the `tblHash`es: the database
/// and name of the table (the catalog tables answer to their aliases).
fn find_table_hash(p: &Parse, z: &str, z_db: Option<&str>) -> Result<Option<(i32, String)>> {
    let find = |i: i32, name: &str| -> Result<Option<(i32, String)>> {
        Ok(tbl_hash(p, i)?
            .into_iter()
            .find(|t| t.name().eq_ignore_ascii_case(name))
            .map(|t| (i, String::from(t.name()))))
    };
    let catalog = z.len() >= 7 && z[..7].eq_ignore_ascii_case("sqlite_");
    let tail = if catalog { &z[7..] } else { "" };
    match z_db {
        Some(d) => {
            let Some(i) = p.find_db_name(d) else {
                return Ok(None);
            };
            if let Some(f) = find(i, z)? {
                return Ok(Some(f));
            }
            if catalog {
                if i == 1 {
                    if ["temp_schema", "schema", "master"]
                        .iter()
                        .any(|n| n.eq_ignore_ascii_case(tail))
                    {
                        return find(1, "sqlite_temp_master");
                    }
                } else if tail.eq_ignore_ascii_case("schema") {
                    return find(i, "sqlite_master");
                }
            }
            Ok(None)
        }
        None => {
            for i in core::iter::once(1)
                .chain(core::iter::once(0))
                .chain(2..p.n_db())
            {
                if let Some(f) = find(i, z)? {
                    return Ok(Some(f));
                }
            }
            if catalog {
                if tail.eq_ignore_ascii_case("schema") {
                    return find(0, "sqlite_master");
                } else if tail.eq_ignore_ascii_case("temp_schema") {
                    return find(1, "sqlite_temp_master");
                }
            }
            Ok(None)
        }
    }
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

/// `TF_Shadow` (`sqlite3ShadowTableName`): `z` is `<vtab>_<suffix>` for a
/// virtual table of database `i_db` whose module claims the suffix
/// (`xShadowName`).
fn is_shadow_table(p: &Parse, i_db: i32, z: &str) -> bool {
    let Some(us) = z.rfind('_') else {
        return false;
    };
    let (base, suffix) = (&z[..us], &z[us + 1..]);
    let Some(vt) = p
        .db_schema(i_db)
        .find_vtab(base)
        .and_then(|t| t.vtab.clone())
    else {
        return false;
    };
    let names: &[&str] = match vt.z_mod_name.as_str() {
        "fts5" => &["config", "content", "data", "docsize", "idx"],
        // fts3ShadowName.
        "fts3" | "fts4" => &["content", "docsize", "segdir", "segments", "stat"],
        "rtree" | "rtree_i32" | "geopoly" => &["node", "parent", "rowid"],
        _ => &[],
    };
    names.iter().any(|s| s.eq_ignore_ascii_case(suffix))
}

/// `case PragTyp_TABLE_LIST`.
fn pragma_table_list(p: &mut Parse, z_db: Option<&str>, z_right: Option<&str>) -> Result<()> {
    use crate::vm::schema::TF_WITHOUT_ROWID;
    p.n_mem = 6;
    let dbs: Vec<(i32, String)> = (0..p.n_db())
        .map(|i| (i, String::from(p.db_name(i))))
        .filter(|(_, n)| z_db.is_none_or(|z| z.eq_ignore_ascii_case(n)))
        .collect();
    // sqlite3CodeVerifyNamedSchema: every open database.
    for &(i, _) in &dbs {
        if db_is_open(p, i) {
            p.code_verify_schema(i);
        }
    }
    for (ii, z_db_name) in &dbs {
        let (ii, z_db_name) = (*ii, z_db_name.as_str());
        let entries = tbl_hash(p, ii)?;
        // Ensure that the Table.nCol field is initialized for all views: a
        // `SELECT*FROM` of the first view still at 0 columns, once per
        // table (a view that fails to compile stays at 0, and is retried).
        let mut n_cols: Vec<Option<i32>> = entries
            .iter()
            .map(|t| match t {
                HashTab::View(_) => None,
                HashTab::Table(t) | HashTab::Vtab(t) => Some(t.n_col()),
            })
            .collect();
        for _ in 0..entries.len() {
            let Some(k) = n_cols.iter().position(Option::is_none) else {
                break;
            };
            let view = p.db_schema(ii).find_view(entries[k].name()).cloned();
            // (HashTab::View entries are the schema's views.)
            let Some(view) = view else {
                return Err(super::internal_error("table_list view not in the schema"));
            };
            let saved = core::mem::replace(&mut p.vars.fixed_db, (ii != 1).then_some(ii));
            let saved_err = (p.z_err_msg.take(), p.err_offset);
            let r =
                super::auth::without_auth(p, |p| super::subquery::view_get_column_names(p, &view));
            p.vars.fixed_db = saved;
            (p.z_err_msg, p.err_offset) = saved_err;
            // Every view compiled on the way (the views it reads) has its
            // nCol set too.
            for (z, n) in core::mem::take(&mut p.sq.views_computed) {
                for (j, e) in entries.iter().enumerate() {
                    if matches!(e, HashTab::View(_)) && e.name().eq_ignore_ascii_case(&z) {
                        n_cols[j].get_or_insert(n);
                    }
                }
            }
            match r {
                Ok(t) => n_cols[k] = Some(t.n_col()),
                Err(Error::Unsupported(m)) => return Err(Error::Unsupported(m)),
                Err(_) => {}
            }
        }
        for (k, t) in entries.into_iter().enumerate() {
            if z_right.is_some_and(|z| !z.eq_ignore_ascii_case(t.name())) {
                continue;
            }
            let HashTab::Table(tab) = t else {
                let z_type = if matches!(t, HashTab::View(_)) {
                    "view"
                } else {
                    "virtual"
                };
                let name = String::from(t.name());
                multi_load(
                    p,
                    1,
                    &[
                        Load::S(Some(z_db_name)),
                        Load::S(Some(preferred_table_name(&name))),
                        Load::S(Some(z_type)),
                        Load::I(n_cols[k].unwrap_or(0)),
                        Load::I(0),
                        Load::I(0),
                    ],
                );
                continue;
            };
            multi_load(
                p,
                1,
                &[
                    Load::S(Some(z_db_name)),
                    Load::S(Some(preferred_table_name(&tab.name))),
                    Load::S(Some(if is_shadow_table(p, ii, &tab.name) {
                        "shadow"
                    } else {
                        "table"
                    })),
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
fn pragma_foreign_key_check(
    p: &mut Parse,
    z_right: Option<&str>,
    i_db: i32,
    z_db: Option<&str>,
) -> Result<()> {
    use super::build::{
        sqlite3_index_affinity_str, sqlite3_open_table, sqlite3_vdbe_set_p4_key_info,
    };
    use super::fkey::sqlite3_fk_locate_index;
    let reg_result = p.n_mem + 1;
    p.n_mem += 4;
    p.n_mem += 1;
    let reg_row = p.n_mem;
    let tables: Vec<Rc<Table>> = match z_right {
        // sqlite3LocateTable(pParse, 0, zRight, zDb).
        Some(z) => match locate_table_noerr(p, z, z_db)? {
            Some(t) => alloc::vec![t],
            None => {
                let msg = match z_db {
                    Some(d) => format!("no such table: {d}.{z}"),
                    None => format!("no such table: {z}"),
                };
                p.error_msg(msg.clone());
                return Err(Error::Error(msg));
            }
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
        // (A view or a virtual table has no foreign keys.)
        if tab.p_fkey.is_empty() || tab.vtab.is_some() {
            continue;
        }
        let i_db = tab.i_db.max(0);
        p.code_verify_schema(i_db);
        p.touch_register(tab.n_col() + reg_row);
        sqlite3_open_table(p, 0, i_db, &tab, OP_OpenRead);
        p.v.load_string(reg_result, &tab.name);
        let mut parents: Vec<FkParent> = Vec::new();
        for (k, fk) in tab.p_fkey.iter().enumerate() {
            let i = k as i32 + 1;
            // sqlite3FindTable(db, pFK->zTo, zDb): the child's database.
            let schema = p.db_schema(i_db);
            let Some(parent) = schema.find_table(&fk.z_to).cloned() else {
                if schema.find_view(&fk.z_to).is_some()
                    || schema.find_vtab(&fk.z_to).is_some()
                    || schema.has_unported(&fk.z_to)
                {
                    // A view or a virtual table: no INTEGER PRIMARY KEY and
                    // no index (sqlite3FkLocateIndex).
                    let msg = format!(
                        "foreign key mismatch - \"{}\" referencing \"{}\"",
                        fk.z_from.replace('"', "\"\""),
                        fk.z_to.replace('"', "\"\"")
                    );
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
                parents.push((None, None, None));
                continue;
            };
            // sqlite3FkLocateIndex finds the child table (`pFKey->pFrom`)
            // in `p.schema`: the child's database for its duration.
            let saved = core::mem::replace(&mut p.schema, schema);
            let located = sqlite3_fk_locate_index(p, &parent, fk, true);
            p.schema = saved;
            match located? {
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
                // sqlite3FkLocateIndex raised "foreign key mismatch" itself
                // (its `Ok(None)` is for a parse with triggers disabled,
                // which a PRAGMA never is).
                None => return Err(super::internal_error("FK index with triggers disabled")),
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
                    // sqlite3CreateForeignKey checked every child column
                    // when the table was created (or its schema read).
                    None => tab
                        .column_index(&fk.child_cols[j])
                        .ok_or_else(|| super::internal_error("foreign key child column"))?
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
    let col = &tab.a_col[j];
    let d = match &col.generated {
        Some(g) => super::generated::gen_value_expr(g),
        None => col.default.as_ref(),
    };
    Ok(d.and_then(|e| value_from_expr(e, col.affinity))
        .map_or(5, |m| m.value_type()))
}

/// `e` without its parentheses.
fn skip_paren(mut e: &Expr) -> &Expr {
    while let Expr::Paren(i) = e {
        e = i;
    }
    e
}

/// `valueFromExpr` (vdbemem.c) without a STAT4 context: the value of a
/// literal-shaped expression with `affinity` applied, `None` for any other
/// shape (the parentheses the AST keeps are transparent, as they are to
/// SQLite's parser).
fn value_from_expr(e: &Expr, affinity: u8) -> Option<crate::vm::vdbe::mem::Mem> {
    use crate::vm::vdbe::mem::{MEM_INT, MEM_INTREAL, MEM_REAL, MEM_STR, Mem, mem_set_type_flag};
    let mut e = e;
    // TK_UPLUS / TK_SPAN (and the parentheses).
    while let Expr::Paren(x)
    | Expr::Unary {
        op: UnaryOp::Identity,
        expr: x,
    } = e
    {
        e = x;
    }
    if let Expr::Cast { expr, type_name } = e {
        let (aff, _) = crate::vm::schema::sqlite3_affinity_type(type_name);
        let mut m = value_from_expr(expr, SQLITE_AFF_BLOB)?;
        m.cast(aff);
        m.apply_affinity(affinity);
        return Some(m);
    }
    // Negative numbers in a single step (TK_UMINUS of TK_INTEGER/TK_FLOAT).
    let (lit, neg) = match e {
        Expr::Literal(l, _) => (Some(l), false),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
        } => match skip_paren(expr) {
            Expr::Literal(l @ (Literal::Integer(_) | Literal::Real(_)), _) => (Some(l), true),
            _ => (None, true),
        },
        _ => (None, false),
    };
    let mut m = Mem::default();
    match lit {
        Some(l @ (Literal::Integer(_) | Literal::Real(_) | Literal::Str(_))) => {
            match l {
                Literal::Integer(i) => m.set_int(if neg { i.wrapping_neg() } else { *i }),
                Literal::Real(r) => m.set_real(if neg { -r } else { *r }),
                Literal::Str(s) => m.set_str(s.as_bytes()),
                _ => {}
            }
            if affinity == SQLITE_AFF_BLOB {
                if matches!(l, Literal::Integer(_)) {
                    m.apply_affinity(SQLITE_AFF_NUMERIC);
                }
            } else {
                m.apply_affinity(affinity);
            }
            if m.flags & (MEM_INT | MEM_INTREAL | MEM_REAL) != 0 {
                m.flags &= !MEM_STR;
            }
        }
        // Multiple negative signs (`-(-5)`, `-'x'`).
        None if neg => {
            let Expr::Unary { expr, .. } = e else {
                return None;
            };
            m = value_from_expr(expr, affinity)?;
            m.numerify();
            if m.flags & MEM_REAL != 0 {
                m.r = -m.r;
            } else if m.i == i64::MIN {
                m.r = -(i64::MIN as f64);
                mem_set_type_flag(&mut m, MEM_REAL);
            } else {
                m.i = -m.i;
            }
            m.apply_affinity(affinity);
        }
        Some(Literal::Null) => m.set_null(),
        Some(Literal::Blob(b)) => m.set_blob(b),
        Some(Literal::Boolean(b)) => {
            m.set_int(i64::from(*b));
            m.apply_affinity(affinity);
        }
        None => return None,
    }
    Some(m)
}

/// `case PragTyp_INTEGRITY_CHECK` (`integrity_check` / `quick_check`).
fn pragma_integrity_check(
    p: &mut Parse,
    pr: &ast::Pragma,
    has_id2: bool,
    i_db: i32,
    z_right: Option<&str>,
) -> Result<()> {
    let is_quick = pr.name.as_bytes()[0].eq_ignore_ascii_case(&b'q');
    p.n_mem = 6;
    let mut mx_err = SQLITE_INTEGRITY_CHECK_ERROR_MAX;
    // pObjTab: the one table to check (its database and name).
    let mut obj_tab: Option<(i32, String)> = None;
    if let Some(z) = z_right {
        // sqlite3GetInt32(pValue->z): the source text from the number token
        // (after a sign), its leading integer (`1.5` is 1); a name or a
        // string is no number.
        let numeric = match &pr.value {
            Some(Expr::Unary {
                op: UnaryOp::Negate | UnaryOp::Identity,
                expr,
            }) => {
                matches!(
                    &**expr,
                    Expr::Literal(Literal::Integer(_) | Literal::Real(_), _)
                )
            }
            Some(Expr::Literal(Literal::Integer(_) | Literal::Real(_), _)) => true,
            _ => false,
        };
        let tok = if numeric {
            pragma_value_token(p).or_else(|| Some(String::from(z.trim_start_matches('-'))))
        } else {
            None
        };
        match tok.as_deref().and_then(sqlite3_get_int32) {
            Some(n) => {
                mx_err = if n <= 0 {
                    SQLITE_INTEGRITY_CHECK_ERROR_MAX
                } else {
                    n
                };
            }
            None => {
                // sqlite3LocateTable(pParse, 0, zRight, zDb)
                let z_db = has_id2.then(|| String::from(p.db_name(i_db)));
                match find_table_hash(p, z, z_db.as_deref())? {
                    Some(found) => obj_tab = Some(found),
                    None => {
                        return Err(Error::Error(match z_db {
                            Some(d) => format!("no such table: {d}.{z}"),
                            None => format!("no such table: {z}"),
                        }));
                    }
                }
            }
        }
    }
    p.v.add_op2(OP_Integer, mx_err - 1, 1);
    let skip = |i: i32, t: &HashTab| match &obj_tab {
        Some((d, n)) => *d != i || !t.name().eq_ignore_ascii_case(n),
        None => false,
    };
    let dbs: Vec<(i32, String)> = (0..p.n_db())
        .filter(|&i| !has_id2 || i == i_db)
        .map(|i| (i, String::from(p.db_name(i))))
        .collect();
    for (i, z_db_sname) in dbs {
        let z_db_sname = z_db_sname.as_str();
        let tbls = tbl_hash(p, i)?;
        p.code_verify_schema(i);
        p.ok_const_factor = false;
        // The root pages of every table and index.
        let mut a_root: Vec<u32> = Vec::new();
        if obj_tab.is_some() {
            a_root.push(0);
        }
        for t in &tbls {
            if skip(i, t) {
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
            if skip(i, t) {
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
                    .ok_or_else(|| {
                        super::internal_error("WITHOUT ROWID table without its PRIMARY KEY index")
                    })? as i32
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
            if skip(i, t) {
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
            if skip(i, t) {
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
        Some(tab.pk_index().cloned().ok_or_else(|| {
            super::internal_error("WITHOUT ROWID table without its PRIMARY KEY index")
        })?)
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
            col_e_ctype(col.std_type())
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

// ---------------------------------------------------------------------
// The pragmas that read or change the connection (`db`, its pagers).
//
// `sqlite3Pragma` reads and writes `db` while it compiles: a setter's
// effect is a compile-time side effect, and a getter's value is a
// constant of the program. Here the code generator reads the connection
// state the router supplies ([`PragmaConn`]) and records each change it
// makes as a [`PragmaEffect`] on the program (`Vdbe::pragma_effects`),
// which the router applies to the connection.

/// `db->flags` bits (sqliteInt.h) of the flag pragmas (pragma.h `iArg`)
/// and of the others `sqlite3Pragma` reads or changes.
#[allow(non_upper_case_globals, missing_docs)]
pub mod db_flags {
    pub const SQLITE_WriteSchema: u64 = 0x0000_0001;
    pub const SQLITE_FullColNames: u64 = 0x0000_0004;
    pub const SQLITE_FullFSync: u64 = 0x0000_0008;
    pub const SQLITE_CkptFullFSync: u64 = 0x0000_0010;
    pub const SQLITE_CacheSpill: u64 = 0x0000_0020;
    pub const SQLITE_ShortColNames: u64 = 0x0000_0040;
    pub const SQLITE_TrustedSchema: u64 = 0x0000_0080;
    pub const SQLITE_NullCallback: u64 = 0x0000_0100;
    pub const SQLITE_IgnoreChecks: u64 = 0x0000_0200;
    pub const SQLITE_ReverseOrder: u64 = 0x0000_1000;
    pub const SQLITE_RecTriggers: u64 = 0x0000_2000;
    pub const SQLITE_ForeignKeys: u64 = 0x0000_4000;
    pub const SQLITE_AutoIndex: u64 = 0x0000_8000;
    pub const SQLITE_DeferFKs: u64 = 0x0008_0000;
    pub const SQLITE_QueryOnly: u64 = 0x0010_0000;
    pub const SQLITE_CellSizeCk: u64 = 0x0020_0000;
    pub const SQLITE_LegacyAlter: u64 = 0x0400_0000;
    pub const SQLITE_NoSchemaError: u64 = 0x0800_0000;
    pub const SQLITE_Defensive: u64 = 0x1000_0000;
    pub const SQLITE_CountRows: u64 = 0x1_0000_0000;
    pub const SQLITE_ReadUncommit: u64 = 0x4_0000_0000;
}
use db_flags::*;

/// The connection state `sqlite3Pragma` reads while it compiles (`db`
/// and the main database's pager), supplied by the router.
#[derive(Debug, Clone)]
pub struct PragmaConn {
    /// `db->flags` (the bits of [`db_flags`]).
    pub flags: u64,
    /// `db->autoCommit`.
    pub auto_commit: bool,
    /// `db->busyTimeout`.
    pub busy_timeout: i64,
    /// `sqlite3_soft_heap_limit64(-1)`.
    pub soft_heap_limit: i64,
    /// `sqlite3_hard_heap_limit64(-1)`.
    pub hard_heap_limit: i64,
    /// `sqlite3_limit(db, SQLITE_LIMIT_WORKER_THREADS, -1)`.
    pub threads: i64,
    /// `db->nAnalysisLimit`.
    pub analysis_limit: i64,
    /// The `PRAGMA wal_autocheckpoint` value (0: no hook).
    pub wal_autocheckpoint: i64,
    /// `pDb->pSchema->cache_size` of main.
    pub cache_size: i64,
    /// The pager cache's `szSpill`.
    pub spill_size: i64,
    /// `db->temp_store`.
    pub temp_store: i64,
    /// `pDb->safety_level` of main (`PRAGMA synchronous` + 1).
    pub safety_level: i64,
    /// `sqlite3BtreeSecureDelete(pBt, -1)` of main.
    pub secure_delete: i64,
    /// The main pager's `journalSizeLimit`.
    pub journal_size_limit: i64,
    /// `db->dfltLockMode` / the main pager's locking mode is EXCLUSIVE.
    pub locking_exclusive: bool,
    /// `sqlite3BtreeGetPageSize` of each database (by `iDb`; `None` for
    /// one that is not open).
    pub page_size: Vec<Option<i64>>,
    /// `sqlite3BtreeGetAutoVacuum` of each database (by `iDb`).
    pub auto_vacuum: Vec<Option<i64>>,
    /// `pBt->btsFlags & BTS_PAGESIZE_FIXED` of main: the database has
    /// content (its page size and auto-vacuum mode can no longer change).
    pub page_size_fixed: bool,
    /// `SQLITE_FCNTL_MMAP_SIZE`: `None` when the VFS does not answer it
    /// (an in-memory database).
    pub mmap_size: Option<i64>,
    /// `sqlite3_temp_directory`.
    pub temp_store_directory: Option<String>,
    /// The application-defined functions of the connection (`db->aFunc`
    /// beyond graphitesql's own): name and type (`'s'` or `'a'`).
    pub user_functions: Vec<(String, char)>,
    /// `db->aDb[1].pBt != 0 && <it is in a transaction>`: changing
    /// `temp_store` is refused (`invalidateTempStorage`).
    pub temp_in_tx: bool,
    /// The modules of the connection beyond graphitesql's own (appended:
    /// the shell modules it registered, `carray` once used).
    pub extra_modules: Vec<&'static str>,
    /// (Appended.) The pragma state set on TEMP and the attached databases
    /// (by `iDb`; main's is in the fields above).
    pub db_state: Vec<DbPragmaState>,
}

/// The per-database pragma state (`pDb->pSchema->cache_size`,
/// `pDb->safety_level`, the b-tree and pager settings) a pragma set on
/// TEMP or an attached database; `None`: never set (the value
/// `sqlite3OpenTempDatabase` / `attachFunc` gave it).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DbPragmaState {
    /// `pDb->pSchema->cache_size` (and the pager's cache size).
    pub cache_size: Option<i64>,
    /// The pager cache's `szSpill`.
    pub spill_size: Option<i64>,
    /// `pDb->safety_level`.
    pub safety_level: Option<i64>,
    /// `sqlite3BtreeSecureDelete`.
    pub secure_delete: Option<i64>,
    /// `sqlite3PagerJournalSizeLimit`.
    pub journal_size_limit: Option<i64>,
    /// `sqlite3PagerLockingMode` is EXCLUSIVE.
    pub locking_exclusive: Option<bool>,
    /// `sqlite3BtreeSetMmapLimit`.
    pub mmap_size: Option<i64>,
    /// (Supplied by the connection, not recorded.) The database is in
    /// memory: its pager is a temporary one, with no
    /// `SQLITE_FCNTL_MMAP_SIZE` answer.
    pub in_memory: bool,
}

impl DbPragmaState {
    /// Record `e`, a setter's effect on this database.
    pub fn apply(&mut self, e: &PragmaEffect) {
        match e {
            PragmaEffect::CacheSize(n) => self.cache_size = Some(*n),
            PragmaEffect::SpillSize(n) => self.spill_size = Some(*n),
            PragmaEffect::SafetyLevel(n) => self.safety_level = Some(*n),
            PragmaEffect::SecureDelete(n) => self.secure_delete = Some(*n),
            PragmaEffect::JournalSizeLimit(n) => self.journal_size_limit = Some(*n),
            PragmaEffect::LockingMode(x) => self.locking_exclusive = Some(*x),
            PragmaEffect::MmapSize(n) => self.mmap_size = Some(*n),
            _ => {}
        }
    }
}

/// `SQLITE_DEFAULT_WAL_AUTOCHECKPOINT`.
const SQLITE_DEFAULT_WAL_AUTOCHECKPOINT: i64 = 1000;
/// `SQLITE_MAX_WORKER_THREADS` of the oracle build.
const SQLITE_MAX_WORKER_THREADS: i64 = 8;
/// `SQLITE_MAX_MMAP_SIZE` of the oracle build.
const SQLITE_MAX_MMAP_SIZE: i64 = 0x10_0000_0000;
/// `SQLITE_MAX_DB` (`SQLITE_MAX_ATTACHED + 2`).
const SQLITE_MAX_DB: i32 = 12;
/// The pager's `szExtra` on the oracle build (64-bit `MemPage` plus the
/// pcache header): `numberOfCachePages` divides the cache size in KiB by
/// `szPage + szExtra`.
const PCACHE_SZ_EXTRA: i64 = 136;

impl Default for PragmaConn {
    fn default() -> PragmaConn {
        PragmaConn {
            flags: SQLITE_ShortColNames | SQLITE_CacheSpill | SQLITE_AutoIndex,
            auto_commit: true,
            busy_timeout: 0,
            soft_heap_limit: 0,
            hard_heap_limit: 0,
            threads: 0,
            analysis_limit: 0,
            wal_autocheckpoint: SQLITE_DEFAULT_WAL_AUTOCHECKPOINT,
            cache_size: i64::from(SQLITE_DEFAULT_CACHE_SIZE),
            spill_size: 1,
            temp_store: 0,
            safety_level: 3,
            secure_delete: 0,
            journal_size_limit: -1,
            locking_exclusive: false,
            page_size: alloc::vec![Some(4096)],
            auto_vacuum: alloc::vec![Some(0)],
            page_size_fixed: false,
            mmap_size: None,
            temp_store_directory: None,
            user_functions: Vec::new(),
            temp_in_tx: false,
            extra_modules: Vec::new(),
            db_state: Vec::new(),
        }
    }
}

/// The part of [`PragmaConn`] the connection keeps for the ported pragmas
/// alone (graphitesql has no other use for it).
#[derive(Debug, Clone)]
pub struct PragmaExtra {
    /// The `db->flags` bits of the flag pragmas graphitesql keeps no field
    /// for (`count_changes`, `full_column_names`, `trusted_schema`, …).
    pub flags: u64,
    /// `sqlite3_hard_heap_limit64(-1)`.
    pub hard_heap_limit: i64,
    /// The pager cache's `szSpill`.
    pub spill_size: i64,
    /// The locking mode is EXCLUSIVE.
    pub locking_exclusive: bool,
    /// `sqlite3_temp_directory`.
    pub temp_store_directory: Option<String>,
    /// `PRAGMA journal_mode=OFF` on an in-memory main database.
    pub mem_journal_off: bool,
    /// The memory-map limit (`PRAGMA mmap_size`; graphitesql maps nothing).
    pub mmap_size: i64,
    /// The router's mirror of each database's `tblHash` (by `iDb`).
    pub tbl_hash: Vec<Option<HashMirror>>,
    /// `Connection::vm_aux_gen` when the attached databases' mirrors were
    /// made.
    pub tbl_hash_gen: u64,
    /// The router's capture of a pragma program's result rows
    /// (`Connection::execute_pragma`).
    pub captured: Option<crate::connection::QueryResult>,
    /// `PRAGMA case_sensitive_like` ran with a value: `like` is the
    /// connection's (`sqlite3RegisterLikeFunctions`), no longer the
    /// built-in (constant) one.
    pub like_registered: bool,
    /// (Appended.) The pragma state of TEMP and the attached databases,
    /// by lower-case schema name.
    pub db_state: alloc::collections::BTreeMap<String, DbPragmaState>,
    /// (Appended.) `DBFLAG_EncodingFixed`: a statement has read the schema
    /// (`sqlite3InitCallback` ran), so a `SELECT` no longer reads it at its
    /// prepare.
    pub encoding_fixed: bool,
}

impl Default for PragmaExtra {
    fn default() -> PragmaExtra {
        PragmaExtra {
            // SQLITE_TrustedSchema is off: the `sqlite3` shell's
            // `SQLITE_DBCONFIG_TRUSTED_SCHEMA`.
            flags: SQLITE_ShortColNames | SQLITE_CacheSpill,
            hard_heap_limit: 0,
            spill_size: 1,
            locking_exclusive: false,
            temp_store_directory: None,
            mem_journal_off: false,
            mmap_size: 0,
            tbl_hash: Vec::new(),
            tbl_hash_gen: 0,
            captured: None,
            like_registered: false,
            db_state: alloc::collections::BTreeMap::new(),
            encoding_fixed: false,
        }
    }
}

/// A change `sqlite3Pragma` makes to the connection while it compiles,
/// for the router to carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PragmaEffect {
    /// `db->flags = (db->flags | set) & !clear` (the flag pragmas,
    /// `cache_spill`).
    Flags {
        /// Bits set.
        set: u64,
        /// Bits cleared.
        clear: u64,
    },
    /// `db->nDeferredCons = db->nDeferredImmCons = 0`.
    ResetDeferredCons,
    /// `sqlite3_busy_timeout`.
    BusyTimeout(i64),
    /// `sqlite3_soft_heap_limit64`.
    SoftHeapLimit(i64),
    /// `sqlite3_hard_heap_limit64` (which may lower the soft limit too).
    HardHeapLimit(i64),
    /// `sqlite3_limit(SQLITE_LIMIT_WORKER_THREADS)`.
    Threads(i64),
    /// `db->nAnalysisLimit`.
    AnalysisLimit(i64),
    /// `sqlite3_wal_autocheckpoint` (0: no hook).
    WalAutocheckpoint(i64),
    /// `pDb->pSchema->cache_size` (+ `sqlite3BtreeSetCacheSize`).
    CacheSize(i64),
    /// `sqlite3BtreeSetSpillSize`.
    SpillSize(i64),
    /// `db->temp_store` (after `invalidateTempStorage` closed TEMP).
    TempStore(i64),
    /// `sqlite3_temp_directory`.
    TempStoreDirectory(Option<String>),
    /// `pDb->safety_level` of main.
    SafetyLevel(i64),
    /// `sqlite3BtreeSecureDelete`.
    SecureDelete(i64),
    /// `sqlite3PagerJournalSizeLimit`.
    JournalSizeLimit(i64),
    /// `db->szMmap` / `sqlite3BtreeSetMmapLimit`.
    MmapSize(i64),
    /// `db->dfltLockMode` / `sqlite3PagerLockingMode` (exclusive or not).
    LockingMode(bool),
    /// `db->nextPagesize` / `sqlite3BtreeSetPageSize`.
    PageSize(i64),
    /// `db->nextAutovac` / `sqlite3BtreeSetAutoVacuum`.
    AutoVacuum(i64),
    /// `sqlite3RegisterLikeFunctions(db, caseSensitive)`.
    CaseSensitiveLike(bool),
    /// `SCHEMA_ENC(db) = enc` on a database without content (the
    /// `PRAGMA encoding` name).
    Encoding(String),
    /// (Appended.) The effect, of a per-database setter, on database
    /// `iDb` (TEMP or an attached database) rather than main.
    Db(i32, alloc::boxed::Box<PragmaEffect>),
}

/// The connection state of the program being coded (the default one for a
/// program compiled without the router's context).
fn conn(p: &Parse) -> PragmaConn {
    p.ddl.pragma_conn.clone().unwrap_or_default()
}

/// `case PragTyp_FLAG`.
fn pragma_flag(p: &mut Parse, pp: &PragmaName, z_right: Option<&str>) {
    let c = conn(p);
    match z_right {
        None => {
            set_pragma_result_column_names(p, pp);
            return_single_int(p, i64::from(c.flags & pp.i_arg != 0));
        }
        Some(z) => {
            let mut mask = pp.i_arg;
            if !c.auto_commit {
                // Foreign key support may not be enabled or disabled while
                // not in auto-commit mode.
                mask &= !SQLITE_ForeignKeys;
            }
            if sqlite3_get_boolean(z, 0) {
                if mask & SQLITE_WriteSchema == 0 || c.flags & SQLITE_Defensive == 0 {
                    p.v.pragma_effects.push(PragmaEffect::Flags {
                        set: mask,
                        clear: 0,
                    });
                }
            } else {
                p.v.pragma_effects.push(PragmaEffect::Flags {
                    set: 0,
                    clear: mask,
                });
                if mask == SQLITE_DeferFKs {
                    p.v.pragma_effects.push(PragmaEffect::ResetDeferredCons);
                }
                // `writable_schema = RESET` resets the schemas: the router
                // re-reads its catalog after every pragma anyway.
            }
            p.v.add_op0(OP_Expire);
        }
    }
}

/// `numberOfCachePages`: the page cache size in pages.
fn number_of_cache_pages(cache_size: i64, page_size: i64) -> i64 {
    if cache_size >= 0 {
        cache_size
    } else {
        ((-1024 * cache_size) / (page_size + PCACHE_SZ_EXTRA)).min(1_000_000_000)
    }
}

/// `sqlite3PcacheSetSpillsize(p, 0)`'s answer: the spill threshold.
fn spill_threshold(c: &PragmaConn) -> i64 {
    let page_size = c.page_size.first().copied().flatten().unwrap_or(4096);
    c.spill_size
        .max(number_of_cache_pages(c.cache_size, page_size))
}

/// `sqlite3OsAccess(db->pVfs, z, SQLITE_ACCESS_READWRITE)` of the unix
/// VFS (`access(z, W_OK|R_OK)`): whether `z` exists and the process may
/// read and write it. Without `std` there is no file system to ask.
#[cfg(all(feature = "std", any(unix, target_os = "fullrust")))]
fn sqlite3_os_access_readwrite(z: &str) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::metadata(z) else {
        return false;
    };
    let mode = m.mode();
    // The effective user and group: the owner of `/proc/self`.
    match std::fs::metadata("/proc/self") {
        Ok(me) if me.uid() == 0 => true,
        Ok(me) if me.uid() == m.uid() => mode & 0o600 == 0o600,
        Ok(me) if me.gid() == m.gid() => mode & 0o060 == 0o060,
        Ok(_) => mode & 0o006 == 0o006,
        Err(_) => !m.permissions().readonly(),
    }
}

/// `sqlite3OsAccess(db->pVfs, z, SQLITE_ACCESS_READWRITE)`.
#[cfg(all(feature = "std", not(any(unix, target_os = "fullrust"))))]
fn sqlite3_os_access_readwrite(z: &str) -> bool {
    std::fs::metadata(z).is_ok_and(|m| !m.permissions().readonly())
}

/// `sqlite3OsAccess(db->pVfs, z, SQLITE_ACCESS_READWRITE)`: no file system.
#[cfg(not(feature = "std"))]
fn sqlite3_os_access_readwrite(_z: &str) -> bool {
    false
}

/// The pager and schema state of one database (`db->aDb[iDb]`) that the
/// per-database pragmas report.
struct DbPragma {
    /// `pDb->pSchema->cache_size`.
    cache_size: i64,
    /// `pDb->safety_level`.
    safety_level: i64,
    /// `sqlite3BtreeSecureDelete(pBt, -1)`.
    secure_delete: i64,
    /// `sqlite3PagerJournalSizeLimit(pPager, -2)`.
    journal_size_limit: i64,
    /// `sqlite3PagerLockingMode(pPager, QUERY)` is EXCLUSIVE.
    locking_exclusive: bool,
    /// The pager is a temporary or in-memory one (`pPager->tempFile`),
    /// whose locking mode is always EXCLUSIVE.
    temp_file: bool,
    /// The `SQLITE_FCNTL_MMAP_SIZE` answer (`None`: the VFS has none).
    mmap_size: Option<i64>,
    /// `sqlite3BtreeGetPageSize`.
    page_size: i64,
}

/// The state of database `i_db` (see [`DbPragma`]): main's from
/// [`PragmaConn`]; TEMP and the attached databases keep the values
/// `sqlite3OpenTempDatabase` / `attachFunc` give them, plus what the
/// schema-less setters propagate to every database (`secure_delete`,
/// `locking_mode`, `mmap_size`) and what their own setters recorded
/// ([`PragmaConn::db_state`]).
fn db_pragma(p: &Parse, c: &PragmaConn, i_db: i32) -> DbPragma {
    let mut d = db_pragma_default(p, c, i_db);
    if i_db != 0
        && let Some(st) = c.db_state.get(i_db as usize)
    {
        if let Some(v) = st.cache_size {
            d.cache_size = v;
        }
        if let Some(v) = st.safety_level {
            d.safety_level = v;
        }
        if let Some(v) = st.secure_delete {
            d.secure_delete = v;
        }
        if let Some(v) = st.journal_size_limit {
            d.journal_size_limit = v;
        }
        if let Some(v) = st.locking_exclusive
            && !d.temp_file
        {
            d.locking_exclusive = v;
        }
        if let Some(v) = st.mmap_size
            && d.mmap_size.is_some()
        {
            d.mmap_size = Some(v);
        }
    }
    d
}

/// [`db_pragma`] before the setters of the database itself.
fn db_pragma_default(p: &Parse, c: &PragmaConn, i_db: i32) -> DbPragma {
    let page_size = c
        .page_size
        .get(i_db as usize)
        .copied()
        .flatten()
        .unwrap_or(4096);
    match i_db {
        0 => {
            // An in-memory main database (the router supplies no mmap
            // answer for it) has a temporary pager.
            let temp_file = c.mmap_size.is_none();
            DbPragma {
                cache_size: c.cache_size,
                safety_level: c.safety_level,
                secure_delete: c.secure_delete,
                journal_size_limit: c.journal_size_limit,
                locking_exclusive: temp_file || c.locking_exclusive,
                temp_file,
                mmap_size: c.mmap_size,
                page_size,
            }
        }
        // sqlite3OpenTempDatabase: PAGER_SYNCHRONOUS_OFF, a temporary
        // file (not open yet: no mmap answer); the schema was loaded
        // before the b-tree existed, so its cache_size stays 0.
        1 => DbPragma {
            cache_size: 0,
            safety_level: 1,
            secure_delete: if p.ddl.temp_open { c.secure_delete } else { 0 },
            journal_size_limit: -1,
            locking_exclusive: true,
            temp_file: true,
            mmap_size: None,
            page_size,
        },
        // attachFunc: SQLITE_DEFAULT_SYNCHRONOUS+1, main's secure_delete,
        // db->dfltLockMode, db->szMmap; sqlite3InitOne: the default cache
        // size.
        _ => {
            let in_memory = c.db_state.get(i_db as usize).is_some_and(|s| s.in_memory);
            DbPragma {
                cache_size: i64::from(SQLITE_DEFAULT_CACHE_SIZE),
                safety_level: 3,
                secure_delete: c.secure_delete,
                journal_size_limit: -1,
                locking_exclusive: in_memory || c.locking_exclusive,
                temp_file: in_memory,
                mmap_size: (!in_memory).then_some(c.mmap_size.unwrap_or(0)),
                page_size,
            }
        }
    }
}

/// The pragmas whose program reads or changes the connection
/// (`PragTyp_*` cases of `sqlite3Pragma` other than the schema ones).
/// `Ok(false)` when `pp` is not one of them.
fn pragma_conn_case(
    p: &mut Parse,
    pp: &PragmaName,
    z_right: Option<&str>,
    i_db: i32,
    has_id2: bool,
) -> Result<bool> {
    let c = conn(p);
    // The effect of a setter on database `i_db`.
    let on_db = |e: PragmaEffect| {
        if i_db == 0 {
            e
        } else {
            PragmaEffect::Db(i_db, alloc::boxed::Box::new(e))
        }
    };
    // The page size and auto-vacuum mode of TEMP or an attached database
    // are not changed by graphitesql: declined.
    let main_only = |i_db: i32| {
        if i_db == 0 {
            Ok(())
        } else {
            Err(Error::Unsupported(
                "vm: PRAGMA setting the state of a non-main database",
            ))
        }
    };
    let d = db_pragma(p, &c, i_db);
    match pp.e_prag_typ {
        PragTyp::Flag => pragma_flag(p, pp, z_right),
        PragTyp::BusyTimeout => {
            let mut v = c.busy_timeout;
            if let Some(n) = z_right.and_then(sqlite3_get_int32) {
                // sqlite3_busy_timeout: a non-positive timeout clears it.
                v = i64::from(n.max(0));
                p.v.pragma_effects.push(PragmaEffect::BusyTimeout(v));
            }
            return_single_int(p, v);
        }
        PragTyp::SoftHeapLimit => {
            let mut v = c.soft_heap_limit;
            if let Some((0, n)) = z_right.map(sqlite3_dec_or_hex_to_i64)
                && n >= 0
            {
                // sqlite3_soft_heap_limit64: capped by the hard limit.
                let hard = c.hard_heap_limit;
                v = if hard > 0 && (n > hard || n == 0) {
                    hard
                } else {
                    n
                };
                p.v.pragma_effects.push(PragmaEffect::SoftHeapLimit(v));
            }
            return_single_int(p, v);
        }
        PragTyp::HardHeapLimit => {
            let mut v = c.hard_heap_limit;
            if let Some((0, n)) = z_right.map(sqlite3_dec_or_hex_to_i64)
                && n > 0
                && (v == 0 || v > n)
            {
                v = n;
                p.v.pragma_effects.push(PragmaEffect::HardHeapLimit(n));
            }
            return_single_int(p, v);
        }
        PragTyp::Threads => {
            let mut v = c.threads;
            if let Some((0, n)) = z_right.map(sqlite3_dec_or_hex_to_i64)
                && n >= 0
            {
                v = (n & 0x7fff_ffff).min(SQLITE_MAX_WORKER_THREADS);
                p.v.pragma_effects.push(PragmaEffect::Threads(v));
            }
            return_single_int(p, v);
        }
        PragTyp::AnalysisLimit => {
            let mut v = c.analysis_limit;
            if let Some((0, n)) = z_right.map(sqlite3_dec_or_hex_to_i64)
                && n >= 0
            {
                v = n & 0x7fff_ffff;
                p.v.pragma_effects.push(PragmaEffect::AnalysisLimit(v));
            }
            return_single_int(p, v);
        }
        PragTyp::WalAutocheckpoint => {
            let mut v = c.wal_autocheckpoint;
            if let Some(z) = z_right {
                v = i64::from(sqlite3_atoi(z).max(0));
                p.v.pragma_effects.push(PragmaEffect::WalAutocheckpoint(v));
            }
            return_single_int(p, v);
        }
        PragTyp::CacheSize => match z_right {
            None => return_single_int(p, d.cache_size),
            Some(z) => {
                let n = i64::from(sqlite3_atoi(z));
                p.v.pragma_effects.push(on_db(PragmaEffect::CacheSize(n)));
            }
        },
        PragTyp::DefaultCacheSize => {
            // (The query form is coded by the caller.)
            let Some(z) = z_right else { return Ok(false) };
            let size = sqlite3_atoi(z).unsigned_abs().min(i32::MAX as u32) as i32;
            p.begin_write_operation(false, i_db);
            p.v.add_op3(OP_SetCookie, i_db, BTREE_DEFAULT_CACHE_SIZE, size);
            p.v.pragma_effects
                .push(on_db(PragmaEffect::CacheSize(i64::from(size))));
        }
        PragTyp::CacheSpill => {
            match z_right {
                None => {
                    let v = if c.flags & SQLITE_CacheSpill == 0 {
                        0
                    } else if i_db == 0 {
                        spill_threshold(&c)
                    } else {
                        // sqlite3PcacheSetSpillsize(p, 0): szSpill or the
                        // cache size, whichever is larger.
                        let st = c.db_state.get(i_db as usize);
                        let cache = st
                            .and_then(|s| s.cache_size)
                            .unwrap_or(i64::from(SQLITE_DEFAULT_CACHE_SIZE));
                        number_of_cache_pages(cache, d.page_size)
                            .max(st.and_then(|s| s.spill_size).unwrap_or(1))
                    };
                    return_single_int(p, v);
                }
                Some(z) => {
                    let mut size = 1;
                    if let Some(n) = sqlite3_get_int32(z) {
                        // sqlite3BtreeSetSpillSize(pDb->pBt, size).
                        size = n;
                        if n != 0 {
                            let page_size = if i_db == 0 {
                                c.page_size.first().copied().flatten().unwrap_or(4096)
                            } else {
                                d.page_size
                            };
                            let pages = if n < 0 {
                                (-1024 * i64::from(n)) / (page_size + PCACHE_SZ_EXTRA)
                            } else {
                                i64::from(n)
                            };
                            p.v.pragma_effects
                                .push(on_db(PragmaEffect::SpillSize(pages)));
                        }
                    }
                    p.v.pragma_effects
                        .push(if sqlite3_get_boolean(z, u8::from(size != 0)) {
                            PragmaEffect::Flags {
                                set: SQLITE_CacheSpill,
                                clear: 0,
                            }
                        } else {
                            PragmaEffect::Flags {
                                set: 0,
                                clear: SQLITE_CacheSpill,
                            }
                        });
                }
            }
        }
        PragTyp::MmapSize if has_id2 && i_db != 0 => {
            // The limit of one database; TEMP's file is not open (no
            // SQLITE_FCNTL_MMAP_SIZE answer).
            let mut v = d.mmap_size;
            if let Some(z) = z_right {
                let (_, sz) = sqlite3_dec_or_hex_to_i64(z);
                let sz = sz.clamp(0, SQLITE_MAX_MMAP_SIZE);
                p.v.pragma_effects.push(on_db(PragmaEffect::MmapSize(sz)));
                v = v.map(|_| sz);
            }
            if let Some(v) = v {
                return_single_int(p, v);
            }
        }
        PragTyp::MmapSize => {
            let mut v = c.mmap_size;
            if let Some(z) = z_right {
                // SQLITE_MAX_MMAP_SIZE > 0: the limit is recorded (a
                // negative size is the default, 0), capped by the VFS at
                // SQLITE_MAX_MMAP_SIZE. graphitesql maps nothing.
                let (_, mut sz) = sqlite3_dec_or_hex_to_i64(z);
                if sz < 0 {
                    sz = 0;
                }
                let sz = sz.min(SQLITE_MAX_MMAP_SIZE);
                p.v.pragma_effects.push(PragmaEffect::MmapSize(sz));
                v = v.map(|_| sz);
            }
            if let Some(v) = v {
                return_single_int(p, v);
            }
        }
        PragTyp::TempStore => match z_right {
            None => return_single_int(p, c.temp_store),
            Some(z) => {
                // changeTempStorage / getTempStore.
                let b = z.as_bytes();
                let ts = if !b.is_empty() && (b'0'..=b'2').contains(&b[0]) {
                    i64::from(b[0] - b'0')
                } else if z.eq_ignore_ascii_case("file") {
                    1
                } else if z.eq_ignore_ascii_case("memory") {
                    2
                } else {
                    0
                };
                if ts != c.temp_store {
                    if c.temp_in_tx {
                        p.error_msg(String::from(
                            "temporary storage cannot be changed from within a transaction",
                        ));
                        return Ok(true);
                    }
                    p.v.pragma_effects.push(PragmaEffect::TempStore(ts));
                }
            }
        },
        PragTyp::TempStoreDirectory => match z_right {
            None => return_single_text(p, c.temp_store_directory.as_deref()),
            Some(z) => {
                if !z.is_empty() && !sqlite3_os_access_readwrite(z) {
                    p.error_msg(String::from("not a writable directory"));
                    return Ok(true);
                }
                // invalidateTempStorage (SQLITE_TEMP_STORE == 1: unless
                // temp_store is MEMORY): close TEMP. Its error does not stop
                // the directory change.
                if c.temp_store <= 1 && p.ddl.temp_open {
                    if c.temp_in_tx || !c.auto_commit {
                        p.error_msg(String::from(
                            "temporary storage cannot be changed from within a transaction",
                        ));
                    } else {
                        p.v.pragma_effects
                            .push(PragmaEffect::TempStore(c.temp_store));
                    }
                }
                p.v.pragma_effects.push(PragmaEffect::TempStoreDirectory(
                    (!z.is_empty()).then(|| String::from(z)),
                ));
            }
        },
        PragTyp::Synchronous => {
            match z_right {
                None => return_single_int(p, d.safety_level - 1),
                Some(_) if !c.auto_commit => {
                    p.error_msg(String::from(
                        "Safety level may not be changed inside a transaction",
                    ));
                }
                // TEMP keeps PAGER_SYNCHRONOUS_OFF.
                Some(_) if i_db == 1 => {}
                Some(z) => {
                    let mut level = if z.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                        sqlite3_atoi(z)
                    } else {
                        i32::from(get_safety_level(z, false, 1))
                    };
                    // PAGER_SYNCHRONOUS_MASK
                    level = (level + 1) & 0x07;
                    if level == 0 {
                        level = 1;
                    }
                    p.v.pragma_effects
                        .push(on_db(PragmaEffect::SafetyLevel(i64::from(level))));
                }
            }
        }
        PragTyp::SecureDelete => {
            let mut b = -1;
            if let Some(z) = z_right {
                b = if z.eq_ignore_ascii_case("fast") {
                    2
                } else {
                    i64::from(sqlite3_get_boolean(z, 0))
                };
            }
            let v = if b >= 0 {
                // Without a schema name every database takes the setting.
                p.v.pragma_effects.push(if has_id2 {
                    on_db(PragmaEffect::SecureDelete(b))
                } else {
                    PragmaEffect::SecureDelete(b)
                });
                b
            } else {
                d.secure_delete
            };
            return_single_int(p, v);
        }
        PragTyp::JournalSizeLimit => {
            let mut v = d.journal_size_limit;
            if let Some(z) = z_right {
                let (_, mut n) = sqlite3_dec_or_hex_to_i64(z);
                if n < -1 {
                    n = -1;
                }
                // sqlite3PagerJournalSizeLimit: -2 (no argument) queries.
                v = n;
                p.v.pragma_effects
                    .push(on_db(PragmaEffect::JournalSizeLimit(n)));
            }
            return_single_int(p, v);
        }
        PragTyp::LockingMode => {
            let e_mode = z_right.and_then(|z| {
                if z.eq_ignore_ascii_case("exclusive") {
                    Some(true)
                } else if z.eq_ignore_ascii_case("normal") {
                    Some(false)
                } else {
                    None
                }
            });
            let exclusive = match e_mode {
                // "PRAGMA locking_mode": db->dfltLockMode.
                None if !has_id2 => c.locking_exclusive,
                // sqlite3PagerLockingMode(pPager, QUERY).
                None => d.locking_exclusive,
                // A temporary or in-memory pager stays exclusive.
                Some(_) if d.temp_file => true,
                Some(x) => {
                    p.v.pragma_effects.push(if has_id2 {
                        on_db(PragmaEffect::LockingMode(x))
                    } else {
                        PragmaEffect::LockingMode(x)
                    });
                    x
                }
            };
            return_single_text(p, Some(if exclusive { "exclusive" } else { "normal" }));
        }
        PragTyp::PageSize => match z_right {
            None => return_single_int(p, d.page_size),
            Some(z) => {
                // db->nextPagesize, then sqlite3BtreeSetPageSize of the
                // database: once main has content only the former shows.
                if i_db != 0 && !c.page_size_fixed {
                    main_only(i_db)?;
                }
                p.v.pragma_effects
                    .push(PragmaEffect::PageSize(i64::from(sqlite3_atoi(z))));
            }
        },
        PragTyp::AutoVacuum => match z_right {
            None => {
                // (TEMP before its creation: a new, empty database.)
                let av = c.auto_vacuum.get(i_db as usize).copied().flatten();
                return_single_int(p, av.unwrap_or(0));
            }
            Some(z) => {
                main_only(i_db)?;
                // getAutoVacuum
                let e_auto: i32 = if z.eq_ignore_ascii_case("none") {
                    0
                } else if z.eq_ignore_ascii_case("full") {
                    1
                } else if z.eq_ignore_ascii_case("incremental") {
                    2
                } else {
                    let i = sqlite3_atoi(z);
                    if (0..=2).contains(&i) { i } else { 0 }
                };
                p.v.pragma_effects
                    .push(PragmaEffect::AutoVacuum(i64::from(e_auto)));
                // sqlite3BtreeSetAutoVacuum: SQLITE_READONLY once the file
                // has content in the other on/off mode.
                let cur = c.auto_vacuum.first().copied().flatten().unwrap_or(0);
                let rc_ok = !c.page_size_fixed || (e_auto != 0) == (cur != 0);
                if rc_ok && (e_auto == 1 || e_auto == 2) {
                    // setMeta6 (sqlite3VdbeAddOpList: no comments).
                    let i_addr = p.v.current_addr();
                    p.v.add_op2(OP_Transaction, i_db, 1);
                    p.v.add_op3(OP_ReadCookie, i_db, 1, BTREE_LARGEST_ROOT_PAGE);
                    p.v.add_op2(OP_If, 1, i_addr + 4);
                    p.v.add_op2(OP_Halt, 0, OE_ABORT);
                    p.v.add_op3(OP_SetCookie, i_db, BTREE_INCR_VACUUM, e_auto - 1);
                    for a in i_addr..p.v.current_addr() {
                        p.v.get_op(a).comment = None;
                    }
                }
            }
        },
        PragTyp::IncrementalVacuum => {
            let i_limit = match z_right.and_then(sqlite3_get_int32) {
                Some(n) if n > 0 => n,
                _ => 0x7fff_ffff,
            };
            p.begin_write_operation(false, i_db);
            p.v.add_op2(OP_Integer, i_limit, 1);
            let addr = p.v.add_op1(OP_IncrVacuum, i_db);
            p.v.add_op1(OP_ResultRow, 1);
            p.v.add_op2(OP_AddImm, 1, -1);
            p.v.add_op2(OP_IfPos, 1, addr);
            p.v.jump_here(addr);
        }
        PragTyp::CaseSensitiveLike => {
            if let Some(z) = z_right {
                p.v.pragma_effects
                    .push(PragmaEffect::CaseSensitiveLike(sqlite3_get_boolean(z, 0)));
            }
        }
        PragTyp::WalCheckpoint => {
            let i_bt = if has_id2 { i_db } else { SQLITE_MAX_DB };
            let mut e_mode = SQLITE_CHECKPOINT_PASSIVE;
            if let Some(z) = z_right {
                if z.eq_ignore_ascii_case("full") {
                    e_mode = SQLITE_CHECKPOINT_FULL;
                } else if z.eq_ignore_ascii_case("restart") {
                    e_mode = SQLITE_CHECKPOINT_RESTART;
                } else if z.eq_ignore_ascii_case("truncate") {
                    e_mode = SQLITE_CHECKPOINT_TRUNCATE;
                } else if z.eq_ignore_ascii_case("noop") {
                    e_mode = SQLITE_CHECKPOINT_NOOP;
                }
            }
            p.n_mem = 3;
            p.v.add_op3(OP_Checkpoint, i_bt, e_mode, 1);
            p.v.add_op2(OP_ResultRow, 1, 3);
        }
        PragTyp::ShrinkMemory => {}
        PragTyp::Optimize => pragma_optimize(p, z_right, i_db, has_id2)?,
        PragTyp::FunctionList => pragma_function_list(p, &c),
        PragTyp::ModuleList => {
            p.n_mem = 1;
            for z in module_list(&c.extra_modules) {
                multi_load(p, 1, &[Load::S(Some(z))]);
            }
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// `db->aDb[i].pBt != 0`: TEMP only once created.
fn db_is_open(p: &Parse, i: i32) -> bool {
    match i {
        0 => true,
        1 => p.ddl.temp_open,
        _ => (i as usize) <= p.a_db().len(),
    }
}

/// `case PragTyp_JOURNAL_MODE`.
fn pragma_journal_mode(p: &mut Parse, z_right: Option<&str>, mut i_db: i32, mut has_id2: bool) {
    // PAGER_JOURNALMODE_QUERY (-1), or the index of the named mode.
    const MODES: [&str; 6] = ["delete", "persist", "off", "truncate", "memory", "wal"];
    let mut e_mode = match z_right {
        None => -1,
        Some(z) => {
            let n = z.len();
            MODES
                .iter()
                .position(|m| {
                    // sqlite3StrNICmp(zRight, zMode, n)
                    m.len() >= n && m.as_bytes()[..n].eq_ignore_ascii_case(z.as_bytes())
                })
                .map_or(-1, |i| i as i32)
        }
    };
    if e_mode == 2 && conn(p).flags & SQLITE_Defensive != 0 {
        // Journal mode OFF is not allowed in defensive mode.
        e_mode = -1;
    }
    if e_mode == -1 && !has_id2 {
        // "PRAGMA journal_mode" is "PRAGMA main.journal_mode".
        i_db = 0;
        has_id2 = true;
    }
    // A TEMP named in the pragma was opened by sqlite3OpenTempDatabase.
    let temp_named = i_db == 1 && has_id2;
    for ii in (0..p.n_db()).rev() {
        // db->aDb[ii].pBt: TEMP only once created.
        if (db_is_open(p, ii) || (ii == 1 && temp_named)) && (ii == i_db || !has_id2) {
            p.v.add_op3(OP_JournalMode, ii, 1, e_mode);
        }
    }
    p.v.add_op2(OP_ResultRow, 1, 1);
}

/// `SQLITE_DEFAULT_OPTIMIZE_LIMIT`.
const SQLITE_DEFAULT_OPTIMIZE_LIMIT: i32 = 2000;

/// `case PragTyp_OPTIMIZE`. (`TF_MaybeReanalyze`, set when a query used
/// `sqlite_stat1` for a table, is not tracked: no table carries it.)
fn pragma_optimize(p: &mut Parse, z_right: Option<&str>, i_db: i32, has_id2: bool) -> Result<()> {
    use super::build::sqlite3_open_table;
    let c = conn(p);
    let op_mask: u32 = match z_right {
        Some(z) => {
            let m = sqlite3_atoi(z) as u32;
            if m & 0x02 == 0 {
                return Ok(());
            }
            m
        }
        None => 0xfffe,
    };
    let mut n_limit = if op_mask & 0x10 == 0
        || (c.analysis_limit > 0 && c.analysis_limit < i64::from(SQLITE_DEFAULT_OPTIMIZE_LIMIT))
    {
        0
    } else {
        SQLITE_DEFAULT_OPTIMIZE_LIMIT
    };
    let i_tab_cur = p.n_tab;
    p.n_tab += 1;
    let i_db_last = if has_id2 { i_db } else { p.n_db() - 1 };
    let mut n_check = 0;
    let mut n_btree = 0;
    for db in i_db..=i_db_last {
        if db == 1 {
            continue;
        }
        p.code_verify_schema(db);
        for t in tbl_hash(p, db)? {
            // This only works for ordinary tables.
            let HashTab::Table(tab) = t else { continue };
            if tab.name.len() >= 7 && tab.name[..7].eq_ignore_ascii_case("sqlite_") {
                continue;
            }
            let mut sz_threshold = i32::from(tab.n_row_log_est);
            let n_index = tab.p_index.len() as i32;
            if tab.p_index.iter().any(|ix| !ix.has_stat1) {
                // Always analyze if any index lacks statistics.
                sz_threshold = -1;
            }
            if op_mask & 0x10000 == 0 && (tab.p_index.is_empty() || sz_threshold >= 0) {
                continue;
            }
            n_check += 1;
            if n_check == 2 {
                p.begin_write_operation(false, db);
            }
            n_btree += n_index + 1;
            sqlite3_open_table(p, i_tab_cur, db, &tab, OP_OpenRead);
            let next = p.v.current_addr() + 2 + (op_mask & 1) as i32;
            if sz_threshold >= 0 {
                // A 10x size change.
                const I_RANGE: i32 = 33;
                p.v.add_op4_int(
                    OP_IfSizeBetween,
                    i_tab_cur,
                    next,
                    if sz_threshold >= I_RANGE {
                        sz_threshold - I_RANGE
                    } else {
                        -1
                    },
                    sz_threshold + I_RANGE,
                );
            } else {
                p.v.add_op2(OP_Rewind, i_tab_cur, next);
            }
            let w = |z: &str| z.replace('"', "\"\"");
            let sub = format!("ANALYZE \"{}\".\"{}\"", w(p.db_name(db)), w(&tab.name));
            if op_mask & 0x01 != 0 {
                let r1 = p.get_temp_reg();
                p.v.add_op4_str(OP_String8, 0, r1, 0, &sub);
                p.v.add_op2(OP_ResultRow, r1, 1);
            } else {
                p.v.add_op4_str(
                    OP_SqlExec,
                    if n_limit != 0 { 0x02 } else { 0 },
                    n_limit,
                    0,
                    &sub,
                );
            }
        }
    }
    p.v.add_op0(OP_Expire);
    // In a schema with many tables and indexes, scale back the analysis
    // limit.
    if n_limit > 0 && n_btree > 100 {
        n_limit = (100 * n_limit / n_btree).max(100);
        for a in 0..p.v.current_addr() {
            let op = p.v.get_op(a);
            if op.opcode == OP_SqlExec {
                op.p2 = n_limit;
            }
        }
    }
    Ok(())
}

/// `SQLITE_CHECKPOINT_NOOP`.
const SQLITE_CHECKPOINT_NOOP: i32 = -1;
/// `SQLITE_CHECKPOINT_PASSIVE`.
const SQLITE_CHECKPOINT_PASSIVE: i32 = 0;
/// `SQLITE_CHECKPOINT_FULL`.
const SQLITE_CHECKPOINT_FULL: i32 = 1;
/// `SQLITE_CHECKPOINT_RESTART`.
const SQLITE_CHECKPOINT_RESTART: i32 = 2;
/// `SQLITE_CHECKPOINT_TRUNCATE`.
const SQLITE_CHECKPOINT_TRUNCATE: i32 = 3;
/// `BTREE_LARGEST_ROOT_PAGE`.
const BTREE_LARGEST_ROOT_PAGE: i32 = 4;
/// `BTREE_INCR_VACUUM`.
const BTREE_INCR_VACUUM: i32 = 7;
/// `OE_Abort`.
const OE_ABORT: i32 = 2;

// ---------------------------------------------------------------------
// PRAGMA function_list / module_list.

/// Who provides an entry of the oracle's `db->aFunc` / `db->aModule`.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Pv {
    /// graphitesql itself (always built).
    Lib,
    /// graphitesql with the `fts5` feature.
    Fts5,
    /// Not graphitesql: listed only when the application registers a
    /// function of that name (the `sqlite3` shell's own functions).
    No,
}

/// The application-defined functions (`db->aFunc`) of a connection of the
/// oracle `sqlite3` shell, in registration order (`openDatabase`'s
/// per-connection built-ins and built-in extensions, then the shell's
/// `open_db`): name, `nArg`, type, the flags `PRAGMA function_list`
/// prints, and who provides it here. graphitesql lists the entries it
/// provides (and those the application registered) in the iteration order
/// of the oracle's hash, so its output is the oracle's less what it lacks.
#[rustfmt::skip]
static A_FUNC: &[(&str, i16, char, i32, Pv)] = &[
    ("match", 2, 's', 0, Pv::Lib),
    ("fts3_tokenizer", 1, 's', 524288, Pv::Lib),
    ("fts3_tokenizer", 2, 's', 524288, Pv::Lib),
    ("snippet", -1, 's', 0, Pv::Lib),
    ("offsets", 1, 's', 0, Pv::Lib),
    ("matchinfo", 1, 's', 0, Pv::Lib),
    ("matchinfo", 2, 's', 0, Pv::Lib),
    ("optimize", 1, 's', 0, Pv::Lib),
    ("highlight", -1, 's', 0, Pv::Fts5),
    ("bm25", -1, 's', 0, Pv::Fts5),
    ("fts5_get_locale", -1, 's', 0, Pv::Fts5),
    ("fts5", 1, 's', 0, Pv::Fts5),
    ("fts5_source_id", 0, 's', 2099200, Pv::Fts5),
    ("fts5_locale", 2, 's', 3145728, Pv::Fts5),
    ("fts5_insttoken", 1, 's', 2097152, Pv::Fts5),
    ("rtreenode", 2, 's', 0, Pv::Lib),
    ("rtreedepth", 1, 's', 0, Pv::Lib),
    ("rtreecheck", -1, 's', 0, Pv::Lib),
    ("geopoly_area", 1, 's', 2099200, Pv::Lib),
    ("geopoly_blob", 1, 's', 2099200, Pv::Lib),
    ("geopoly_json", 1, 's', 2099200, Pv::Lib),
    ("geopoly_svg", -1, 's', 2099200, Pv::Lib),
    ("geopoly_within", 2, 's', 2099200, Pv::Lib),
    ("geopoly_contains_point", 3, 's', 2099200, Pv::Lib),
    ("geopoly_overlap", 2, 's', 2099200, Pv::Lib),
    ("geopoly_debug", 1, 's', 524288, Pv::Lib),
    ("geopoly_bbox", 1, 's', 2099200, Pv::Lib),
    ("geopoly_xform", 7, 's', 2099200, Pv::Lib),
    ("geopoly_regular", 4, 's', 2099200, Pv::Lib),
    ("geopoly_ccw", 1, 's', 2099200, Pv::Lib),
    ("geopoly_group_bbox", 1, 'a', 2099200, Pv::Lib),
    ("sha1", 1, 's', 2099200, Pv::Lib),
    ("sha1b", 1, 's', 2099200, Pv::Lib),
    ("sha1_query", 1, 's', 524288, Pv::No),
    ("sha3", 1, 's', 2099200, Pv::Lib),
    ("sha3", 2, 's', 2099200, Pv::Lib),
    ("sha3_agg", 1, 'a', 2099200, Pv::No),
    ("sha3_agg", 2, 'a', 2099200, Pv::No),
    ("sha3_query", 1, 's', 524288, Pv::No),
    ("sha3_query", 2, 's', 524288, Pv::No),
    ("stmtrand", 1, 's', 0, Pv::No),
    ("stmtrand", 0, 's', 0, Pv::No),
    ("decimal", 1, 's', 2099200, Pv::Lib),
    ("decimal", 2, 's', 2099200, Pv::Lib),
    ("decimal_exp", 1, 's', 2099200, Pv::Lib),
    ("decimal_exp", 2, 's', 2099200, Pv::Lib),
    ("decimal_cmp", 2, 's', 2099200, Pv::Lib),
    ("decimal_add", 2, 's', 2099200, Pv::Lib),
    ("decimal_sub", 2, 's', 2099200, Pv::Lib),
    ("decimal_mul", 2, 's', 2099200, Pv::Lib),
    ("decimal_pow2", 1, 's', 2099200, Pv::Lib),
    ("decimal_sum", 1, 'w', 2099200, Pv::Lib),
    ("base64", 1, 's', 2623488, Pv::Lib),
    ("is_base85", 1, 's', 2099200, Pv::Lib),
    ("base85", 1, 's', 2623488, Pv::Lib),
    ("regexp", 2, 's', 2099200, Pv::Lib),
    ("regexpi", 2, 's', 2099200, Pv::Lib),
    ("ieee754", 1, 's', 2097152, Pv::Lib),
    ("ieee754", 2, 's', 2097152, Pv::Lib),
    ("ieee754_mantissa", 1, 's', 2097152, Pv::Lib),
    ("ieee754_exponent", 1, 's', 2097152, Pv::Lib),
    ("ieee754_to_blob", 1, 's', 2097152, Pv::Lib),
    ("ieee754_from_blob", 1, 's', 2097152, Pv::Lib),
    ("ieee754_to_int", 1, 's', 2097152, Pv::Lib),
    ("ieee754_from_int", 1, 's', 2097152, Pv::Lib),
    ("ieee754_inc", 2, 's', 2097152, Pv::Lib),
    ("diskused", 1, 's', 524288, Pv::No),
    ("strdup", 1, 's', 0, Pv::No),
    ("tryeval", -1, 's', 0, Pv::No),
    ("expire", 1, 's', 2048, Pv::No),
    ("expire", 2, 's', 2048, Pv::No),
    ("readfile", 1, 's', 524288, Pv::No),
    ("writefile", -1, 's', 524288, Pv::No),
    ("lsmode", 1, 's', 0, Pv::No),
    ("realpath", 1, 's', 0, Pv::No),
    ("zipfile_cds", -1, 's', 0, Pv::No),
    ("zipfile", -1, 'a', 0, Pv::No),
    ("sqlar_compress", 1, 's', 2097152, Pv::No),
    ("sqlar_uncompress", 2, 's', 2097152, Pv::No),
    ("capable", 1, 's', 0, Pv::No),
    ("strtod", 1, 's', 0, Pv::No),
    ("dtostr", 1, 's', 0, Pv::No),
    ("dtostr", 2, 's', 0, Pv::No),
    ("shell_add_schema", 3, 's', 0, Pv::No),
    ("shell_module_schema", 1, 's', 0, Pv::No),
    ("shell_putsnl", 1, 's', 0, Pv::No),
    ("shell_format_schema", 2, 's', 0, Pv::No),
    ("shell_complete_sql", 1, 's', 0, Pv::No),
    ("shell_complete_sql", 2, 's', 0, Pv::No),
    ("usleep", 1, 's', 0, Pv::No),
    ("dualrep", 1, 's', 0, Pv::No),
    ("edit", 1, 's', 0, Pv::No),
    ("edit", 2, 's', 0, Pv::No),
    ("shell_prompt_test", -1, 's', 0, Pv::No),
    ("shell_temp_filename", 1, 's', 0, Pv::No),
];

/// The virtual-table modules (`db->aModule`) of a connection of the oracle
/// `sqlite3` shell, in registration order, and who provides them here.
static A_MODULE: &[(&str, Pv)] = &[
    ("fts3", Pv::Lib),
    ("fts4", Pv::Lib),
    ("fts3tokenize", Pv::Lib),
    ("fts4aux", Pv::Lib),
    ("fts5", Pv::Fts5),
    ("fts5vocab", Pv::Fts5),
    ("rtree", Pv::Lib),
    ("rtree_i32", Pv::Lib),
    ("geopoly", Pv::Lib),
    ("sqlite_dbpage", Pv::Lib),
    ("dbstat", Pv::Lib),
    ("sqlite_stmt", Pv::Lib),
    ("bytecode", Pv::Lib),
    ("tables_used", Pv::Lib),
    ("generate_series", Pv::Lib),
    ("completion", Pv::No),
    ("fsdir", Pv::No),
    ("zipfile", Pv::No),
    // sqlite3CarrayRegister: on first use.
    ("carray", Pv::No),
];

/// Whether graphitesql provides an entry.
fn provided(pv: Pv) -> bool {
    match pv {
        Pv::Lib => true,
        Pv::Fts5 => cfg!(feature = "fts5"),
        Pv::No => false,
    }
}

/// `PRAGMA module_list`: the modules graphitesql registers, and the
/// `extra` ones of the connection, in the iteration order of the oracle's
/// `db->aModule` hash.
pub fn module_list(extra: &[&str]) -> Vec<&'static str> {
    let names: Vec<&str> = A_MODULE.iter().map(|m| m.0).collect();
    sqlite_hash_order(&names)
        .into_iter()
        .filter(|&i| provided(A_MODULE[i].1) || extra.contains(&A_MODULE[i].0))
        .map(|i| A_MODULE[i].0)
        .collect()
}

/// One row of `PRAGMA function_list`: name, builtin, type, `nArg`, flags.
type FuncLine = (String, bool, char, i32, i32);

/// `SQLITE_FUNC_HASH_SZ`.
const SQLITE_FUNC_HASH_SZ: usize = 23;

/// `pragmaFunclistLine`'s rows for `sqlite3BuiltinFunctions`: the built-in
/// table inserted as `sqlite3RegisterBuiltinFunctions` does
/// (`sqlite3AlterFunctions`, `sqlite3WindowFunctions`, the date and JSON
/// functions, then `aBuiltinFunc[]`) and walked bucket by bucket.
fn builtin_function_lines() -> Vec<FuncLine> {
    use super::func::{
        SQLITE_FUNC_CONSTANT, SQLITE_FUNC_DIRECT, SQLITE_FUNC_INTERNAL, SQLITE_INNOCUOUS,
        SQLITE_SUBTYPE, builtin_defs,
    };
    let defs: Vec<(&str, i16, u32, char)> = builtin_defs().collect();
    // The section starts within the table (func.c's list comes first).
    let at = |n: &str| defs.iter().position(|d| d.0 == n).unwrap_or(defs.len());
    let (win, date, json, alter) = (
        at("row_number"),
        at("julianday"),
        at("json"),
        at("sqlite_rename_column"),
    );
    let order = (alter..defs.len())
        .chain(win..date)
        .chain(date..json)
        .chain(json..alter)
        .chain(0..win);
    // a[h]: the names of a bucket (most recent first), each with its
    // definitions in pNext order.
    let mut a: Vec<Vec<Vec<usize>>> = alloc::vec![Vec::new(); SQLITE_FUNC_HASH_SZ];
    for i in order {
        let z = defs[i].0;
        let h = (usize::from(z.as_bytes()[0]) + z.len()) % SQLITE_FUNC_HASH_SZ;
        match a[h]
            .iter_mut()
            .find(|chain| defs[chain[0]].0.eq_ignore_ascii_case(z))
        {
            // aDef[i].pNext = pOther->pNext; pOther->pNext = &aDef[i].
            Some(chain) => chain.insert(1, i),
            None => a[h].insert(0, alloc::vec![i]),
        }
    }
    let mask = SQLITE_FUNC_CONSTANT
        | SQLITE_FUNC_DIRECT
        | SQLITE_SUBTYPE
        | SQLITE_INNOCUOUS
        | SQLITE_FUNC_INTERNAL;
    let mut out = Vec::new();
    for bucket in &a {
        for chain in bucket {
            for &i in chain {
                let (z, n_arg, flags, ty) = defs[i];
                if flags & SQLITE_FUNC_INTERNAL != 0 {
                    continue;
                }
                out.push((
                    String::from(z),
                    true,
                    ty,
                    i32::from(n_arg),
                    ((flags & mask) ^ SQLITE_INNOCUOUS) as i32,
                ));
            }
        }
    }
    out
}

/// `pragmaFunclistLine`'s rows for `db->aFunc`: the entries of [`A_FUNC`]
/// graphitesql provides or the application registered, then the
/// application's other functions, in hash order.
fn app_function_lines(user: &[(String, char)]) -> Vec<FuncLine> {
    let is_user = |z: &str| user.iter().any(|(n, _)| n.eq_ignore_ascii_case(z));
    // The hash keys in first-registration order, each with its
    // definitions (newest first: sqlite3FindFunction links a new
    // definition in front of the older ones of its name).
    let mut keys: Vec<String> = Vec::new();
    let mut defs: Vec<Vec<FuncLine>> = Vec::new();
    for &(z, n_arg, ty, flags, pv) in A_FUNC {
        let line = (String::from(z), false, ty, i32::from(n_arg), flags);
        let show = provided(pv) || is_user(z);
        match keys.iter().position(|k| k.eq_ignore_ascii_case(z)) {
            Some(k) => {
                if show {
                    defs[k].insert(0, line);
                }
            }
            None => {
                keys.push(String::from(z));
                defs.push(if show { alloc::vec![line] } else { Vec::new() });
            }
        }
    }
    for (z, ty) in user {
        if keys.iter().any(|k| k.eq_ignore_ascii_case(z)) {
            continue;
        }
        keys.push(z.clone());
        // sqlite3_create_function(nArg = -1, SQLITE_UTF8): not innocuous.
        defs.push(alloc::vec![(z.clone(), false, *ty, -1, 0)]);
    }
    let names: Vec<&str> = keys.iter().map(String::as_str).collect();
    sqlite_hash_order(&names)
        .into_iter()
        .flat_map(|i| defs[i].clone())
        .collect()
}

/// The rows of `PRAGMA function_list` (`name, builtin, type, enc, narg,
/// flags` without the constant `enc`), for the connection whose
/// application-defined functions are `user`.
pub fn function_list(user: &[(String, char)]) -> Vec<(String, bool, char, i32, i32)> {
    let mut out = builtin_function_lines();
    out.extend(app_function_lines(user));
    out
}

/// `case PragTyp_FUNCTION_LIST`.
fn pragma_function_list(p: &mut Parse, c: &PragmaConn) {
    p.n_mem = 6;
    for (z, builtin, ty, n_arg, flags) in function_list(&c.user_functions) {
        let ty = String::from(ty);
        multi_load(
            p,
            1,
            &[
                Load::S(Some(&z)),
                Load::I(i32::from(builtin)),
                Load::S(Some(&ty)),
                Load::S(Some("utf8")),
                Load::I(n_arg),
                Load::I(flags),
            ],
        );
    }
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
