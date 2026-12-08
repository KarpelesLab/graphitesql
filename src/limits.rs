//! Run-time limit categories — the equivalent of SQLite's `SQLITE_LIMIT_*`
//! codes, used with [`Connection::limit`](crate::Connection::limit).
//!
//! Each category has a default and a hard upper bound equal to SQLite's
//! compile-time `SQLITE_MAX_*` value (a stock build), so querying a fresh
//! connection reports exactly what `sqlite3_limit(db, id, -1)` does.

/// `SQLITE_LIMIT_LENGTH`: maximum length of a string or BLOB.
pub const LENGTH: i32 = 0;
/// `SQLITE_LIMIT_SQL_LENGTH`: maximum length of an SQL statement.
pub const SQL_LENGTH: i32 = 1;
/// `SQLITE_LIMIT_COLUMN`: maximum number of columns in a table / result set.
pub const COLUMN: i32 = 2;
/// `SQLITE_LIMIT_EXPR_DEPTH`: maximum expression-tree depth.
pub const EXPR_DEPTH: i32 = 3;
/// `SQLITE_LIMIT_COMPOUND_SELECT`: maximum terms in a compound `SELECT`.
pub const COMPOUND_SELECT: i32 = 4;
/// `SQLITE_LIMIT_VDBE_OP`: maximum VM program size.
pub const VDBE_OP: i32 = 5;
/// `SQLITE_LIMIT_FUNCTION_ARG`: maximum number of function arguments.
pub const FUNCTION_ARG: i32 = 6;
/// `SQLITE_LIMIT_ATTACHED`: maximum number of attached databases.
pub const ATTACHED: i32 = 7;
/// `SQLITE_LIMIT_LIKE_PATTERN_LENGTH`: maximum `LIKE`/`GLOB` pattern length.
pub const LIKE_PATTERN_LENGTH: i32 = 8;
/// `SQLITE_LIMIT_VARIABLE_NUMBER`: maximum parameter index.
pub const VARIABLE_NUMBER: i32 = 9;
/// `SQLITE_LIMIT_TRIGGER_DEPTH`: maximum trigger recursion depth.
pub const TRIGGER_DEPTH: i32 = 10;
/// `SQLITE_LIMIT_WORKER_THREADS`: maximum auxiliary worker threads.
pub const WORKER_THREADS: i32 = 11;
/// `SQLITE_LIMIT_PARSER_DEPTH`: maximum parser stack depth.
pub const PARSER_DEPTH: i32 = 12;
/// `SQLITE_LIMIT_SCHEMA`: maximum number of schema objects (tables, indexes,
/// triggers, views) in one database. Exceeding it while loading or extending
/// the schema fails with `too many schema objects`.
pub const SCHEMA: i32 = 13;
/// `SQLITE_LIMIT_TRIGGER_STEPS`: maximum number of statements in one trigger
/// body (`trigger "X" contains too many steps`).
pub const TRIGGER_STEPS: i32 = 14;
/// `SQLITE_LIMIT_CTES`: maximum number of common table expressions in one
/// statement (`too many CTEs`); 0 disables the check.
pub const CTES: i32 = 15;

/// Number of limit categories.
pub const N: usize = 16;

/// The default value of each category (a stock SQLite build).
pub(crate) const DEFAULTS: [i32; N] = [
    1_000_000_000, // LENGTH
    1_000_000_000, // SQL_LENGTH
    2000,          // COLUMN
    1000,          // EXPR_DEPTH
    500,           // COMPOUND_SELECT
    250_000_000,   // VDBE_OP
    1000,          // FUNCTION_ARG
    10,            // ATTACHED
    50000,         // LIKE_PATTERN_LENGTH
    32766,         // VARIABLE_NUMBER
    1000,          // TRIGGER_DEPTH
    0,             // WORKER_THREADS
    2500,          // PARSER_DEPTH
    10_000_000,    // SCHEMA
    65000,         // TRIGGER_STEPS
    50000,         // CTES
];

/// The hard upper bound of each category (`SQLITE_MAX_*`); a larger requested
/// value is silently clamped to it.
pub(crate) const HARD: [i32; N] = {
    let mut h = DEFAULTS;
    h[WORKER_THREADS as usize] = 8;
    h
};

/// `SQLITE_MIN_LENGTH`: the smallest value `LENGTH` may be lowered to.
pub(crate) const MIN_LENGTH: i32 = 30;
