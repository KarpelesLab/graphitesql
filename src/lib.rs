//! # graphitesql
//!
//! A pure, safe, `no_std`-capable Rust re-implementation of [SQLite].
//!
//! graphitesql is a single crate that reads and writes the **SQLite version 3
//! on-disk file format** and speaks a large subset of SQLite's SQL dialect. It
//! contains **no `unsafe`**, depends only on `core` + `alloc` (plus, with the
//! `std` feature, the in-house `oscall` crate for OS file locks), and is
//! designed to run anywhere from a server to a WebAssembly sandbox.
//!
//! ## Status
//!
//! graphitesql opens real SQLite databases, runs SQL (`SELECT` with joins,
//! aggregates, `GROUP BY`/`ORDER BY`/`LIMIT`; `CREATE TABLE`, `INSERT`,
//! `UPDATE`, `DELETE`; transactions), and **writes databases the real
//! `sqlite3` opens with `PRAGMA integrity_check = ok`**. It reads WAL-mode
//! databases (overlaying the `-wal`). The architecture and remaining breadth
//! work (indexes on write, more SQL) live in `ROADMAP.md`.
//!
//! ## Design goals
//!
//! * **File-format compatible.** A database created by SQLite must be readable
//!   and writable by graphitesql and vice-versa, byte for byte.
//! * **Safe.** `#![deny(unsafe_code)]` — the entire SQL/storage engine is
//!   `unsafe`-free. The only `unsafe` in the crate lives in the two opt-in FFI
//!   binding shims (`capi`, `wasm`), each `#[allow(unsafe_code)]` and off by
//!   default; the default build contains no `unsafe` and no FFI.
//! * **Portable.** `#![no_std]` + `alloc`. Optional `std` feature adds a
//!   file-backed VFS and `std::error::Error` integration.
//! * **Single crate.** Everything (storage, B-tree, SQL, VM, and the optional
//!   C-ABI / WebAssembly bindings) lives here.
//!
//! ## Feature flags
//!
//! * `std` *(default)* — enables the [`std`]-file VFS and `std::error::Error`.
//!   On Unix and Windows it pulls in the in-house `oscall` crate, whose
//!   byte-range locks let the VFS take SQLite's own cross-process locks, so
//!   graphitesql and sqlite3 processes share a database safely (needs rustc
//!   1.95). Disable for `no_std` targets (no dependencies at all); an in-memory
//!   VFS is always available.
//! * `fts5` *(default)* — registers the built-in FTS5 full-text-search virtual
//!   table (the `MATCH` query language, `bm25()`/`rank` ranking, `highlight()`).
//!   Disable to drop full-text search and shrink the build.
//! * `capi` — a `libsqlite3`-compatible C ABI (`extern "C"` `sqlite3_*` symbols);
//!   builds the `cdylib`/`staticlib`. Pulls in `std`. Uses `unsafe` (raw pointers).
//! * `wasm` — WebAssembly (browser) bindings via `wasm-bindgen`, with an
//!   OPFS-backed VFS. Uses `unsafe` (wasm-bindgen glue) and `js-sys`/`web-sys`.
//!
//! ## Attribution
//!
//! SQLite is public domain, created by D. Richard Hipp and contributors.
//! graphitesql uses SQLite's source and documentation only as a specification
//! reference; no SQLite code is compiled into this crate. See `NOTICE` and
//! `ATTRIBUTION.md`.
//!
//! [SQLite]: https://www.sqlite.org/

#![no_std]
// The engine is `unsafe`-free. `deny` (not `forbid`) so the two opt-in FFI shims
// below (`capi`, `wasm`) can carry a localized `#[allow(unsafe_code)]` — a C ABI
// needs raw pointers and wasm-bindgen generates `unsafe` glue. The default build
// (neither feature) contains no `unsafe`.
#![deny(unsafe_code)]
#![cfg_attr(docsrs, feature(doc_cfg))]

extern crate alloc;

// (`test`: the unit-test harness links std anyway, and runs tests on
// several threads, which the `no_std` single-thread state below can't serve.)
#[cfg(any(feature = "std", test))]
extern crate std;

// First, so its `cov!` hook macros are in scope in every module below.
#[macro_use]
#[doc(hidden)]
pub mod fuzzcov;

/// A `libsqlite3`-compatible C ABI (subset) over the engine — `extern "C"`
/// `sqlite3_*` symbols. Opt-in (`capi` feature); uses `unsafe` (raw pointers).
#[cfg(feature = "capi")]
#[allow(unsafe_code)]
pub mod capi;

/// WebAssembly (browser) bindings via `wasm-bindgen`, with an OPFS-backed VFS.
/// Opt-in (`wasm` feature); uses `unsafe` (wasm-bindgen glue).
#[cfg(feature = "wasm")]
#[allow(unsafe_code)]
pub mod wasm;

pub mod collation;
pub mod error;
// Low-level implementation modules are `pub` only so the FFI binding modules
// (`capi`, `wasm`) and the test suite can reach them;
// they are NOT part of graphitesql's stable, SQLite-compatible public API. Mark
// them `#[doc(hidden)]` so they are excluded from the generated docs and from
// `cargo-semver-checks` — internal churn (e.g. a new field on `vtab::Fts5Tok`)
// must not force a version bump. The curated API is the crate-root re-exports
// below (`Connection`, `Value`, `Error`, the session/changeset types, …), plus
// `error`, `session`, and `vfs` (a documented custom-VFS extension point).
#[doc(hidden)]
pub mod util;

mod value;
pub use value::{
    Collation, SerialType, Text, Value, ValueRef, ValueType, cmp_text, cmp_values, cmp_values_coll,
};

#[doc(hidden)]
pub mod btree;
#[doc(hidden)]
pub mod connection;
#[doc(hidden)]
pub mod format;
#[doc(hidden)]
pub mod func;

pub(crate) mod geopoly;
pub mod limits;
#[doc(hidden)]
pub mod pager;
#[doc(hidden)]
pub mod schema;
pub mod session;
#[doc(hidden)]
pub mod sql;
pub mod vfs;
/// The SQLite code generator + VDBE port (see the module docs).
#[doc(hidden)]
pub mod vm;
#[doc(hidden)]
pub mod vtab;

pub use collation::{Collations, CustomCollation, TextEncoding};
pub use connection::stmt::{Row, Rows, Statement};
pub use connection::{
    AggregateFactory, AggregateFunction, Backup, BackupStep, Blob, Connection, Params, QueryResult,
    ScalarFunction, SharedCache, UpdateOp,
};
pub use error::{Error, Result};
pub use vm::vdbe::scanstatus::{ScanStatusEntry, ScanStatusReport};

/// The former home of the connection (`crate::connection`), of the built-in
/// functions (`crate::func`) and of the tree-walking executor, deleted when
/// the VM became the only engine. These aliases keep the old paths
/// compiling.
#[doc(hidden)]
pub mod exec {
    pub use crate::connection::*;
    pub use crate::func::{datetime, json};
    /// Former `exec::eval`.
    pub mod eval {
        pub use crate::connection::Params;
        pub use crate::func::ops::{format_real, to_text};
    }
}
pub use session::{
    ChangeOp, Changegroup, Changeset, ChangesetIter, ConflictAction, ConflictType, Rebaser, Session,
};
pub use vtab::vm_carray::CArray;

/// The version of the SQLite file format graphitesql targets.
///
/// graphitesql reads and writes file-format version 3, which has been stable
/// and forward/backward compatible across every SQLite 3.x release.
pub const SQLITE_FILE_FORMAT: u32 = 3;

/// The SQLite release whose documented behavior graphitesql tracks as its
/// compatibility target. See `ATTRIBUTION.md`.
pub const TARGET_SQLITE_VERSION: &str = "3.55.0";

/// The value returned by the `sqlite_source_id()` SQL function.
///
/// SQLite reports the exact source-control identifier of its C build here, in a
/// `YYYY-MM-DD HH:MM:SS <hash>` shape. graphitesql is an independent
/// reimplementation with no SQLite source compiled in, so — like
/// [`TARGET_SQLITE_VERSION`] — this is graphitesql's own identifier in that
/// shape rather than an impersonation of a particular C build. Callers that log
/// or display the source id (many drivers fetch it at startup beside
/// `sqlite_version()`) get a well-formed string instead of an error.
pub const TARGET_SQLITE_SOURCE_ID: &str =
    "2025-01-01 00:00:00 graphitesql00000000000000000000000000000000000000";
