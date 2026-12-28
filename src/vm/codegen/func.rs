//! The SQL function catalogue: `FuncDef` lookup (callback.c
//! `sqlite3FindFunction` / `matchQuality`) over the built-in function table
//! (func.c `sqlite3RegisterBuiltinFunctions`, date.c
//! `sqlite3RegisterDateTimeFunctions`, json.c `sqlite3RegisterJsonFunctions`,
//! window.c `sqlite3WindowFunctions`).
//!
//! Each entry reproduces the C table's `nArg`, `funcFlags` (the
//! `FUNCTION`/`VFUNCTION`/`INLINE_FUNC`/… macros of sqliteInt.h) and
//! `pUserData`, so constant factoring, `OP_CollSeq`, the `OP_Column` p5
//! hints and the `P4_FUNCCTX` listing (`name(nArg)`) come out exactly as in
//! SQLite. Function *bodies* are graphitesql's existing implementations
//! (`crate::func`), called by `vdbe::exec_func`.
//!
//! The application-defined functions of the `sqlite3` shell that graphitesql
//! provides as built-ins (`regexp`, `sha3`, `decimal`, …) are listed with the
//! `nArg` and flags the shell registers them with (`sqlite3_create_function`:
//! `SQLITE_DETERMINISTIC` is `SQLITE_FUNC_CONSTANT`, a function not tagged
//! `SQLITE_INNOCUOUS` gets `SQLITE_FUNC_UNSAFE`); like any application
//! function they are searched before the built-in table.

use crate::vm::schema::FuncDef;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// `SQLITE_UTF8`.
pub const SQLITE_UTF8: u32 = 1;
/// `SQLITE_FUNC_ENCMASK`.
pub const SQLITE_FUNC_ENCMASK: u32 = 0x0003;
/// `SQLITE_FUNC_LIKE`: candidate for the LIKE optimization.
pub const SQLITE_FUNC_LIKE: u32 = 0x0004;
/// `SQLITE_FUNC_CASE`: case-sensitive LIKE-type function.
pub const SQLITE_FUNC_CASE: u32 = 0x0008;
/// `SQLITE_FUNC_EPHEM`.
pub const SQLITE_FUNC_EPHEM: u32 = 0x0010;
/// `SQLITE_FUNC_NEEDCOLL`: `sqlite3GetFuncCollSeq()` might be called.
pub const SQLITE_FUNC_NEEDCOLL: u32 = 0x0020;
/// `SQLITE_FUNC_LENGTH`: built-in `length()`.
pub const SQLITE_FUNC_LENGTH: u32 = 0x0040;
/// `SQLITE_FUNC_TYPEOF`: built-in `typeof()`.
pub const SQLITE_FUNC_TYPEOF: u32 = 0x0080;
/// `SQLITE_FUNC_BYTELEN`: built-in `octet_length()`.
pub const SQLITE_FUNC_BYTELEN: u32 = 0x00c0;
/// `SQLITE_FUNC_COUNT`: built-in `count(*)`.
pub const SQLITE_FUNC_COUNT: u32 = 0x0100;
/// `SQLITE_FUNC_UNLIKELY`: `unlikely()`/`likely()`/`likelihood()`.
pub const SQLITE_FUNC_UNLIKELY: u32 = 0x0400;
/// `SQLITE_FUNC_CONSTANT` (== `SQLITE_DETERMINISTIC`).
pub const SQLITE_FUNC_CONSTANT: u32 = 0x0800;
/// `SQLITE_FUNC_MINMAX`.
pub const SQLITE_FUNC_MINMAX: u32 = 0x1000;
/// `SQLITE_FUNC_SLOCHNG`: constant for the duration of one statement.
pub const SQLITE_FUNC_SLOCHNG: u32 = 0x2000;
/// `SQLITE_FUNC_TEST`.
pub const SQLITE_FUNC_TEST: u32 = 0x4000;
/// `SQLITE_FUNC_RUNONLY`.
pub const SQLITE_FUNC_RUNONLY: u32 = 0x8000;
/// `SQLITE_FUNC_WINDOW`: built-in window-only function.
pub const SQLITE_FUNC_WINDOW: u32 = 0x0001_0000;
/// `SQLITE_FUNC_INTERNAL`.
pub const SQLITE_FUNC_INTERNAL: u32 = 0x0004_0000;
/// `SQLITE_FUNC_DIRECT` (== `SQLITE_DIRECTONLY`).
pub const SQLITE_FUNC_DIRECT: u32 = 0x0008_0000;
/// `SQLITE_SUBTYPE`.
pub const SQLITE_SUBTYPE: u32 = 0x0010_0000;
/// `SQLITE_FUNC_UNSAFE` (== `SQLITE_INNOCUOUS`, inverted on registration).
pub const SQLITE_FUNC_UNSAFE: u32 = 0x0020_0000;
/// `SQLITE_FUNC_INLINE`.
pub const SQLITE_FUNC_INLINE: u32 = 0x0040_0000;
/// `SQLITE_FUNC_BUILTIN`.
pub const SQLITE_FUNC_BUILTIN: u32 = 0x0080_0000;
/// `SQLITE_RESULT_SUBTYPE`.
pub const SQLITE_RESULT_SUBTYPE: u32 = 0x0100_0000;
/// `SQLITE_FUNC_ANYORDER`.
pub const SQLITE_FUNC_ANYORDER: u32 = 0x0800_0000;
/// `SQLITE_INNOCUOUS` (passed raw by the built-in table's `WAGGREGATE`).
pub const SQLITE_INNOCUOUS: u32 = 0x0020_0000;
/// `SQLITE_SELFORDER1`.
pub const SQLITE_SELFORDER1: u32 = 0x0200_0000;

/// `INLINEFUNC_coalesce`.
pub const INLINEFUNC_coalesce: i32 = 0;
/// `INLINEFUNC_implies_nonnull_row`.
pub const INLINEFUNC_implies_nonnull_row: i32 = 1;
/// `INLINEFUNC_expr_implies_expr`.
pub const INLINEFUNC_expr_implies_expr: i32 = 2;
/// `INLINEFUNC_expr_compare`.
pub const INLINEFUNC_expr_compare: i32 = 3;
/// `INLINEFUNC_affinity`.
pub const INLINEFUNC_affinity: i32 = 4;
/// `INLINEFUNC_iif`.
pub const INLINEFUNC_iif: i32 = 5;
/// `INLINEFUNC_sqlite_offset`.
pub const INLINEFUNC_sqlite_offset: i32 = 6;
/// `INLINEFUNC_unlikely` (the default case).
pub const INLINEFUNC_unlikely: i32 = 99;

/// `FUNC_PERFECT_MATCH`.
const FUNC_PERFECT_MATCH: i32 = 6;

/// Kind of a table entry: which callbacks the C `FuncDef` has.
#[derive(Clone, Copy, PartialEq, Eq)]
enum K {
    /// `xSFunc` only: a scalar function.
    Scalar,
    /// `xFinalize` + `xValue` + `xInverse`: an aggregate usable as a window
    /// function.
    WAgg,
    /// `xFinalize` without `xValue`: an aggregate that is not a window
    /// function.
    Agg,
}

/// One built-in table entry: name, `nArg`, `funcFlags`, `pUserData`, kind.
type Entry = (&'static str, i16, u32, i32, K);

const B: u32 = SQLITE_FUNC_BUILTIN | SQLITE_UTF8;
/// `FUNCTION(zName, nArg, iArg, bNC, xFunc)`.
const FUNCTION: u32 = B | SQLITE_FUNC_CONSTANT;
/// `VFUNCTION`: volatile (not constant).
const VFUNCTION: u32 = B;
/// `SFUNCTION`: direct-only and unsafe.
const SFUNCTION: u32 = B | SQLITE_FUNC_DIRECT | SQLITE_FUNC_UNSAFE;
/// `DFUNCTION`: slow-changing.
const DFUNCTION: u32 = B | SQLITE_FUNC_SLOCHNG;
/// `PURE_DATE`.
const PURE_DATE: u32 = B | SQLITE_FUNC_SLOCHNG | SQLITE_FUNC_CONSTANT;
/// `INLINE_FUNC`.
const INLINE: u32 = B | SQLITE_FUNC_INLINE | SQLITE_FUNC_CONSTANT;
/// `TEST_FUNC`.
const TEST: u32 = INLINE | SQLITE_FUNC_INTERNAL | SQLITE_FUNC_TEST;
/// `INTERNAL_FUNCTION` (sqliteInt.h): the ALTER TABLE helpers.
const ALTER_INTERNAL: u32 = B | SQLITE_FUNC_DIRECT | SQLITE_FUNC_INTERNAL | SQLITE_FUNC_CONSTANT;
/// `MFUNCTION`.
const MFUNCTION: u32 = FUNCTION;
/// `LIKEFUNC`.
const LIKEFUNC: u32 = FUNCTION;
/// `WAGGREGATE` / `AGGREGATE`.
const WAGG: u32 = B;
/// `WINDOWFUNC*` (window.c): `SQLITE_FUNC_BUILTIN|SQLITE_UTF8|SQLITE_FUNC_WINDOW`.
const WINF: u32 = B | SQLITE_FUNC_WINDOW;
/// `JFUNCTION(zName, nArg, bUseCache, bWS, bRS, bJsonB, iArg, xFunc)`.
const fn jf(cache: bool, ws: bool, rs: bool) -> u32 {
    B | SQLITE_FUNC_CONSTANT
        | if cache { SQLITE_FUNC_RUNONLY } else { 0 }
        | if rs { SQLITE_SUBTYPE } else { 0 }
        | if ws { SQLITE_RESULT_SUBTYPE } else { 0 }
}
/// `JSON_BLOB` (json.c).
const JSON_BLOB: i32 = 0x08;
/// `JSON_JSON`.
const JSON_JSON: i32 = 0x01;
/// `JSON_SQL`.
const JSON_SQL: i32 = 0x02;
/// `JSON_ISSET`.
const JSON_ISSET: i32 = 0x04;
/// `JSON_AINS`.
const JSON_AINS: i32 = 0x10;
const NC: u32 = SQLITE_FUNC_NEEDCOLL;

use K::*;

/// The built-in functions (`sqlite3BuiltinFunctions`), in registration order.
#[rustfmt::skip]
static BUILTINS: &[Entry] = &[
    // func.c aBuiltinFunc[]
    ("implies_nonnull_row", 2, TEST, INLINEFUNC_implies_nonnull_row, Scalar),
    ("expr_compare", 2, TEST, INLINEFUNC_expr_compare, Scalar),
    ("expr_implies_expr", 2, TEST, INLINEFUNC_expr_implies_expr, Scalar),
    ("affinity", 1, TEST, INLINEFUNC_affinity, Scalar),
    ("load_extension", 1, SFUNCTION, 0, Scalar),
    ("load_extension", 2, SFUNCTION, 0, Scalar),
    ("sqlite_compileoption_used", 1, DFUNCTION, 0, Scalar),
    ("sqlite_compileoption_get", 1, DFUNCTION, 0, Scalar),
    ("unlikely", 1, INLINE | SQLITE_FUNC_UNLIKELY, INLINEFUNC_unlikely, Scalar),
    ("likelihood", 2, INLINE | SQLITE_FUNC_UNLIKELY, INLINEFUNC_unlikely, Scalar),
    ("likely", 1, INLINE | SQLITE_FUNC_UNLIKELY, INLINEFUNC_unlikely, Scalar),
    ("sqlite_offset", 1, INLINE, INLINEFUNC_sqlite_offset, Scalar),
    ("ltrim", 1, FUNCTION, 1, Scalar),
    ("ltrim", 2, FUNCTION, 1, Scalar),
    ("rtrim", 1, FUNCTION, 2, Scalar),
    ("rtrim", 2, FUNCTION, 2, Scalar),
    ("trim", 1, FUNCTION, 3, Scalar),
    ("trim", 2, FUNCTION, 3, Scalar),
    ("min", -3, FUNCTION | NC, 0, Scalar),
    ("min", 1, WAGG | NC | SQLITE_FUNC_MINMAX | SQLITE_FUNC_ANYORDER, 0, WAgg),
    ("max", -3, FUNCTION | NC, 1, Scalar),
    ("max", 1, WAGG | NC | SQLITE_FUNC_MINMAX | SQLITE_FUNC_ANYORDER, 1, WAgg),
    ("typeof", 1, FUNCTION | SQLITE_FUNC_TYPEOF, 0, Scalar),
    ("subtype", 1, FUNCTION | SQLITE_FUNC_TYPEOF | SQLITE_SUBTYPE, 0, Scalar),
    ("length", 1, FUNCTION | SQLITE_FUNC_LENGTH, 0, Scalar),
    ("octet_length", 1, FUNCTION | SQLITE_FUNC_BYTELEN, 0, Scalar),
    ("instr", 2, FUNCTION, 0, Scalar),
    ("printf", -1, FUNCTION, 0, Scalar),
    ("format", -1, FUNCTION, 0, Scalar),
    ("unicode", 1, FUNCTION, 0, Scalar),
    ("char", -1, FUNCTION, 0, Scalar),
    ("abs", 1, FUNCTION, 0, Scalar),
    ("round", 1, FUNCTION, 0, Scalar),
    ("round", 2, FUNCTION, 0, Scalar),
    ("upper", 1, FUNCTION, 0, Scalar),
    ("lower", 1, FUNCTION, 0, Scalar),
    ("hex", 1, FUNCTION, 0, Scalar),
    ("unhex", 1, FUNCTION, 0, Scalar),
    ("unhex", 2, FUNCTION, 0, Scalar),
    ("concat", -3, FUNCTION, 0, Scalar),
    ("concat_ws", -4, FUNCTION, 0, Scalar),
    ("ifnull", 2, INLINE, INLINEFUNC_coalesce, Scalar),
    ("random", 0, VFUNCTION, 0, Scalar),
    ("randomblob", 1, VFUNCTION, 0, Scalar),
    ("nullif", 2, FUNCTION | NC, 0, Scalar),
    ("sqlite_version", 0, DFUNCTION, 0, Scalar),
    ("sqlite_source_id", 0, DFUNCTION, 0, Scalar),
    ("sqlite_log", 2, SFUNCTION, 0, Scalar),
    ("unistr", 1, FUNCTION, 0, Scalar),
    ("quote", 1, FUNCTION, 0, Scalar),
    ("unistr_quote", 1, FUNCTION, 1, Scalar),
    ("last_insert_rowid", 0, VFUNCTION, 0, Scalar),
    ("changes", 0, VFUNCTION, 0, Scalar),
    ("total_changes", 0, VFUNCTION, 0, Scalar),
    ("replace", 3, FUNCTION, 0, Scalar),
    ("zeroblob", 1, FUNCTION, 0, Scalar),
    ("substr", 2, FUNCTION, 0, Scalar),
    ("substr", 3, FUNCTION, 0, Scalar),
    ("substring", 2, FUNCTION, 0, Scalar),
    ("substring", 3, FUNCTION, 0, Scalar),
    ("sum", 1, WAGG, 0, WAgg),
    ("total", 1, WAGG, 0, WAgg),
    ("avg", 1, WAGG, 0, WAgg),
    ("count", 0, WAGG | SQLITE_FUNC_COUNT | SQLITE_FUNC_ANYORDER, 0, WAgg),
    ("count", 1, WAGG | SQLITE_FUNC_ANYORDER, 0, WAgg),
    ("group_concat", 1, WAGG, 0, WAgg),
    ("group_concat", 2, WAGG, 0, WAgg),
    ("string_agg", 2, WAGG, 0, WAgg),
    ("median", 1, WAGG | SQLITE_INNOCUOUS | SQLITE_SELFORDER1, 0, WAgg),
    ("percentile", 2, WAGG | SQLITE_INNOCUOUS | SQLITE_SELFORDER1, 0x2, WAgg),
    ("percentile_cont", 2, WAGG | SQLITE_INNOCUOUS | SQLITE_SELFORDER1, 0, WAgg),
    ("percentile_disc", 2, WAGG | SQLITE_INNOCUOUS | SQLITE_SELFORDER1, 0x1, WAgg),
    ("glob", 2, LIKEFUNC | SQLITE_FUNC_LIKE | SQLITE_FUNC_CASE, 0, Scalar),
    ("like", 2, LIKEFUNC | SQLITE_FUNC_LIKE, 0, Scalar),
    ("like", 3, LIKEFUNC | SQLITE_FUNC_LIKE, 0, Scalar),
    ("unknown", -1, FUNCTION, 0, Scalar),
    ("ceil", 1, MFUNCTION, 0, Scalar),
    ("ceiling", 1, MFUNCTION, 0, Scalar),
    ("floor", 1, MFUNCTION, 0, Scalar),
    ("trunc", 1, MFUNCTION, 0, Scalar),
    ("ln", 1, FUNCTION, 0, Scalar),
    ("log", 1, FUNCTION, 1, Scalar),
    ("log10", 1, FUNCTION, 1, Scalar),
    ("log2", 1, FUNCTION, 2, Scalar),
    ("log", 2, FUNCTION, 0, Scalar),
    ("exp", 1, MFUNCTION, 0, Scalar),
    ("pow", 2, MFUNCTION, 0, Scalar),
    ("power", 2, MFUNCTION, 0, Scalar),
    ("mod", 2, MFUNCTION, 0, Scalar),
    ("acos", 1, MFUNCTION, 0, Scalar),
    ("asin", 1, MFUNCTION, 0, Scalar),
    ("atan", 1, MFUNCTION, 0, Scalar),
    ("atan2", 2, MFUNCTION, 0, Scalar),
    ("cos", 1, MFUNCTION, 0, Scalar),
    ("sin", 1, MFUNCTION, 0, Scalar),
    ("tan", 1, MFUNCTION, 0, Scalar),
    ("cosh", 1, MFUNCTION, 0, Scalar),
    ("sinh", 1, MFUNCTION, 0, Scalar),
    ("tanh", 1, MFUNCTION, 0, Scalar),
    ("acosh", 1, MFUNCTION, 0, Scalar),
    ("asinh", 1, MFUNCTION, 0, Scalar),
    ("atanh", 1, MFUNCTION, 0, Scalar),
    ("sqrt", 1, MFUNCTION, 0, Scalar),
    ("radians", 1, MFUNCTION, 0, Scalar),
    ("degrees", 1, MFUNCTION, 0, Scalar),
    ("pi", 0, MFUNCTION, 0, Scalar),
    ("sign", 1, FUNCTION, 0, Scalar),
    ("coalesce", -4, INLINE, INLINEFUNC_coalesce, Scalar),
    ("iif", -4, INLINE, INLINEFUNC_iif, Scalar),
    ("if", -4, INLINE, INLINEFUNC_iif, Scalar),
    // window.c aWindowFuncs[]
    ("row_number", 0, WINF, 0, WAgg),
    ("dense_rank", 0, WINF, 0, WAgg),
    ("rank", 0, WINF, 0, WAgg),
    ("percent_rank", 0, WINF, 0, WAgg),
    ("cume_dist", 0, WINF, 0, WAgg),
    ("ntile", 1, WINF, 0, WAgg),
    ("last_value", 1, WINF, 0, WAgg),
    ("nth_value", 2, WINF, 0, WAgg),
    ("first_value", 1, WINF, 0, WAgg),
    ("lead", 1, WINF, 0, WAgg),
    ("lead", 2, WINF, 0, WAgg),
    ("lead", 3, WINF, 0, WAgg),
    ("lag", 1, WINF, 0, WAgg),
    ("lag", 2, WINF, 0, WAgg),
    ("lag", 3, WINF, 0, WAgg),
    // date.c aDateTimeFuncs[]
    ("julianday", -1, PURE_DATE, 0, Scalar),
    ("unixepoch", -1, PURE_DATE, 0, Scalar),
    ("date", -1, PURE_DATE, 0, Scalar),
    ("time", -1, PURE_DATE, 0, Scalar),
    ("datetime", -1, PURE_DATE, 0, Scalar),
    ("strftime", -1, PURE_DATE, 0, Scalar),
    ("timediff", 2, PURE_DATE, 0, Scalar),
    ("current_time", 0, DFUNCTION, 0, Scalar),
    ("current_timestamp", 0, DFUNCTION, 0, Scalar),
    ("current_date", 0, DFUNCTION, 0, Scalar),
    // json.c aJsonFunc[]
    ("json", 1, jf(true, true, false), 0, Scalar),
    ("jsonb", 1, jf(true, false, false), JSON_BLOB, Scalar),
    ("json_array", -1, jf(false, true, true), 0, Scalar),
    ("jsonb_array", -1, jf(false, true, true), JSON_BLOB, Scalar),
    ("json_array_insert", -1, jf(true, true, true), JSON_AINS, Scalar),
    ("jsonb_array_insert", -1, jf(true, false, true), JSON_AINS | JSON_BLOB, Scalar),
    ("json_array_length", 1, jf(true, false, false), 0, Scalar),
    ("json_array_length", 2, jf(true, false, false), 0, Scalar),
    ("json_error_position", 1, jf(true, false, false), 0, Scalar),
    ("json_extract", -1, jf(true, true, false), 0, Scalar),
    ("jsonb_extract", -1, jf(true, false, false), JSON_BLOB, Scalar),
    ("->", 2, jf(true, true, false), JSON_JSON, Scalar),
    ("->>", 2, jf(true, false, false), JSON_SQL, Scalar),
    ("json_insert", -1, jf(true, true, true), 0, Scalar),
    ("jsonb_insert", -1, jf(true, false, true), JSON_BLOB, Scalar),
    ("json_object", -1, jf(false, true, true), 0, Scalar),
    ("jsonb_object", -1, jf(false, true, true), JSON_BLOB, Scalar),
    ("json_patch", 2, jf(true, true, false), 0, Scalar),
    ("jsonb_patch", 2, jf(true, false, false), JSON_BLOB, Scalar),
    ("json_pretty", 1, jf(true, false, false), 0, Scalar),
    ("json_pretty", 2, jf(true, false, false), 0, Scalar),
    ("json_quote", 1, jf(false, true, true), 0, Scalar),
    ("json_remove", -1, jf(true, true, false), 0, Scalar),
    ("jsonb_remove", -1, jf(true, false, false), JSON_BLOB, Scalar),
    ("json_replace", -1, jf(true, true, true), 0, Scalar),
    ("jsonb_replace", -1, jf(true, false, true), JSON_BLOB, Scalar),
    ("json_set", -1, jf(true, true, true), JSON_ISSET, Scalar),
    ("jsonb_set", -1, jf(true, false, true), JSON_ISSET | JSON_BLOB, Scalar),
    ("json_type", 1, jf(true, false, false), 0, Scalar),
    ("json_type", 2, jf(true, false, false), 0, Scalar),
    ("json_valid", 1, jf(true, false, false), 0, Scalar),
    ("json_valid", 2, jf(true, false, false), 0, Scalar),
    ("json_group_array", 1, WAGG | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE | SQLITE_FUNC_CONSTANT, 0, WAgg),
    ("jsonb_group_array", 1, WAGG | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE | SQLITE_FUNC_CONSTANT, JSON_BLOB, WAgg),
    ("json_group_object", 2, WAGG | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE | SQLITE_FUNC_CONSTANT, 0, WAgg),
    ("jsonb_group_object", 2, WAGG | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE | SQLITE_FUNC_CONSTANT, JSON_BLOB, WAgg),
    // alter.c sqlite3AlterFunctions() (INTERNAL_FUNCTION)
    ("sqlite_check_type", 4, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_rename_column", 9, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_rename_table", 7, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_rename_test", 7, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_drop_column", 3, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_rename_quotefix", 2, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_drop_constraint", 2, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_fail", 2, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_add_constraint", 3, ALTER_INTERNAL, 0, Scalar),
    ("sqlite_find_constraint", 2, ALTER_INTERNAL, 0, Scalar),
];

/// `sqlite3_create_function` flags of an application function: `UTF8`, plus
/// `SQLITE_FUNC_UNSAFE` unless innocuous.
const fn app(det: bool, innocuous: bool) -> u32 {
    SQLITE_UTF8
        | if det { SQLITE_FUNC_CONSTANT } else { 0 }
        | if innocuous { 0 } else { SQLITE_FUNC_UNSAFE }
}

/// The `sqlite3` shell's application functions that graphitesql provides as
/// built-ins (`db->aFunc`, searched first), with the shell's registration.
#[rustfmt::skip]
static APP_FUNCS: &[Entry] = &[
    ("regexp", 2, app(true, true), 0, Scalar),
    ("base64", 1, app(true, true) | SQLITE_FUNC_DIRECT, 0, Scalar),
    ("base85", 1, app(true, true) | SQLITE_FUNC_DIRECT, 0, Scalar),
    ("decimal", 1, app(true, true), 0, Scalar),
    ("decimal", 2, app(true, true), 0, Scalar),
    ("decimal_add", 2, app(true, true), 0, Scalar),
    ("decimal_cmp", 2, app(true, true), 0, Scalar),
    ("decimal_exp", 1, app(true, true), 0, Scalar),
    ("decimal_exp", 2, app(true, true), 0, Scalar),
    ("decimal_mul", 2, app(true, true), 0, Scalar),
    ("decimal_pow2", 1, app(true, true), 0, Scalar),
    ("decimal_sub", 2, app(true, true), 0, Scalar),
    ("decimal_sum", 1, app(true, true), 0, WAgg),
    ("ieee754", 1, app(false, true), 0, Scalar),
    ("ieee754", 2, app(false, true), 0, Scalar),
    ("ieee754_exponent", 1, app(false, true), 0, Scalar),
    ("ieee754_from_blob", 1, app(false, true), 0, Scalar),
    ("ieee754_inc", 2, app(false, true), 0, Scalar),
    ("ieee754_mantissa", 1, app(false, true), 0, Scalar),
    ("ieee754_to_blob", 1, app(false, true), 0, Scalar),
    ("sha1", 1, app(true, true), 0, Scalar),
    ("sha1b", 1, app(true, true), 0, Scalar),
    ("is_base85", 1, app(true, true), 0, Scalar),
    ("regexpi", 2, app(true, true), 0, Scalar),
    ("ieee754_to_int", 1, app(false, true), 0, Scalar),
    ("ieee754_from_int", 1, app(false, true), 0, Scalar),
    ("sha3", 1, app(true, true), 0, Scalar),
    ("sha3", 2, app(true, true), 0, Scalar),
    ("fts5", 1, app(false, false), 0, Scalar),
    // fts3_tokenizer.c sqlite3Fts3InitHashTable(): SQLITE_UTF8|SQLITE_DIRECTONLY.
    ("fts3_tokenizer", 1, app(false, false) | SQLITE_FUNC_DIRECT, 0, Scalar),
    ("fts3_tokenizer", 2, app(false, false) | SQLITE_FUNC_DIRECT, 0, Scalar),
    ("fts5_insttoken", 1, app(false, true) | SQLITE_RESULT_SUBTYPE, 0, Scalar),
    ("fts5_locale", 2, app(false, true) | SQLITE_RESULT_SUBTYPE | SQLITE_SUBTYPE, 0, Scalar),
    ("fts5_source_id", 0, app(true, true), 0, Scalar),
    // rtree.c sqlite3RtreeInit(): plain SQLITE_UTF8.
    ("rtreenode", 2, app(false, false), 0, Scalar),
    ("rtreedepth", 1, app(false, false), 0, Scalar),
    ("rtreecheck", -1, app(false, false), 0, Scalar),
    // geopoly.c sqlite3_geopoly_init(): SQLITE_UTF8|SQLITE_DETERMINISTIC|
    // SQLITE_INNOCUOUS, but geopoly_debug, SQLITE_UTF8|SQLITE_DIRECTONLY.
    ("geopoly_area", 1, app(true, true), 0, Scalar),
    ("geopoly_blob", 1, app(true, true), 0, Scalar),
    ("geopoly_json", 1, app(true, true), 0, Scalar),
    ("geopoly_svg", -1, app(true, true), 0, Scalar),
    ("geopoly_within", 2, app(true, true), 0, Scalar),
    ("geopoly_contains_point", 3, app(true, true), 0, Scalar),
    ("geopoly_overlap", 2, app(true, true), 0, Scalar),
    ("geopoly_debug", 1, app(false, false) | SQLITE_FUNC_DIRECT, 0, Scalar),
    ("geopoly_bbox", 1, app(true, true), 0, Scalar),
    ("geopoly_xform", 7, app(true, true), 0, Scalar),
    ("geopoly_regular", 4, app(true, true), 0, Scalar),
    ("geopoly_ccw", 1, app(true, true), 0, Scalar),
    ("geopoly_group_bbox", 1, app(true, true), 0, Agg),
];

/// Built-in functions that stock sqlite3 is built without (and the oracle's
/// `PRAGMA function_list` does not report): func.c's `soundex()`
/// (`SQLITE_SOUNDEX`), provided with the `soundex` feature only.
#[rustfmt::skip]
static EXTRA_FUNCS: &[Entry] = &[
    ("soundex", 1, FUNCTION, 0, Scalar),
];

/// The placeholders of `sqlite3_overload_function(db, zName, nArg)` (main.c):
/// application functions with only `SQLITE_UTF8` (hence
/// `SQLITE_FUNC_UNSAFE`) whose `xSFunc`, `sqlite3InvalidFunction`, fails
/// with "unable to use function NAME in the requested context" — they exist
/// so that a call resolves and a virtual table's `xFindFunction` can
/// overload it (`sqlite3_vtab_overload_function`). `sqlite3_overload_function`
/// registers a placeholder only when no function of that name accepts
/// `nArg` arguments: an entry must not shadow one of `APP_FUNCS` or
/// `BUILTINS`. (FTS5 registers `bm25`, `highlight`, `snippet` and
/// `fts5_get_locale` here, with `nArg` -1.)
#[rustfmt::skip]
static OVERLOAD_FUNCS: &[Entry] = &[
    ("bm25", -1, app(false, false), 0, Scalar),
    ("fts5_get_locale", -1, app(false, false), 0, Scalar),
    ("highlight", -1, app(false, false), 0, Scalar),
    ("match", 2, app(false, false), 0, Scalar),
    ("snippet", -1, app(false, false), 0, Scalar),
    // FTS3 (sqlite3Fts3Init).
    ("offsets", 1, app(false, false), 0, Scalar),
    ("matchinfo", 1, app(false, false), 0, Scalar),
    ("matchinfo", 2, app(false, false), 0, Scalar),
    ("optimize", 1, app(false, false), 0, Scalar),
];

/// Whether `def` is a placeholder of `sqlite3_overload_function` that no
/// virtual table overloaded: calling it is an error.
pub fn is_overload_placeholder(def: &FuncDef) -> bool {
    def.vtab_func.is_none()
        && OVERLOAD_FUNCS
            .iter()
            .any(|e| e.1 == def.n_arg && e.0.eq_ignore_ascii_case(&def.name))
}

/// `matchQuality`: how well `(n_arg_def, flags)` matches a call with `n_arg`
/// arguments (`-2` = any, existence check). 0 = no match.
fn match_quality(def_n_arg: i16, flags: u32, has_sfunc: bool, n_arg: i32) -> i32 {
    let p_n_arg = def_n_arg as i32;
    if p_n_arg != n_arg {
        if n_arg == -2 {
            return if has_sfunc { FUNC_PERFECT_MATCH } else { 0 };
        }
        if p_n_arg >= 0 {
            return 0;
        }
        // -3: one or more arguments; -4: two or more.
        if p_n_arg < -2 && n_arg < -2 - p_n_arg {
            return 0;
        }
    }
    let mut m = if p_n_arg == n_arg { 4 } else { 1 };
    if SQLITE_UTF8 == flags & SQLITE_FUNC_ENCMASK {
        m += 2;
    }
    m
}

fn best_in(table: &'static [Entry], z_name: &str, n_arg: i32) -> Option<&'static Entry> {
    let mut best: Option<&'static Entry> = None;
    let mut best_score = 0;
    for e in table.iter().filter(|e| e.0.eq_ignore_ascii_case(z_name)) {
        // Every table entry has an xSFunc (aggregates use it as xStep).
        let score = match_quality(e.1, e.2, true, n_arg);
        if score > best_score {
            best = Some(e);
            best_score = score;
        }
    }
    best
}

/// `sqlite3FindFunction(db, zName, nArg, SQLITE_UTF8, 0)`: the function
/// definition that best matches a call of `z_name` with `n_arg` arguments
/// (`-2`: any definition of that name), or `None`. Application functions
/// (`APP_FUNCS`, then the `OVERLOAD_FUNCS` placeholders) are searched
/// before the built-ins.
pub fn sqlite3_find_function(z_name: &str, n_arg: i32) -> Option<Rc<FuncDef>> {
    let e = best_in(APP_FUNCS, z_name, n_arg)
        .or_else(|| best_in(OVERLOAD_FUNCS, z_name, n_arg))
        .or_else(|| best_in(BUILTINS, z_name, n_arg))
        .or_else(|| {
            cfg!(feature = "soundex")
                .then(|| best_in(EXTRA_FUNCS, z_name, n_arg))
                .flatten()
        })?;
    Some(Rc::new(FuncDef {
        name: e.0.to_string(),
        n_arg: e.1,
        func_flags: e.2,
        i_arg: e.3,
        x_finalize: e.4 != Scalar,
        x_value: e.4 == WAgg,
        vtab_func: None,
        fid: crate::func::Fid::from_name(e.0),
    }))
}

/// `sqlite3FindFunction` with the connection's application-defined
/// scalar functions (`db->aFunc`): a name the built-in catalogue does not
/// have at this arity is looked up among them (registered with `nArg =
/// -1`, no flags: not constant, so never factored out). An application
/// function may overload a built-in name with another arity.
pub fn sqlite3_find_function_db(p: &super::Parse, z_name: &str, n_arg: i32) -> Option<Rc<FuncDef>> {
    // `db->aFunc` is searched before the built-ins: PRAGMA
    // case_sensitive_like's re-registered `like`.
    if let Some(cs) = p.vars.like_case
        && let Some(d) = like_conn_def(cs, z_name, n_arg)
    {
        return Some(d);
    }
    if let Some(d) = sqlite3_find_function(z_name, n_arg) {
        return Some(d);
    }
    // An aggregate registered on the connection (xStep / xFinal, no
    // xValue: not a window function).
    let is_agg = p
        .vars
        .app_aggs
        .as_ref()
        .is_some_and(|a| a.iter().any(|f| f.eq_ignore_ascii_case(z_name)));
    if !is_agg {
        let apps = p.vars.app_funcs.as_ref()?;
        if !apps.iter().any(|f| f.eq_ignore_ascii_case(z_name)) {
            return None;
        }
    }
    Some(Rc::new(FuncDef {
        name: z_name.to_ascii_lowercase(),
        n_arg: -1,
        func_flags: 0,
        i_arg: 0,
        x_finalize: is_agg,
        // graphitesql extension: a registered aggregate may be used as a
        // window function (recomputed per frame, see
        // `window::is_app_aggregate`).
        x_value: is_agg,
        vtab_func: None,
        // An application function: called through `FuncHost::call_udf`.
        fid: crate::func::Fid::Other,
    }))
}

/// The `like(X,Y)` / `like(X,Y,Z)` that `sqlite3RegisterLikeFunctions`
/// (PRAGMA case_sensitive_like, either value) registers on the connection:
/// `sqlite3CreateFunc` gives it only `SQLITE_UTF8` — no longer
/// `SQLITE_FUNC_BUILTIN` nor `SQLITE_FUNC_CONSTANT` — then the pragma adds
/// `SQLITE_FUNC_LIKE`, `SQLITE_FUNC_CASE` when case-sensitive, and clears
/// `SQLITE_FUNC_UNSAFE`. `None` for another name or arity.
pub fn like_conn_def(case_sensitive: bool, z_name: &str, n_arg: i32) -> Option<Rc<FuncDef>> {
    if !z_name.eq_ignore_ascii_case("like") {
        return None;
    }
    let n = match n_arg {
        2 | 3 => n_arg as i16,
        -2 => 2,
        _ => return None,
    };
    Some(Rc::new(FuncDef {
        name: String::from("like"),
        n_arg: n,
        func_flags: SQLITE_UTF8
            | SQLITE_FUNC_LIKE
            | if case_sensitive { SQLITE_FUNC_CASE } else { 0 },
        i_arg: 0,
        x_finalize: false,
        x_value: false,
        vtab_func: None,
        fid: crate::func::Fid::like,
    }))
}

/// Every built-in name (for diagnostics and tests).
pub fn builtin_names() -> Vec<&'static str> {
    BUILTINS
        .iter()
        .chain(APP_FUNCS)
        .chain(OVERLOAD_FUNCS)
        .map(|e| e.0)
        .collect()
}

/// The built-in table for `PRAGMA function_list` (DDL area): `(zName, nArg,
/// funcFlags, type)` of every entry, in `BUILTINS` order (func.c's
/// `aBuiltinFunc[]`, then window.c, date.c, json.c and alter.c), `type`
/// being `'w'` for a definition with `xValue` and `'s'` for a scalar.
pub fn builtin_defs() -> impl Iterator<Item = (&'static str, i16, u32, char)> {
    BUILTINS
        .iter()
        .map(|e| (e.0, e.1, e.2, if e.4 == WAgg { 'w' } else { 's' }))
}
