//! Error and result types.
//!
//! graphitesql mirrors SQLite's primary result codes so that callers familiar
//! with SQLite get predictable, recognizable errors; [`Error::extended_code`]
//! adds SQLite's extended constraint codes.

use alloc::string::String;
use core::fmt;

/// A `Result` whose error is graphitesql's [`Error`].
pub type Result<T> = core::result::Result<T, Error>;

/// The message of `sqlite3_create_collation` replacing or deleting a
/// sequence while statements of the connection run (`SQLITE_BUSY`).
pub(crate) const COLLATION_BUSY: &str =
    "unable to delete/modify collation sequence due to active statements";

/// An error returned by graphitesql.
///
/// Variants are named after the corresponding SQLite primary result codes
/// (`SQLITE_*`) to keep the mapping obvious. [`Error::code`] returns the numeric
/// code SQLite would use, which is handy for compatibility shims and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    /// Generic error (`SQLITE_ERROR`), with a human-readable message.
    Error(String),
    /// Like [`Error`](Error::Error) — same `SQLITE_ERROR` code and the *identical*
    /// human-readable message — but carrying the byte offset of the offending token
    /// within the parsed SQL (e.g. the position of a function call whose argument
    /// count is wrong), so the shell can place its `^--- error here` caret exactly
    /// even when the token text repeats. The `Display` is byte-for-byte the same as
    /// `Error`; only [`Error::parse_offset`] differs.
    ErrorAt(String, usize),
    /// The database file is malformed (`SQLITE_CORRUPT`).
    Corrupt(String),
    /// A disk I/O error occurred in the VFS (`SQLITE_IOERR`).
    Io(String),
    /// The database file is locked (`SQLITE_BUSY`).
    Busy,
    /// Access permission denied (`SQLITE_PERM` / `SQLITE_CANTOPEN`).
    CantOpen(String),
    /// A constraint violation (`SQLITE_CONSTRAINT`). The message names the
    /// constraint the way SQLite's `errmsg` does; [`Error::extended_code`]
    /// derives the extended code from it (`NOT NULL` → 1299, `CHECK` → 275, …).
    Constraint(String),
    /// A constraint violation (`SQLITE_CONSTRAINT`) whose extended result code
    /// the message alone does not determine — a `PRIMARY KEY` or rowid conflict
    /// (worded like a `UNIQUE` one, as in SQLite) or a trigger's `RAISE()` with
    /// arbitrary text. The `i32` is the exact extended code (e.g.
    /// `SQLITE_CONSTRAINT_PRIMARYKEY` = 1555); the message is SQLite's `errmsg`.
    ConstraintCode(String, i32),
    /// SQL could not be tokenized or parsed, or a logic error in SQL
    /// (`SQLITE_ERROR`, surfaced separately for clearer diagnostics).
    Parse(String),
    /// A syntax error carrying the byte offset of the offending token within the
    /// parsed SQL (`SQLITE_ERROR`), like [`Parse`](Error::Parse) but with the
    /// location SQLite's `sqlite3_error_offset` reports — used to place the shell's
    /// `^--- error here` caret exactly even when the token text repeats. The message
    /// is identical to the `Parse` form; the offset is into the SQL text passed to
    /// the parser.
    ParseAt(String, usize),
    /// An operation was attempted that this build does not yet implement.
    ///
    /// Not a SQLite code; it exists so the engine can fail loudly and
    /// specifically while under construction rather than silently misbehave.
    Unsupported(&'static str),
    /// An operation was aborted (`SQLITE_ABORT`), e.g. I/O on an incremental
    /// [`Blob`](crate::Blob) handle whose row was modified since it was opened.
    Abort(String),
    /// A table or the schema is locked by another connection sharing the same
    /// cache (`SQLITE_LOCKED`; extended code `SQLITE_LOCKED_SHAREDCACHE`, 262).
    /// The message is SQLite's, e.g. `database table is locked: t`.
    Locked(String),
    /// The authorizer denied what the statement needs (`SQLITE_AUTH`) and
    /// the message does not say so itself (`vtable constructor failed:
    /// t` of a virtual table whose constructor's internal statement was
    /// denied).
    Auth(String),
}

impl Error {
    /// The SQLite primary result code corresponding to this error.
    ///
    /// [`Error::Unsupported`] maps to `SQLITE_ERROR` (1) since SQLite has no
    /// equivalent concept.
    pub fn code(&self) -> i32 {
        match self {
            // A few generic (`Error`) messages map to a specific SQLite extended
            // code, keyed off the fixed message rather than a dedicated variant: a
            // "datatype mismatch" (non-integer `LIMIT`/`OFFSET`, incompatible INTEGER
            // PRIMARY KEY value) is `SQLITE_MISMATCH` (20), and a "string or blob too
            // big" is `SQLITE_TOOBIG` (18).
            Error::Error(m) | Error::ErrorAt(m, _) if m == "datatype mismatch" => 20,
            Error::Error(m) | Error::ErrorAt(m, _) if m == "string or blob too big" => 18,
            // Opening a non-database file (e.g. `VACUUM INTO` a junk target) is
            // `SQLITE_NOTADB` (26).
            Error::Error(m) | Error::ErrorAt(m, _) if m == "file is not a database" => 26,
            // Replacing or deleting a collating sequence while statements
            // run is `SQLITE_BUSY` (5).
            Error::Error(m) | Error::ErrorAt(m, _) if m == COLLATION_BUSY => 5,
            Error::Error(_)
            | Error::ErrorAt(..)
            | Error::Parse(_)
            | Error::ParseAt(..)
            | Error::Unsupported(_) => 1, // SQLITE_ERROR
            Error::Corrupt(_) => 11,  // SQLITE_CORRUPT
            Error::Io(_) => 10,       // SQLITE_IOERR
            Error::Busy => 5,         // SQLITE_BUSY
            Error::CantOpen(_) => 14, // SQLITE_CANTOPEN
            Error::Constraint(_) | Error::ConstraintCode(..) => 19, // SQLITE_CONSTRAINT
            Error::Abort(_) => 4,     // SQLITE_ABORT
            Error::Locked(_) => 6,    // SQLITE_LOCKED
            Error::Auth(_) => 23,     // SQLITE_AUTH
        }
    }

    /// The SQLite *extended* result code for this error (what
    /// `sqlite3_extended_errcode` reports): for a constraint violation one of
    /// `SQLITE_CONSTRAINT_CHECK` (275), `_FOREIGNKEY` (787), `_NOTNULL` (1299),
    /// `_PRIMARYKEY` (1555), `_TRIGGER` (1811), `_UNIQUE` (2067), `_ROWID`
    /// (2579) or `_DATATYPE` (3091), else the plain constraint code; for every
    /// other error the same value as [`code`](Self::code).
    pub fn extended_code(&self) -> i32 {
        match self {
            Error::ConstraintCode(_, c) => *c,
            Error::Constraint(m) => {
                let starts = |p: &str| m.starts_with(p);
                if starts("UNIQUE constraint failed") {
                    2067
                } else if starts("NOT NULL constraint failed") {
                    1299
                } else if starts("CHECK constraint failed") {
                    275
                } else if starts("FOREIGN KEY constraint failed") {
                    787
                } else if starts("cannot store ") {
                    3091
                } else {
                    19
                }
            }
            _ => self.code(),
        }
    }

    /// Whether this is a constraint violation (`SQLITE_CONSTRAINT`, either
    /// [`Constraint`](Self::Constraint) or [`ConstraintCode`](Self::ConstraintCode)).
    pub fn is_constraint(&self) -> bool {
        matches!(self, Error::Constraint(_) | Error::ConstraintCode(..))
    }

    /// The byte offset of the offending token within the parsed SQL, when known (a
    /// [`ParseAt`](Error::ParseAt) syntax error or an [`ErrorAt`](Error::ErrorAt)
    /// located resolution error) — the equivalent of SQLite's
    /// `sqlite3_error_offset`. `None` for every other error, including a `Parse`
    /// without a locatable token (`incomplete input`), and an `ErrorAt` whose
    /// offset is `usize::MAX` — an error SQLite itself reports with no position.
    pub fn parse_offset(&self) -> Option<usize> {
        match self {
            Error::ErrorAt(_, usize::MAX) => None,
            Error::ParseAt(_, off) | Error::ErrorAt(_, off) => Some(*off),
            _ => None,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Error(m) | Error::ErrorAt(m, _) => write!(f, "error: {m}"),
            Error::Corrupt(m) => write!(f, "database disk image is malformed: {m}"),
            Error::Io(m) => write!(f, "disk I/O error: {m}"),
            Error::Busy => write!(f, "database is locked"),
            Error::CantOpen(m) => write!(f, "unable to open database file: {m}"),
            // The message already names the specific constraint (`UNIQUE
            // constraint failed: t.a`, `CHECK constraint failed: …`, a `RAISE()`
            // string, the STRICT `cannot store …` text), matching sqlite's
            // `errmsg` verbatim — so no redundant outer prefix is added.
            Error::Constraint(m) | Error::ConstraintCode(m, _) => write!(f, "{m}"),
            Error::Parse(m) | Error::ParseAt(m, _) => write!(f, "SQL error: {m}"),
            Error::Unsupported(m) => write!(f, "not yet implemented: {m}"),
            // SQLite's own message, verbatim (like `Constraint`).
            Error::Abort(m) | Error::Locked(m) | Error::Auth(m) => write!(f, "{m}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::Error;
    use alloc::string::ToString;

    #[test]
    fn message_keyed_extended_codes() {
        // A datatype mismatch is SQLITE_MISMATCH (20), a too-big value is
        // SQLITE_TOOBIG (18); every other generic error stays SQLITE_ERROR (1).
        assert_eq!(Error::Error("datatype mismatch".to_string()).code(), 20);
        assert_eq!(
            Error::ErrorAt("datatype mismatch".to_string(), 4).code(),
            20
        );
        assert_eq!(
            Error::Error("string or blob too big".to_string()).code(),
            18
        );
        assert_eq!(Error::Error("no such column: x".to_string()).code(), 1);
        assert_eq!(Error::Constraint("UNIQUE …".to_string()).code(), 19);
        let pk = Error::ConstraintCode("UNIQUE constraint failed: t.a".to_string(), 1555);
        assert_eq!((pk.code(), pk.extended_code()), (19, 1555));
        let nn = Error::Constraint("NOT NULL constraint failed: t.a".to_string());
        assert_eq!(nn.extended_code(), 1299);
        assert_eq!(Error::Busy.extended_code(), 5);
    }
}
