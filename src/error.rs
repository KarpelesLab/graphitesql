//! Error and result types.
//!
//! graphitesql mirrors SQLite's primary result codes so that callers familiar
//! with SQLite get predictable, recognizable errors; [`Error::extended_code`]
//! adds SQLite's extended result codes (constraint and corruption kinds).

use alloc::string::String;
use core::fmt;

/// A `Result` whose error is graphitesql's [`Error`].
pub type Result<T> = core::result::Result<T, Error>;

/// The message of `sqlite3_create_collation` replacing or deleting a
/// sequence while statements of the connection run (`SQLITE_BUSY`).
pub(crate) const COLLATION_BUSY: &str =
    "unable to delete/modify collation sequence due to active statements";

/// `sqlite3ErrStr(SQLITE_CORRUPT)`: the message every corruption error
/// reports unless the engine raised it with one of SQLite's own corruption
/// messages (see [`Error::corrupt_detail`]).
pub(crate) const CORRUPT_MSG: &str = "database disk image is malformed";

/// `SQLITE_CORRUPT_VTAB`: corruption a virtual table (FTS3/4, FTS5, R-Tree)
/// found in its shadow tables.
pub(crate) const SQLITE_CORRUPT_VTAB: i32 = 11 | (1 << 8);
/// `SQLITE_CORRUPT_INDEX`: an index entry missing for a row being deleted.
pub(crate) const SQLITE_CORRUPT_INDEX: i32 = 11 | (3 << 8);

/// Whether `m` is a message SQLite itself reports for a corruption error
/// (`sqlite3_errmsg`), as opposed to an internal diagnostic of where the
/// engine found the damage: `database disk image is malformed`, the
/// schema's `malformed database schema (...)`, and the messages the
/// virtual-table modules leave in `zErrMsg` (FTS5's `fts5: ...`, R-Tree's
/// `undersize RTree blobs ...`, zipfile's).
fn is_sqlite_corrupt_message(m: &str) -> bool {
    m == CORRUPT_MSG
        || m.starts_with("malformed database schema (")
        || m.starts_with("fts5: ")
        || m.starts_with("malformed inverted index for FTS5 table ")
        || m.starts_with("undersize RTree blobs in ")
        || m == "zip archive is corrupt"
        || m.starts_with("failed to read LFH at offset ")
}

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
    /// The database file is malformed (`SQLITE_CORRUPT`). The string is
    /// either SQLite's own message for the error or an internal diagnostic
    /// of where the damage was found; [`Display`](core::fmt::Display) and
    /// [`Error::message`] report SQLite's text (`database disk image is
    /// malformed` for a diagnostic), [`Error::corrupt_detail`] the
    /// diagnostic.
    Corrupt(String),
    /// Like [`Corrupt`](Error::Corrupt) (`SQLITE_CORRUPT`), with the exact
    /// extended result code: `SQLITE_CORRUPT_VTAB` (267),
    /// `SQLITE_CORRUPT_SEQUENCE` (523) or `SQLITE_CORRUPT_INDEX` (779).
    CorruptCode(String, i32),
    /// A disk I/O error occurred in the VFS (`SQLITE_IOERR`).
    Io(String),
    /// The database file is locked (`SQLITE_BUSY`).
    Busy,
    /// A read transaction in WAL mode cannot become a write transaction:
    /// another connection committed since it began, so its snapshot is no
    /// longer the newest (`SQLITE_BUSY`; extended code
    /// `SQLITE_BUSY_SNAPSHOT`, 517). Ending the transaction and starting
    /// again is the way out; retrying the statement in it fails the same.
    BusySnapshot,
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
    /// A read-only database cannot do what the statement needs
    /// (`SQLITE_READONLY`), with the exact extended result code: e.g.
    /// `SQLITE_READONLY_ROLLBACK` (776), a hot journal a read-only
    /// connection cannot roll back. The message is SQLite's `attempt to
    /// write a readonly database`.
    ReadOnlyCode(i32),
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
            // `ATTACH` of a file that cannot be opened is `SQLITE_CANTOPEN`
            // (14).
            Error::Error(m) | Error::ErrorAt(m, _)
                if m.starts_with("unable to open database: ") =>
            {
                14
            }
            // Replacing or deleting a collating sequence while statements
            // run is `SQLITE_BUSY` (5).
            Error::Error(m) | Error::ErrorAt(m, _) if m == COLLATION_BUSY => 5,
            Error::Error(_)
            | Error::ErrorAt(..)
            | Error::Parse(_)
            | Error::ParseAt(..)
            | Error::Unsupported(_) => 1, // SQLITE_ERROR
            Error::Corrupt(_) | Error::CorruptCode(..) => 11, // SQLITE_CORRUPT
            Error::Io(_) => 10,                               // SQLITE_IOERR
            Error::Busy | Error::BusySnapshot => 5,           // SQLITE_BUSY
            Error::CantOpen(_) => 14,                         // SQLITE_CANTOPEN
            Error::Constraint(_) | Error::ConstraintCode(..) => 19, // SQLITE_CONSTRAINT
            Error::Abort(_) => 4,                             // SQLITE_ABORT
            Error::Locked(_) => 6,                            // SQLITE_LOCKED
            Error::Auth(_) => 23,                             // SQLITE_AUTH
            Error::ReadOnlyCode(_) => 8,                      // SQLITE_READONLY
        }
    }

    /// The SQLite *extended* result code for this error (what
    /// `sqlite3_extended_errcode` reports): for a constraint violation one of
    /// `SQLITE_CONSTRAINT_CHECK` (275), `_FOREIGNKEY` (787), `_NOTNULL` (1299),
    /// `_PRIMARYKEY` (1555), `_TRIGGER` (1811), `_UNIQUE` (2067), `_ROWID`
    /// (2579) or `_DATATYPE` (3091), else the plain constraint code; for a
    /// [`CorruptCode`](Self::CorruptCode) its `SQLITE_CORRUPT_*` code; for
    /// every other error the same value as [`code`](Self::code).
    pub fn extended_code(&self) -> i32 {
        match self {
            Error::ConstraintCode(_, c) | Error::CorruptCode(_, c) | Error::ReadOnlyCode(c) => *c,
            Error::BusySnapshot => 517, // SQLITE_BUSY_SNAPSHOT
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

    /// Whether this is a corruption error (`SQLITE_CORRUPT`, either
    /// [`Corrupt`](Self::Corrupt) or [`CorruptCode`](Self::CorruptCode)).
    pub fn is_corrupt(&self) -> bool {
        matches!(self, Error::Corrupt(_) | Error::CorruptCode(..))
    }

    /// The internal diagnostic of a corruption error (`cell offset past end
    /// of page`, ...) that SQLite does not report: its message is the plain
    /// `database disk image is malformed`. `None` for a
    /// corruption error raised with SQLite's own message, and for every
    /// other error.
    pub fn corrupt_detail(&self) -> Option<&str> {
        match self {
            Error::Corrupt(m) | Error::CorruptCode(m, _) if !is_sqlite_corrupt_message(m) => {
                Some(m)
            }
            _ => None,
        }
    }

    /// The error's bare message, without the [`Display`](core::fmt::Display)
    /// prefix some variants carry (`error: `, `SQL error: `, ...): for a
    /// corruption error the text `sqlite3_errmsg` reports (see
    /// [`corrupt_detail`](Self::corrupt_detail)).
    pub fn message(&self) -> &str {
        match self {
            Error::Corrupt(m) | Error::CorruptCode(m, _) => {
                if is_sqlite_corrupt_message(m) {
                    m
                } else {
                    CORRUPT_MSG
                }
            }
            Error::Error(m)
            | Error::ErrorAt(m, _)
            | Error::Io(m)
            | Error::CantOpen(m)
            | Error::Constraint(m)
            | Error::ConstraintCode(m, _)
            | Error::Parse(m)
            | Error::ParseAt(m, _)
            | Error::Abort(m)
            | Error::Locked(m)
            | Error::Auth(m) => m,
            Error::Busy | Error::BusySnapshot => "database is locked",
            Error::ReadOnlyCode(_) => "attempt to write a readonly database",
            Error::Unsupported(m) => m,
        }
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
            // SQLite's message verbatim: an internal diagnostic of where the
            // damage was found stays out of it (`corrupt_detail`, `Debug`).
            Error::Corrupt(_) | Error::CorruptCode(..) => f.write_str(self.message()),
            Error::Io(m) => write!(f, "disk I/O error: {m}"),
            Error::Busy | Error::BusySnapshot => write!(f, "database is locked"),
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
            Error::ReadOnlyCode(_) => f.write_str(self.message()),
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
        let snap = Error::BusySnapshot;
        assert_eq!((snap.code(), snap.extended_code()), (5, 517));
        assert_eq!(snap.to_string(), "database is locked");
    }

    #[test]
    fn corrupt_messages() {
        // An internal diagnostic is hidden behind SQLite's message.
        let d = Error::Corrupt("cell offset past end of page".to_string());
        assert_eq!(d.to_string(), "database disk image is malformed");
        assert_eq!(d.message(), "database disk image is malformed");
        assert_eq!(d.corrupt_detail(), Some("cell offset past end of page"));
        assert_eq!((d.code(), d.extended_code()), (11, 11));
        // SQLite's own corruption messages are reported verbatim.
        let s = Error::Corrupt("malformed database schema (t)".to_string());
        assert_eq!(s.to_string(), "malformed database schema (t)");
        assert_eq!(s.corrupt_detail(), None);
        let v = Error::CorruptCode("fts5: checksum mismatch for table \"f\"".to_string(), 267);
        assert_eq!(v.message(), "fts5: checksum mismatch for table \"f\"");
        assert_eq!((v.code(), v.extended_code()), (11, 267));
        assert!(v.is_corrupt() && d.is_corrupt() && !Error::Busy.is_corrupt());
    }
}
