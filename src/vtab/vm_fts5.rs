//! FTS5 on the VM: a port of SQLite 3.55's ext/fts5 as a virtual-table
//! module of the VM (`crate::vm::codegen::vtab::VtabModule`).
//!
//! | Rust | C |
//! |------|---|
//! | [`buffer`] | fts5_buffer.c, fts5_varint.c |
//! | [`config`] | fts5_config.c |
//! | [`tokenize`], [`unicode`] | fts5_tokenize.c, fts5_unicode2.c |
//! | [`hash`] | fts5_hash.c |
//! | [`index`] | fts5_index.c |
//! | [`expr`] | fts5_expr.c, fts5parse.y |
//! | [`storage`] | fts5_storage.c |
//! | [`aux`] | fts5_aux.c |
//! | [`table`] | fts5_main.c |
//! | [`vocab`] | fts5_vocab.c |
//! | [`io`] | the SQL statements the C code runs on its shadow tables |
//!
//! Every C function is ported with its name in snake case (the
//! `sqlite3Fts5` / `fts5` prefix dropped where it is a method) and the
//! doc comment names it. Where the C code keeps a sticky `rc`, the port
//! returns `Result`; `SQLITE_CORRUPT_VTAB` is [`fts5_corrupt`].

#![allow(dead_code)]
// The ports index arrays the way the C loops do.
#![allow(clippy::needless_range_loop, clippy::type_complexity)]

pub(crate) mod aux;
pub(crate) mod buffer;
pub(crate) mod config;
pub(crate) mod expr;
pub(crate) mod hash;
pub(crate) mod index;
pub(crate) mod io;
pub(crate) mod storage;
pub(crate) mod table;
pub(crate) mod tokenize;
pub(crate) mod unicode;
pub(crate) mod vocab;
pub(crate) mod vtabio;

use crate::error::Error;
use alloc::string::String;
use alloc::vec::Vec;

/// `struct Fts5Colset`: the columns a phrase or NEAR group is restricted
/// to (`aiCol[]`, sorted ascending; `nCol` is its length).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Fts5Colset {
    /// `aiCol`.
    pub ai_col: Vec<i32>,
}

/// `FTS5_CORRUPT` (`SQLITE_CORRUPT_VTAB`).
pub(crate) fn fts5_corrupt() -> Error {
    Error::CorruptCode(
        String::from("database disk image is malformed"),
        crate::error::SQLITE_CORRUPT_VTAB,
    )
}

/// `SQLITE_RANGE`.
pub(crate) fn sqlite_range() -> Error {
    Error::Error(String::from("column index out of range"))
}

/// `SQLITE_MISMATCH`.
pub(crate) fn sqlite_mismatch() -> Error {
    Error::Error(String::from("datatype mismatch"))
}

/// `SQLITE_NOMEM`.
pub(crate) fn sqlite_nomem() -> Error {
    Error::Error(String::from("out of memory"))
}

/// `SQLITE_ABORT`.
pub(crate) fn sqlite_abort() -> Error {
    Error::Abort(String::from("query aborted"))
}
