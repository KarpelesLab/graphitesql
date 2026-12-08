//! Error and result types.
//!
//! graphitesql mirrors SQLite's primary result codes so that callers familiar
//! with SQLite get predictable, recognizable errors. The extended result codes
//! will be layered on as the engine grows (tracked in `ROADMAP.md`).

use alloc::string::String;
use core::fmt;

/// A `Result` whose error is graphitesql's [`Error`].
pub type Result<T> = core::result::Result<T, Error>;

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
    /// A constraint violation (`SQLITE_CONSTRAINT`).
    Constraint(String),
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
            Error::Error(_)
            | Error::ErrorAt(..)
            | Error::Parse(_)
            | Error::ParseAt(..)
            | Error::Unsupported(_) => 1, // SQLITE_ERROR
            Error::Corrupt(_) => 11,    // SQLITE_CORRUPT
            Error::Io(_) => 10,         // SQLITE_IOERR
            Error::Busy => 5,           // SQLITE_BUSY
            Error::CantOpen(_) => 14,   // SQLITE_CANTOPEN
            Error::Constraint(_) => 19, // SQLITE_CONSTRAINT
            Error::Abort(_) => 4,       // SQLITE_ABORT
            Error::Locked(_) => 6,      // SQLITE_LOCKED
        }
    }

    /// The byte offset of the offending token within the parsed SQL, when known (a
    /// [`ParseAt`](Error::ParseAt) syntax error or an [`ErrorAt`](Error::ErrorAt)
    /// located resolution error) — the equivalent of SQLite's
    /// `sqlite3_error_offset`. `None` for every other error, including a `Parse`
    /// without a locatable token (`incomplete input`).
    pub fn parse_offset(&self) -> Option<usize> {
        match self {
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
            Error::Constraint(m) => write!(f, "{m}"),
            Error::Parse(m) | Error::ParseAt(m, _) => write!(f, "SQL error: {m}"),
            Error::Unsupported(m) => write!(f, "not yet implemented: {m}"),
            // SQLite's own message, verbatim (like `Constraint`).
            Error::Abort(m) | Error::Locked(m) => write!(f, "{m}"),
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
    }
}
