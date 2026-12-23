//! Change-tracking sessions that produce SQLite-compatible **changesets**.
//!
//! A [`Session`] records the row changes an [`Connection`](crate::Connection)
//! makes to its attached tables between the moment the session is created and
//! the moment [`Connection::session_changeset`](crate::Connection::session_changeset)
//! is called, then serializes them into the documented SQLite *changeset*
//! binary format — byte-for-byte compatible with the output of
//! `sqlite3session_changeset()` from SQLite's session extension.
//!
//! # Model
//!
//! This mirrors SQLite's session module:
//!
//! * A session is attached to a database — `main` with
//!   [`Connection::create_session`](crate::Connection::create_session), or
//!   `temp` or an attached database with
//!   [`Connection::create_session_db`](crate::Connection::create_session_db)
//!   — and, via [`Session::attach`], to every table in it.
//! * As the connection runs `INSERT`/`UPDATE`/`DELETE` on an attached table,
//!   the session records the change, keyed by the row's **primary key** (which
//!   may be a single column or several — see below). Only the **first**
//!   operation on a given row within the session's lifetime is remembered (its
//!   op and the row's *original* values); subsequent edits to the same row are
//!   folded in at changeset time by reading the row's current value from the
//!   database. This reproduces SQLite's coalescing rules:
//!   * `INSERT` then `UPDATE` of the same row → a single `INSERT` of the final
//!     values.
//!   * `INSERT` then `DELETE` of the same row → nothing.
//!   * `UPDATE` then `UPDATE` → one `UPDATE` from the original to the final
//!     values.
//! * [`Connection::session_changeset`](crate::Connection::session_changeset)
//!   walks the attached tables and produces the blob. An empty session yields
//!   an empty changeset ([`Session::is_empty`]).
//!
//! # Scope
//!
//! The recorder tracks tables that have a declared **PRIMARY KEY** — a
//! single `INTEGER PRIMARY KEY`, any other single or composite key, or a
//! `WITHOUT ROWID` table — and, once [`Session::config_rowid`] is on, tables
//! without one, keyed by rowid (`SQLITE_SESSION_OBJCONFIG_ROWID`). A session
//! records the changes to its own database only.
//!
//! # The rest of the extension
//!
//! * [`ChangesetIter`] walks a changeset or patchset, from a blob or a stream
//!   (`sqlite3changeset_start` and friends).
//! * [`Changeset`] inverts and concatenates; [`Changegroup`] combines any
//!   number of changesets or patchsets, change by change if need be, against
//!   a database schema if given; [`Rebaser`] rebases.
//! * [`Connection::changeset_apply_v2`](crate::Connection::changeset_apply_v2)
//!   and its siblings apply one, as SQLite does.
//! * [`Connection::session_diff`](crate::Connection::session_diff) records
//!   the difference between two databases' tables.
//!
//! The streaming (`_strm`) forms read and write in chunks of the
//! [streaming chunk size](config_strm_size), at the same points as SQLite.

use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

use crate::error::Result;
use crate::value::Value;

mod group;
mod input;
mod invert;
mod iter;

pub(crate) use group::TableSchema;

pub use group::{Changegroup, Rebaser};
pub use iter::{CHANGESETSTART_INVERT, ChangeInfo, ChangesetIter};

/// Changeset op-code for an inserted row (`SQLITE_INSERT`).
pub(crate) const OP_INSERT: u8 = 18;
/// Changeset op-code for an updated row (`SQLITE_UPDATE`).
pub(crate) const OP_UPDATE: u8 = 23;
/// Changeset op-code for a deleted row (`SQLITE_DELETE`).
pub(crate) const OP_DELETE: u8 = 9;

/// Serial-type marker bytes used inside a changeset record. These match
/// SQLite's `SQLITE_*` value-type constants, which the changeset format reuses.
const T_INT: u8 = 1;
const T_FLOAT: u8 = 2;
const T_TEXT: u8 = 3;
const T_BLOB: u8 = 4;
const T_NULL: u8 = 5;
/// The "field omitted" marker written for an unchanged, non-PK column of an
/// `UPDATE` change.
const T_OMIT: u8 = 0;

/// The kind of a change: an inserted, updated or deleted row
/// (`SQLITE_INSERT`, `SQLITE_UPDATE`, `SQLITE_DELETE`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Hash)]
pub enum ChangeOp {
    /// A row was inserted.
    Insert,
    /// A row was updated.
    Update,
    /// A row was deleted.
    Delete,
}

impl ChangeOp {
    /// The C API constant: `SQLITE_INSERT` (18), `SQLITE_UPDATE` (23) or
    /// `SQLITE_DELETE` (9).
    pub fn code(self) -> i32 {
        i32::from(match self {
            ChangeOp::Insert => OP_INSERT,
            ChangeOp::Update => OP_UPDATE,
            ChangeOp::Delete => OP_DELETE,
        })
    }
}

/// One tracked row change (`SessionChange`). `pk` holds the row's
/// primary-key values (in column order, only the PK columns), used to find
/// the row again and for the bucket hash. `old` holds the row as it was
/// before the first change — the full row for an UPDATE or DELETE; for an
/// INSERT only the key is meaningful (SQLite stores just the PK then).
#[derive(Clone, Debug)]
struct Change {
    op: ChangeOp,
    pk: Vec<Value>,
    old: Vec<Value>,
    /// `bIndirect`: made by a trigger or foreign-key action, or while the
    /// session's indirect mode was on.
    indirect: bool,
    /// `nRecord`: the size of the serialized original record.
    nrecord: usize,
    /// `nMaxSize`: the most this change can add to a changeset.
    max_size: i64,
}

/// Hash one primary-key value into `h` following SQLite's `sessionPreupdateHash`
/// (type byte, then the value's bytes).
fn hash_pk_value(h: u32, v: &Value) -> u32 {
    match v {
        Value::Null => TableChanges::hash_append(h, u32::from(T_NULL)),
        Value::Integer(i) => {
            let h = TableChanges::hash_append(h, u32::from(T_INT));
            TableChanges::hash_i64(h, *i)
        }
        Value::Real(r) => {
            let h = TableChanges::hash_append(h, u32::from(T_FLOAT));
            TableChanges::hash_i64(h, r.to_bits() as i64)
        }
        Value::Text(s) => {
            let h = TableChanges::hash_append(h, u32::from(T_TEXT));
            TableChanges::hash_blob(h, s.as_bytes())
        }
        Value::Blob(b) => {
            let h = TableChanges::hash_append(h, u32::from(T_BLOB));
            TableChanges::hash_blob(h, b)
        }
    }
}

/// The size of a value serialized in a changeset record
/// (`sessionSerializeValue`; `None` is the one-byte undefined marker).
fn serialized_len(v: Option<&Value>) -> usize {
    match v {
        None | Some(Value::Null) => 1,
        Some(Value::Integer(_) | Value::Real(_)) => 9,
        Some(Value::Text(t)) => 1 + input::varint_len(t.byte_len() as u64) + t.byte_len(),
        Some(Value::Blob(b)) => 1 + input::varint_len(b.len() as u64) + b.len(),
    }
}

/// A table's shape as the recorder needs it: the visible column count and
/// the primary-key flags (`None` without a declared primary key).
#[derive(Clone, Debug)]
pub(crate) struct TableLayout {
    pub(crate) ncol: usize,
    pub(crate) pk_flags: Option<Vec<u8>>,
}

/// One table attached to a session (`SessionTable`), with its recorded
/// changes laid out to reproduce SQLite's hash-bucket iteration order (the
/// order of the change records in the changeset).
#[derive(Debug)]
struct TableChanges {
    /// Table name, as attached.
    name: String,
    /// Whether the shape below has been read (`nCol != 0`).
    init: bool,
    /// Number of columns (with `_rowid_` first for an implicit-rowid table).
    ncol: usize,
    /// `abPK`: 0 for a non-PK column, else its 1-based position in the key.
    pk_flags: Vec<u8>,
    /// Whether the table has a key at all (`abPK != 0`).
    has_pk: bool,
    /// `bRowid`: no declared primary key; the rowid stands in.
    rowid: bool,
    /// Hash buckets, each a LIFO chain (newest first).
    buckets: Vec<Vec<Change>>,
    /// Number of distinct rows recorded.
    nentry: usize,
}

impl TableChanges {
    fn new(name: String) -> TableChanges {
        TableChanges {
            name,
            init: false,
            ncol: 0,
            pk_flags: Vec::new(),
            has_pk: false,
            rowid: false,
            buckets: Vec::new(),
            nentry: 0,
        }
    }

    /// SQLite's `HASH_APPEND` step.
    #[inline]
    fn hash_append(h: u32, add: u32) -> u32 {
        (h << 3) ^ h ^ add
    }

    /// `sessionHashAppendI64` (low 32 bits then high 32 bits).
    #[inline]
    fn hash_i64(h: u32, i: i64) -> u32 {
        let u = i as u64;
        let h = Self::hash_append(h, (u & 0xFFFF_FFFF) as u32);
        Self::hash_append(h, ((u >> 32) & 0xFFFF_FFFF) as u32)
    }

    /// `sessionHashAppendBlob`.
    #[inline]
    fn hash_blob(mut h: u32, bytes: &[u8]) -> u32 {
        for &b in bytes {
            h = Self::hash_append(h, u32::from(b));
        }
        h
    }

    /// The raw hash of a primary-key tuple (`sessionPreupdateHash`); a rowid
    /// key hashes as the bare integer.
    fn hash_pk(&self, pk: &[Value]) -> u32 {
        if self.rowid
            && let [Value::Integer(i)] = pk
        {
            return Self::hash_i64(0, *i);
        }
        let mut h = 0u32;
        for v in pk {
            h = hash_pk_value(h, v);
        }
        h
    }

    fn bucket(&self, pk: &[Value]) -> usize {
        (self.hash_pk(pk) % self.buckets.len() as u32) as usize
    }

    /// `sessionGrowHash`: allocate 256 buckets on the first entry, then
    /// double when the load reaches ½, rehashing (prepend, reversing
    /// collision order).
    fn maybe_grow(&mut self) {
        let n = self.buckets.len();
        if n == 0 || self.nentry >= n / 2 {
            let new_n = if n == 0 { 256 } else { n * 2 };
            let mut new_buckets: Vec<Vec<Change>> = (0..new_n).map(|_| Vec::new()).collect();
            for bucket in core::mem::take(&mut self.buckets) {
                for change in bucket {
                    let idx = (self.hash_pk(&change.pk) % new_n as u32) as usize;
                    new_buckets[idx].insert(0, change);
                }
            }
            self.buckets = new_buckets;
        }
    }

    fn is_empty(&self) -> bool {
        self.nentry == 0
    }

    /// The positions of the key columns.
    fn pk_positions(&self) -> impl Iterator<Item = usize> + '_ {
        self.pk_flags
            .iter()
            .enumerate()
            .filter(|(_, f)| **f != 0)
            .map(|(i, _)| i)
    }
}

/// Compare two primary-key tuples for the session's row-identity test:
/// same storage class and content (reals by bit pattern), as SQLite's
/// `sessionPreupdateEqual` compares the serialized key.
fn pk_eq(a: &[Value], b: &[Value]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).all(|(x, y)| match (x, y) {
        (Value::Null, Value::Null) => true,
        (Value::Integer(i), Value::Integer(j)) => i == j,
        (Value::Real(i), Value::Real(j)) => i == j,
        (Value::Text(i), Value::Text(j)) => i == j,
        (Value::Blob(i), Value::Blob(j)) => i == j,
        _ => false,
    })
}

/// A table filter (`sqlite3session_table_filter`'s `xFilter`).
type TableFilter = alloc::boxed::Box<dyn FnMut(&str) -> bool>;

/// The recorder state of one session (`sqlite3_session`). Shared between
/// the [`Session`] handles and, weakly, the connection, whose write path
/// feeds it.
#[derive(Default)]
pub(crate) struct SessionState {
    /// `zDb`: the database the session records (`main`, `temp` or an
    /// attached schema name; matched case-insensitively).
    db: String,
    /// `bEnable` (on when created).
    enabled: bool,
    /// `bAutoAttach`: tables are attached as they are first written.
    auto_attach: bool,
    /// `xTableFilter`.
    filter: Option<TableFilter>,
    /// `bIndirect`.
    indirect_mode: bool,
    /// `bEnableSize` (`SQLITE_SESSION_OBJCONFIG_SIZE`).
    enable_size: bool,
    /// `bImplicitPK` (`SQLITE_SESSION_OBJCONFIG_ROWID`).
    implicit_pk: bool,
    /// `nMaxChangesetSize`.
    max_changeset_size: i64,
    /// `pTable`: the attached tables, in attach order (the changeset's
    /// table order).
    tables: Vec<TableChanges>,
}

impl core::fmt::Debug for SessionState {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SessionState")
            .field("enabled", &self.enabled)
            .field("tables", &self.tables)
            .finish_non_exhaustive()
    }
}

impl SessionState {
    #[cfg(test)]
    pub(crate) fn new() -> SessionState {
        SessionState::new_db("main")
    }

    /// A session on database `db` (`sqlite3session_create(db, zDb, …)`).
    pub(crate) fn new_db(db: &str) -> SessionState {
        SessionState {
            db: String::from(db),
            enabled: true,
            ..SessionState::default()
        }
    }

    /// `zDb`: the database the session records.
    pub(crate) fn db(&self) -> &str {
        &self.db
    }

    /// Whether the session records anything now.
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// `sqlite3session_attach(p, zName)`: append the table unless already
    /// attached (names match case-insensitively).
    fn attach(&mut self, name: &str) -> usize {
        match self
            .tables
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(name))
        {
            Some(i) => i,
            None => {
                self.tables.push(TableChanges::new(String::from(name)));
                self.tables.len() - 1
            }
        }
    }

    /// `sessionFindTable`: the attached table `name`, attaching it first if
    /// tables are auto-attached and the filter (if any) accepts it.
    pub(crate) fn find_table(&mut self, name: &str) -> Option<usize> {
        if let Some(i) = self
            .tables
            .iter()
            .position(|t| t.name.eq_ignore_ascii_case(name))
        {
            return Some(i);
        }
        if !self.auto_attach {
            return None;
        }
        if let Some(f) = self.filter.as_mut()
            && !f(name)
        {
            return None;
        }
        Some(self.attach(name))
    }

    /// Run `f` with `bAutoAttach` raised.
    pub(crate) fn with_auto_attach<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let saved = self.auto_attach;
        self.auto_attach = true;
        let r = f(self);
        self.auto_attach = saved;
        r
    }

    /// Whether table `ti` still needs its shape (`sessionInitTable`).
    pub(crate) fn needs_init(&self, ti: usize) -> bool {
        !self.tables[ti].init
    }

    /// `sessionInitTable`: set the table's shape from `layout`.
    pub(crate) fn init_table(&mut self, ti: usize, layout: &TableLayout) {
        let implicit = self.implicit_pk;
        let t = &mut self.tables[ti];
        if t.init {
            return;
        }
        t.init = true;
        match &layout.pk_flags {
            Some(flags) => {
                t.ncol = layout.ncol;
                t.pk_flags = flags.clone();
                t.has_pk = true;
            }
            None if implicit && layout.ncol > 0 => {
                t.ncol = layout.ncol + 1;
                t.pk_flags = alloc::vec![0; t.ncol];
                t.pk_flags[0] = 1;
                t.has_pk = true;
                t.rowid = true;
            }
            None => {
                t.ncol = layout.ncol;
                t.pk_flags = alloc::vec![0; t.ncol];
            }
        }
        if self.enable_size {
            let t = &self.tables[ti];
            self.max_changeset_size +=
                (1 + input::varint_len(t.ncol as u64) + t.ncol + t.name.len() + 1) as i64;
        }
    }

    /// `sessionPreupdateOneChange`: record one row operation on table `ti`.
    /// `key` is the rowid involved; `old`/`new` are the visible columns of
    /// the row before/after (as the operation has them); `depth` says the
    /// change was made by a trigger or foreign-key action.
    pub(crate) fn preupdate_one(
        &mut self,
        ti: usize,
        op: ChangeOp,
        key: i64,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
        depth: bool,
    ) {
        let indirect_mode = self.indirect_mode;
        let enable_size = self.enable_size;
        let t = &mut self.tables[ti];
        if !t.has_pk {
            return;
        }
        let (tncol, trowid) = (t.ncol, t.rowid);
        let full = |r: &[Value]| -> Vec<Value> {
            let mut v = Vec::with_capacity(tncol);
            if trowid {
                v.push(Value::Integer(key));
            }
            let want = tncol - usize::from(trowid);
            v.extend(r.iter().take(want).cloned());
            v.resize(tncol, Value::Null);
            v
        };
        let key_row = if op == ChangeOp::Insert { new } else { old };
        let Some(key_row) = key_row else { return };
        let key_row = full(key_row);
        let pk: Vec<Value> = t.pk_positions().map(|i| key_row[i].clone()).collect();
        if pk.iter().any(|v| matches!(v, Value::Null)) {
            return;
        }
        t.maybe_grow();
        let idx = t.bucket(&pk);
        let new_full = new.map(full);
        let pos = t.buckets[idx].iter().position(|c| pk_eq(&c.pk, &pk));
        let pos = match pos {
            Some(p) => {
                let c = &mut t.buckets[idx][p];
                if c.indirect && !depth && !indirect_mode {
                    c.indirect = false;
                }
                p
            }
            None => {
                t.nentry += 1;
                let (rec, nrecord) = if op == ChangeOp::Insert {
                    let mut n = 0;
                    let mut rec = alloc::vec![Value::Null; t.ncol];
                    for i in 0..t.ncol {
                        if t.pk_flags[i] != 0 {
                            rec[i] = key_row[i].clone();
                            n += serialized_len(Some(&rec[i]));
                        } else {
                            n += 1;
                        }
                    }
                    (rec, n)
                } else {
                    let rec = full(old.unwrap_or(&[]));
                    let n = rec.iter().map(|v| serialized_len(Some(v))).sum();
                    (rec, n)
                };
                t.buckets[idx].insert(
                    0,
                    Change {
                        op,
                        pk,
                        old: rec,
                        indirect: indirect_mode || depth,
                        nrecord,
                        max_size: 0,
                    },
                );
                0
            }
        };
        if enable_size {
            let rowid = t.rowid;
            let flags = t.pk_flags.clone();
            let c = &mut t.buckets[idx][pos];
            let incr = update_max_size(op, rowid, &flags, c, new_full.as_deref());
            self.max_changeset_size += incr;
        }
    }

    /// An estimate of the heap the session holds
    /// (`sqlite3session_memory_used` counts SQLite's allocations exactly).
    fn memory_used(&self) -> i64 {
        let mut n = core::mem::size_of::<SessionState>();
        for t in &self.tables {
            n += core::mem::size_of::<TableChanges>() + t.name.len() + 1 + t.ncol * 2;
            n += t.buckets.len() * core::mem::size_of::<usize>();
            for b in &t.buckets {
                for c in b {
                    n += core::mem::size_of::<Change>() + c.nrecord;
                }
            }
        }
        n as i64
    }

    /// `sessionDiff`'s recording of one row (`sessionPreupdateOneChange` with
    /// the diff hooks): visible columns of the `main` row and of the other
    /// database's row.
    pub(crate) fn diff_one(
        &mut self,
        ti: usize,
        op: ChangeOp,
        key: i64,
        old: Option<&[Value]>,
        new: Option<&[Value]>,
    ) {
        self.preupdate_one(ti, op, key, old, new, false);
    }

    /// The shape of table `ti`: (columns, PK flags, implicit rowid).
    pub(crate) fn table_shape(&self, ti: usize) -> (usize, &[u8], bool, bool) {
        let t = &self.tables[ti];
        (t.ncol, &t.pk_flags, t.rowid, t.has_pk)
    }

    /// Whether implicit-rowid keys are on.
    pub(crate) fn implicit_pk(&self) -> bool {
        self.implicit_pk
    }
}

/// `sessionUpdateMaxSize`: raise the change's `nMaxSize` for operation
/// `op` (with the row after it, `new`); returns the growth.
fn update_max_size(
    op: ChangeOp,
    rowid: bool,
    pk_flags: &[u8],
    c: &mut Change,
    new: Option<&[Value]>,
) -> i64 {
    let mut nnew: i64 = 2;
    if c.op == ChangeOp::Insert {
        if rowid {
            nnew += 9;
        }
        if op != ChangeOp::Delete {
            // SQLite asks the pre-update hook for the `_rowid_` column's
            // value (index -1), gets none, and counts the one-byte
            // undefined marker for it.
            for (i, v) in new.unwrap_or(&[]).iter().enumerate() {
                nnew += if rowid && i == 0 {
                    1
                } else {
                    serialized_len(Some(v)) as i64
                };
            }
        }
    } else if op == ChangeOp::Delete {
        nnew += c.nrecord as i64;
    } else {
        if rowid {
            nnew += 9 + 1;
        }
        let new = new.unwrap_or(&[]);
        for ii in usize::from(rowid)..c.old.len() {
            let o = &c.old[ii];
            let p = new.get(ii).unwrap_or(&Value::Null);
            let (changed, nold) = match o {
                Value::Null => (!matches!(p, Value::Null), 0),
                Value::Integer(i) => (!matches!(p, Value::Integer(j) if j == i), 8),
                Value::Real(r) => (!matches!(p, Value::Real(s) if s == r), 8),
                Value::Text(t) => (
                    !matches!(p, Value::Text(u) if u.as_bytes() == t.as_bytes()),
                    input::varint_len(t.byte_len() as u64) + t.byte_len(),
                ),
                Value::Blob(b) => (
                    !matches!(p, Value::Blob(u) if u == b),
                    input::varint_len(b.len() as u64) + b.len(),
                ),
            };
            let is_pk = pk_flags.get(ii).copied().unwrap_or(0) != 0;
            if changed && is_pk {
                nnew = c.nrecord as i64 + 2;
                break;
            }
            if changed {
                nnew += 1 + nold as i64 + serialized_len(Some(p)) as i64;
            } else if is_pk {
                nnew += 2 + nold as i64;
            } else {
                nnew += 2;
            }
        }
    }
    if nnew > c.max_size {
        let incr = nnew - c.max_size;
        c.max_size = nnew;
        incr
    } else {
        0
    }
}

/// The sessions of a connection: weak handles to their recorders, so a
/// session stops recording once every [`Session`] for it is dropped
/// (`sqlite3session_delete`).
#[derive(Default, Debug)]
pub(crate) struct SessionHub {
    list: Vec<alloc::rc::Weak<RefCell<SessionState>>>,
}

impl SessionHub {
    /// Whether any session is alive (`db->xPreUpdateCallback != 0`).
    pub(crate) fn is_some(&self) -> bool {
        self.list.iter().any(|w| w.strong_count() > 0)
    }

    pub(crate) fn add(&mut self, s: &Rc<RefCell<SessionState>>) {
        self.list.retain(|w| w.strong_count() > 0);
        self.list.push(Rc::downgrade(s));
    }

    /// The live sessions, newest first (SQLite's list order).
    pub(crate) fn live(&self) -> Vec<Rc<RefCell<SessionState>>> {
        self.list.iter().rev().filter_map(|w| w.upgrade()).collect()
    }
}

/// A change-tracking session over a [`Connection`](crate::Connection)
/// (`sqlite3_session`).
///
/// Create one with [`Connection::create_session`](crate::Connection::create_session),
/// attach tables with [`attach`](Self::attach) (all of them) or
/// [`attach_table`](Self::attach_table), run some DML on the connection,
/// then call
/// [`Connection::session_changeset`](crate::Connection::session_changeset)
/// for the serialized changeset. Several sessions may record on one
/// connection at once; a session records until every handle to it is
/// dropped. See the [module documentation](self) for the model.
#[derive(Clone)]
pub struct Session {
    pub(crate) state: Rc<RefCell<SessionState>>,
}

impl core::fmt::Debug for Session {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Session {
    pub(crate) fn new(state: Rc<RefCell<SessionState>>) -> Session {
        Session { state }
    }

    /// Attach every table of the database, each as it is first written.
    /// Mirrors `sqlite3session_attach(p, NULL)`.
    pub fn attach(&self) {
        self.state.borrow_mut().auto_attach = true;
    }

    /// Attach the table `table` (`sqlite3session_attach(p, "table")`): its
    /// changes are recorded from now on. Tables appear in the changeset in
    /// the order they were attached (tables attached by [`attach`](Self::attach)
    /// as they are first written, after those). A table may be attached
    /// before it exists. Names match case-insensitively; attaching a table
    /// twice does nothing.
    pub fn attach_table(&self, table: &str) {
        self.state.borrow_mut().attach(table);
    }

    /// Install a table filter (`sqlite3session_table_filter`): from now on
    /// every table is attached as it is first written (as with
    /// [`attach`](Self::attach)) if `filter` returns `true` for its name.
    ///
    /// The filter runs inside the connection's write path; it must not use
    /// this session.
    pub fn table_filter(&self, filter: impl FnMut(&str) -> bool + 'static) {
        let mut s = self.state.borrow_mut();
        s.auto_attach = true;
        s.filter = Some(alloc::boxed::Box::new(filter));
    }

    /// Enable or disable recording (`sqlite3session_enable`): `enable > 0`
    /// enables, `0` disables, a negative value only queries. Returns whether
    /// the session is enabled. Changes made while it is disabled are not
    /// recorded (but a row changed both before and after still has its
    /// final value read when the changeset is made).
    pub fn enable(&self, enable: i32) -> bool {
        let mut s = self.state.borrow_mut();
        if enable >= 0 {
            s.enabled = enable != 0;
        }
        s.enabled
    }

    /// Set or clear the session's *indirect* mode. While set, every change the
    /// session records is flagged indirect (the changeset record's indirect
    /// byte), regardless of whether it was made directly or by a trigger/foreign
    /// key. Mirrors `sqlite3session_indirect(p, 1|0)`. Returns the mode in
    /// effect after the call.
    ///
    /// (Changes made by a trigger or foreign-key action are flagged indirect
    /// automatically, independent of this mode.)
    pub fn set_indirect(&self, indirect: bool) -> bool {
        let mut s = self.state.borrow_mut();
        s.indirect_mode = indirect;
        s.indirect_mode
    }

    /// Whether the session's indirect mode is on (`sqlite3session_indirect(p, -1)`).
    pub fn is_indirect(&self) -> bool {
        self.state.borrow().indirect_mode
    }

    /// Returns `true` if no changes have been recorded (so the changeset would
    /// be an empty blob). Mirrors `sqlite3session_isempty`.
    pub fn is_empty(&self) -> bool {
        self.state
            .borrow()
            .tables
            .iter()
            .all(TableChanges::is_empty)
    }

    /// `sqlite3session_object_config(SQLITE_SESSION_OBJCONFIG_SIZE)`: with
    /// `enable >= 0`, turn the [`changeset_size`](Self::changeset_size)
    /// accounting on (non-zero) or off; a negative value only queries.
    /// Returns the setting.
    ///
    /// # Errors
    /// `SQLITE_MISUSE` once a table is attached.
    pub fn config_size(&self, enable: i32) -> Result<bool> {
        let mut s = self.state.borrow_mut();
        if enable >= 0 {
            if !s.tables.is_empty() {
                return Err(iter::misuse());
            }
            s.enable_size = enable != 0;
        }
        Ok(s.enable_size)
    }

    /// `sqlite3session_object_config(SQLITE_SESSION_OBJCONFIG_ROWID)`: with
    /// `enable > 0`, record tables without a declared primary key too, keyed
    /// by rowid (an extra leading `_rowid_` column in the changeset), as
    /// `0` turns it off; a negative value only queries. Returns the setting.
    ///
    /// # Errors
    /// `SQLITE_MISUSE` once a table is attached.
    pub fn config_rowid(&self, enable: i32) -> Result<bool> {
        let mut s = self.state.borrow_mut();
        if enable >= 0 {
            if !s.tables.is_empty() {
                return Err(iter::misuse());
            }
            s.implicit_pk = enable != 0;
        }
        Ok(s.implicit_pk)
    }

    /// An upper bound on the size of the changeset the session would make
    /// now (`sqlite3session_changeset_size`); 0 unless
    /// [`config_size`](Self::config_size) turned the accounting on before
    /// any table was attached. Byte-for-byte SQLite's figure.
    pub fn changeset_size(&self) -> i64 {
        self.state.borrow().max_changeset_size
    }

    /// The memory the session uses (`sqlite3session_memory_used`): an
    /// estimate of what it holds — SQLite reports its exact allocations.
    pub fn memory_used(&self) -> i64 {
        self.state.borrow().memory_used()
    }
}

// ---------------------------------------------------------------------------
// Streaming (the `*_strm` interfaces). Output goes through a callback in
// chunks, at the same record boundaries SQLite flushes at; input is pulled
// through a callback that fills a buffer.
// ---------------------------------------------------------------------------

/// `SESSIONS_STRM_CHUNK_SIZE`: the default streaming chunk size.
pub const STRM_CHUNK_SIZE: usize = 1024;

/// `sessions_strm_chunk_size`, process-wide like SQLite's.
static STRM_SIZE: core::sync::atomic::AtomicUsize =
    core::sync::atomic::AtomicUsize::new(STRM_CHUNK_SIZE);

/// The streaming chunk size in force.
pub(crate) fn strm_chunk_size() -> usize {
    STRM_SIZE.load(core::sync::atomic::Ordering::Relaxed)
}

/// `sqlite3session_config(SQLITE_SESSION_CONFIG_STRMSIZE, &n)`: set the
/// chunk size of the streaming interfaces when `n > 0`, and return the size
/// in force. The setting is process-wide, as in SQLite: an output callback
/// receives the buffered output once it holds (at least, or more than,
/// depending on the interface — as in SQLite) this many bytes at a record
/// boundary, and an input callback is asked for this many bytes at a time.
pub fn config_strm_size(n: i32) -> i32 {
    if n > 0 {
        STRM_SIZE.store(n as usize, core::sync::atomic::Ordering::Relaxed);
    }
    i32::try_from(strm_chunk_size()).unwrap_or(i32::MAX)
}

/// An output buffer that, when streaming, hands its contents to the
/// caller's `xOutput` callback at the points the algorithm chooses, and
/// whatever is left at [`finish`](Self::finish).
pub(crate) struct StrmOut<'a> {
    pub(crate) buf: Vec<u8>,
    pub(crate) sink: Option<OutputFn<'a>>,
}

/// An `xOutput` callback.
pub(crate) type OutputFn<'a> = &'a mut dyn FnMut(&[u8]) -> Result<()>;

impl<'a> StrmOut<'a> {
    /// A non-streaming output: everything accumulates in the buffer.
    pub(crate) fn buffer() -> StrmOut<'a> {
        StrmOut {
            buf: Vec::new(),
            sink: None,
        }
    }

    /// A streaming output through `sink`.
    pub(crate) fn stream(sink: OutputFn<'a>) -> StrmOut<'a> {
        StrmOut {
            buf: Vec::new(),
            sink: Some(sink),
        }
    }

    /// Flush the buffer when streaming and `full` (the interface's own
    /// chunk-size test on [`buf`](Self::buf)) holds.
    pub(crate) fn flush_if(&mut self, full: bool) -> Result<()> {
        if full && let Some(sink) = self.sink.as_mut() {
            sink(&self.buf)?;
            self.buf.clear();
        }
        Ok(())
    }

    /// End the output: a streaming one passes on what is left (if
    /// anything) and returns an empty buffer; otherwise the whole output.
    pub(crate) fn finish(&mut self) -> Result<Vec<u8>> {
        match self.sink.as_mut() {
            Some(sink) => {
                if !self.buf.is_empty() {
                    sink(&self.buf)?;
                }
                self.buf.clear();
                Ok(Vec::new())
            }
            None => Ok(core::mem::take(&mut self.buf)),
        }
    }
}

/// Append a SQLite varint (1..=9 bytes) encoding of `v` (a non-negative value)
/// to `out`. Matches SQLite's `putVarint32`/`sqlite3PutVarint` for values that
/// fit in the changeset's field-length usage.
pub(crate) fn append_varint(out: &mut Vec<u8>, v: u64) {
    if v <= 0x7f {
        out.push(v as u8);
        return;
    }
    // General SQLite varint: up to 9 bytes, big-endian 7-bit groups, high bit
    // set on all but the last; a full 9th byte carries 8 bits.
    let mut buf = [0u8; 10];
    let mut n = 0;
    let mut val = v;
    if val & 0xff00_0000_0000_0000 != 0 {
        buf[9] = (val & 0xff) as u8;
        val >>= 8;
        for i in (0..9).rev() {
            buf[i] = ((val & 0x7f) as u8) | 0x80;
            val >>= 7;
        }
        out.extend_from_slice(&buf[..10]);
        return;
    }
    while val != 0 {
        buf[n] = (val & 0x7f) as u8;
        val >>= 7;
        n += 1;
    }
    for i in (0..n).rev() {
        let mut byte = buf[i];
        if i != 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

/// Append one value in the changeset's per-field encoding (type byte then
/// payload). `NULL`/int/float/text/blob only. Mirrors `sessionAppendCol`.
pub(crate) fn append_value(out: &mut Vec<u8>, v: &Value) {
    match v {
        Value::Null => out.push(T_NULL),
        Value::Integer(i) => {
            out.push(T_INT);
            out.extend_from_slice(&i.to_be_bytes());
        }
        Value::Real(r) => {
            out.push(T_FLOAT);
            // SQLite stores the raw IEEE-754 bits, big-endian.
            out.extend_from_slice(&r.to_bits().to_be_bytes());
        }
        Value::Text(s) => {
            out.push(T_TEXT);
            append_varint(out, s.byte_len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
        Value::Blob(b) => {
            out.push(T_BLOB);
            append_varint(out, b.len() as u64);
            out.extend_from_slice(b);
        }
    }
}

/// Serialize the recorded changes into a changeset blob, given a callback that
/// reads the *current* values of a row by its primary-key column values from
/// table `name` (returning `None` if the row no longer exists). This is called
/// by [`crate::Connection::session_changeset`], which supplies the live read.
#[cfg(test)]
pub(crate) fn serialize(
    state: &SessionState,
    read_row: impl FnMut(&str, bool, &[Value]) -> Option<Vec<Value>>,
) -> Vec<u8> {
    serialize_impl(state, false, read_row, &mut StrmOut::buffer()).unwrap_or_default()
}

/// Serialize the recorded changes into a **patchset** blob (mirrors
/// `sqlite3session_patchset`). A patchset is the changeset format with three
/// differences: the table-header op byte is `'P'` (not `'T'`); a `DELETE`
/// record carries **only** the primary-key columns (each PK field verbatim,
/// non-PK columns omitted entirely — not even a `0x00` placeholder); and an
/// `UPDATE` record carries a **single** record (no `old.*` half) holding the PK
/// columns plus the changed non-PK columns, with unchanged non-PK columns as the
/// `0x00` omitted marker. `INSERT` records are byte-identical to a changeset's.
#[cfg(test)]
pub(crate) fn serialize_patchset(
    state: &SessionState,
    read_row: impl FnMut(&str, bool, &[Value]) -> Option<Vec<Value>>,
) -> Vec<u8> {
    serialize_impl(state, true, read_row, &mut StrmOut::buffer()).unwrap_or_default()
}

/// Shared body of [`serialize`] and [`serialize_patchset`] and of their
/// streaming forms (`sessionGenerateChangeset`): `patchset` selects the
/// changeset (`false`) or patchset (`true`) record layout. A streaming `strm`
/// hands its buffer to the output callback after each change that leaves it
/// holding more than the chunk size.
pub(crate) fn serialize_impl(
    state: &SessionState,
    patchset: bool,
    mut read_row: impl FnMut(&str, bool, &[Value]) -> Option<Vec<Value>>,
    strm: &mut StrmOut<'_>,
) -> Result<Vec<u8>> {
    let chunk = strm_chunk_size();
    let out = &mut strm.buf;
    for tbl in &state.tables {
        if tbl.is_empty() {
            continue;
        }
        // Table header: 'T' (changeset) / 'P' (patchset), ncol (varint),
        // pk-flag bytes, NUL-terminated name.
        let hdr_start = out.len();
        out.push(if patchset { b'P' } else { b'T' });
        append_varint(out, tbl.ncol as u64);
        // The PK-flag bytes are SQLite's `abPK` verbatim: 0 for a non-PK column,
        // else the column's 1-based position within the primary key.
        out.extend_from_slice(&tbl.pk_flags);
        out.extend_from_slice(tbl.name.as_bytes());
        out.push(0);
        // `nNoop`: the buffer size just past the header, until a flush.
        let mut n_noop = Some(out.len());

        let mut wrote_any = false;
        for bucket in &tbl.buckets {
            for change in bucket {
                // SQLite reads the row's *current* value at changeset time and
                // decides the emitted op from (recorded op, is-row-present):
                //   present:  INSERT → INSERT; UPDATE/DELETE → UPDATE
                //   absent:   INSERT → nothing; UPDATE/DELETE → DELETE
                // This is what makes DELETE-then-INSERT of the same row emit an
                // UPDATE, and INSERT-then-DELETE emit nothing.
                let current = read_row(&tbl.name, tbl.rowid, &change.pk);
                match (change.op, current) {
                    (ChangeOp::Insert, Some(row)) => {
                        out.push(OP_INSERT);
                        out.push(u8::from(change.indirect));
                        for v in &row {
                            append_value(out, v);
                        }
                        wrote_any = true;
                    }
                    (ChangeOp::Insert, None) => {
                        // INSERT then DELETE → nothing.
                    }
                    (ChangeOp::Update | ChangeOp::Delete, Some(row)) => {
                        if append_update(
                            out,
                            &change.old,
                            &row,
                            &tbl.pk_flags,
                            patchset,
                            change.indirect,
                        ) {
                            wrote_any = true;
                        }
                    }
                    (ChangeOp::Update | ChangeOp::Delete, None) => {
                        append_delete(out, &change.old, &tbl.pk_flags, patchset, change.indirect);
                        wrote_any = true;
                    }
                }
                if let Some(sink) = strm.sink.as_mut()
                    && n_noop.is_none_or(|n| out.len() > n)
                    && out.len() > chunk
                {
                    sink(out)?;
                    out.clear();
                    n_noop = None;
                }
            }
        }

        if !wrote_any {
            // A table whose changes all coalesced away contributes nothing —
            // drop the header we optimistically wrote.
            out.truncate(hdr_start);
        }
    }
    strm.finish()
}

/// Append a DELETE change. For a changeset (`patchset == false`): op byte,
/// indirect byte, then the full old record. For a patchset (`patchset == true`):
/// op byte, indirect byte, then **only** the primary-key columns (each PK field
/// verbatim, in column order); non-PK columns are omitted entirely (no `0x00`
/// placeholder). Mirrors `sessionAppendDelete`.
fn append_delete(
    out: &mut Vec<u8>,
    old: &[Value],
    pk_flags: &[u8],
    patchset: bool,
    indirect: bool,
) {
    out.push(OP_DELETE);
    out.push(u8::from(indirect));
    for (i, v) in old.iter().enumerate() {
        let is_pk = pk_flags.get(i).copied().unwrap_or(0) != 0;
        if patchset {
            // Patchset: emit only PK columns; skip non-PK columns entirely.
            if is_pk {
                append_value(out, v);
            }
        } else {
            append_value(out, v);
        }
    }
}

/// Append an UPDATE change. For a changeset (`patchset == false`): op byte,
/// indirect byte, old record (PK columns and changed columns present, unchanged
/// non-PK columns as `OMIT`), then new record (changed columns present,
/// unchanged as `OMIT`). For a patchset (`patchset == true`): op byte, indirect
/// byte, then a **single** record (no old.* half) with PK columns and changed
/// non-PK columns present, unchanged non-PK columns as `OMIT`. Returns `false`
/// (writing nothing) if no non-PK column changed — matching SQLite, which
/// rewinds the buffer for a no-op update.
fn append_update(
    out: &mut Vec<u8>,
    old: &[Value],
    new: &[Value],
    pk_flags: &[u8],
    patchset: bool,
    indirect: bool,
) -> bool {
    let start = out.len();
    out.push(OP_UPDATE);
    out.push(u8::from(indirect));

    let ncol = old.len().min(new.len());
    let mut new_rec = Vec::new();
    let mut changed_any = false;
    for i in 0..ncol {
        let is_pk = pk_flags.get(i).copied().unwrap_or(0) != 0;
        let changed = old[i] != new[i];
        if changed {
            changed_any = true;
        }
        // old.* record: only emitted for a changeset. Present if changed or PK,
        // else OMIT. A patchset omits the old.* record entirely.
        if !patchset {
            if changed || is_pk {
                append_value(out, &old[i]);
            } else {
                out.push(T_OMIT);
            }
        }
        // new.* record (the only record for a patchset): present if changed, or
        // (patchset only) if it is a PK column; else OMIT.
        if changed || (patchset && is_pk) {
            append_value(&mut new_rec, &new[i]);
        } else {
            new_rec.push(T_OMIT);
        }
    }

    if !changed_any {
        out.truncate(start);
        return false;
    }
    out.extend_from_slice(&new_rec);
    true
}

/// The kind of conflict encountered while applying a changeset or patchset,
/// passed to the conflict handler of
/// [`Connection::changeset_apply_with`](crate::Connection::changeset_apply_with).
/// Mirrors SQLite's `SQLITE_CHANGESET_*` `eConflict` codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConflictType {
    /// A `DELETE`/`UPDATE` found a row with the required primary key, but its
    /// non-primary-key values differ from the `old.*` values in the change
    /// (`SQLITE_CHANGESET_DATA`). May be resolved with `Omit`, `Replace`, or
    /// `Abort`.
    Data,
    /// A `DELETE`/`UPDATE` found no row with the required primary key
    /// (`SQLITE_CHANGESET_NOTFOUND`). May be resolved with `Omit` or `Abort`
    /// (a `Replace` is treated as `Abort`, matching SQLite's misuse handling).
    NotFound,
    /// An `INSERT` could not proceed because a row with the same primary key
    /// already exists (`SQLITE_CHANGESET_CONFLICT`). May be resolved with
    /// `Omit`, `Replace` (delete the existing row, then insert), or `Abort`.
    Conflict,
    /// A change violated another constraint — a secondary `UNIQUE` index,
    /// `NOT NULL`, or `CHECK` (`SQLITE_CHANGESET_CONSTRAINT`). May be resolved
    /// with `Omit` or `Abort` (a `Replace` is treated as `Abort`).
    Constraint,
    /// Once every change is applied, foreign-key constraints are left
    /// violated (`SQLITE_CHANGESET_FOREIGN_KEY`): `Omit` commits anyway, any
    /// other answer rolls the apply back. The handler's iterator reports
    /// the violations through
    /// [`ChangesetIter::fk_conflicts`] and holds no change.
    ForeignKey,
}

impl ConflictType {
    /// The C API constant: `SQLITE_CHANGESET_DATA` (1), `_NOTFOUND` (2),
    /// `_CONFLICT` (3), `_CONSTRAINT` (4) or `_FOREIGN_KEY` (5).
    pub fn code(self) -> i32 {
        match self {
            ConflictType::Data => 1,
            ConflictType::NotFound => 2,
            ConflictType::Conflict => 3,
            ConflictType::Constraint => 4,
            ConflictType::ForeignKey => 5,
        }
    }
}

/// How to resolve a changeset-apply conflict, returned by the conflict handler
/// of [`Connection::changeset_apply_with`](crate::Connection::changeset_apply_with).
/// Mirrors SQLite's `SQLITE_CHANGESET_OMIT`/`_REPLACE`/`_ABORT` return codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAction {
    /// Skip the conflicting change and continue applying the rest.
    Omit,
    /// Force the change through: for [`ConflictType::Conflict`] delete the
    /// existing row and insert; for [`ConflictType::Data`] apply the
    /// `UPDATE`/`DELETE` matched by primary key alone. Only valid for `Data`
    /// and `Conflict`; for `NotFound`/`Constraint` it is treated as `Abort`.
    Replace,
    /// Abort the whole apply: every change made so far is rolled back and
    /// [`changeset_apply_with`](crate::Connection::changeset_apply_with) returns
    /// an error.
    Abort,
}

impl ConflictAction {
    /// The C API constant: `SQLITE_CHANGESET_OMIT` (0), `_REPLACE` (1) or
    /// `_ABORT` (2).
    pub fn code(self) -> i32 {
        match self {
            ConflictAction::Omit => 0,
            ConflictAction::Replace => 1,
            ConflictAction::Abort => 2,
        }
    }
}

/// `SQLITE_CHANGESETAPPLY_NOSAVEPOINT`: apply without the enclosing
/// savepoint (an error then leaves the changes made so far in place).
pub const CHANGESETAPPLY_NOSAVEPOINT: i32 = 0x0001;
/// `SQLITE_CHANGESETAPPLY_INVERT`: apply the inverse of the changeset.
pub const CHANGESETAPPLY_INVERT: i32 = 0x0002;
/// `SQLITE_CHANGESETAPPLY_IGNORENOOP`: skip a conflict that would leave
/// the row as the change wants it (and a DELETE of a missing row).
pub const CHANGESETAPPLY_IGNORENOOP: i32 = 0x0004;
/// `SQLITE_CHANGESETAPPLY_FKNOACTION`: foreign-key actions (CASCADE, SET
/// NULL, SET DEFAULT, RESTRICT) behave as NO ACTION while the changeset is
/// applied, so a child row orphaned by the changes stays and counts as a
/// violation (the `FOREIGN_KEY` conflict).
pub const CHANGESETAPPLY_FKNOACTION: i32 = 0x0008;
/// `SQLITE_CHANGESETAPPLY_NOUPDATELOOP`: do not retry UPDATEs that hit a
/// UNIQUE constraint by moving rows through random values.
pub const CHANGESETAPPLY_NOUPDATELOOP: i32 = 0x0010;

pub(crate) use iter::Step;

/// `SQLITE_CORRUPT` for changeset input.
pub(crate) fn corrupt_err() -> crate::error::Error {
    iter::corrupt()
}

/// `SQLITE_MISUSE`.
pub(crate) fn misuse_err() -> crate::error::Error {
    iter::misuse()
}

/// Byte-transform entry points for changesets: [`Changeset::invert`] and
/// [`Changeset::concat`], mirroring SQLite's `sqlite3changeset_invert` and
/// `sqlite3changeset_concat`. This is a zero-sized namespace type — the
/// transforms need no database state.
#[derive(Debug, Clone, Copy)]
pub struct Changeset;

impl Changeset {
    /// Return the inverse of `changeset`: applying the inverse undoes applying
    /// the original. Mirrors `sqlite3changeset_invert` — `INSERT`↔`DELETE`, and
    /// an `UPDATE`'s old and new values are swapped (primary-key columns
    /// unchanged); table headers pass through.
    ///
    /// # Errors
    /// [`crate::error::Error::Corrupt`] if `changeset` is malformed.
    pub fn invert(changeset: &[u8]) -> Result<Vec<u8>> {
        invert::invert_input(&mut input::Input::blob(changeset), &mut StrmOut::buffer())
    }

    /// Concatenate two changesets into one whose effect equals applying `a`
    /// then `b`. Mirrors `sqlite3changeset_concat`: per-table, per-row changes
    /// are coalesced exactly as an in-memory change-group would.
    ///
    /// # Errors
    /// [`crate::error::Error::Corrupt`] if either input is malformed, or an
    /// error when they disagree on a table's shape or mix a changeset and a
    /// patchset.
    pub fn concat(a: &[u8], b: &[u8]) -> Result<Vec<u8>> {
        let mut g = Changegroup::new();
        g.add(a)?;
        g.add(b)?;
        g.output()
    }

    /// [`invert`](Self::invert) streaming (`sqlite3changeset_invert_strm`):
    /// the changeset is read through `input`, which fills the slice it is
    /// given (of the [streaming chunk size](config_strm_size)) with up to that
    /// many bytes and returns the count — 0 at the end — as the inversion
    /// needs it, and the inverse is passed to `output` in pieces, each time a
    /// change leaves at least the chunk size buffered, then the rest. The
    /// pieces put together equal [`invert`](Self::invert)'s result.
    ///
    /// # Errors
    /// As [`invert`](Self::invert), and any error a callback returns.
    pub fn invert_strm(
        input: impl FnMut(&mut [u8]) -> Result<usize>,
        mut output: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut input = input::Input::stream(alloc::boxed::Box::new(input));
        invert::invert_input(&mut input, &mut StrmOut::stream(&mut output)).map(drop)
    }

    /// [`concat`](Self::concat) streaming (`sqlite3changeset_concat_strm`):
    /// both changesets are read through their input callbacks and the result
    /// is passed to `output` in pieces, as
    /// [`Changegroup::output_strm`] does.
    ///
    /// # Errors
    /// As [`concat`](Self::concat), and any error a callback returns.
    pub fn concat_strm(
        input_a: impl FnMut(&mut [u8]) -> Result<usize>,
        input_b: impl FnMut(&mut [u8]) -> Result<usize>,
        output: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut g = Changegroup::new();
        g.add_strm(input_a)?;
        g.add_strm(input_b)?;
        g.output_strm(output)
    }
}

/// Compile-time check on the public [`Session`] type's auto-traits.
///
/// [`Session`] shares its recorder with the connection through `Rc<RefCell<…>>`,
/// so it is intentionally **not** `Send`/`Sync` (a session is bound to the
/// single-threaded connection it was created on, mirroring SQLite's session
/// objects). It must remain `Clone` (cheap handle) but must not expose any
/// broader thread-safety guarantee it cannot honor.
const _: () = {
    fn assert_clone<T: Clone>() {}
    fn checks() {
        assert_clone::<Session>();
    }
    let _ = checks;
};

/// Compile-time check on the public [`Changeset`] namespace type's auto-traits.
///
/// Unlike [`Session`], [`Changeset`] is a stateless zero-sized handle over pure
/// byte transforms, so it is `Send`/`Sync`/`Copy` — these assertions pin that
/// down so a future field addition cannot silently take those away.
const _: () = {
    fn assert_send<T: Send>() {}
    fn assert_sync<T: Sync>() {}
    fn assert_copy<T: Copy>() {}
    fn checks() {
        assert_send::<Changeset>();
        assert_sync::<Changeset>();
        assert_copy::<Changeset>();
    }
    let _ = checks;
};

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        let mut s = String::new();
        for byte in b {
            s.push_str(&alloc::format!("{byte:02x}"));
        }
        s
    }

    /// A single INSERT of (1, 2) into `t(a INTEGER PRIMARY KEY, b)` must equal
    /// SQLite's reference changeset.
    #[test]
    fn insert_matches_oracle() {
        let mut st = SessionState::new();
        st.auto_attach = true;
        let ti = st.find_table("t").unwrap();
        st.init_table(
            ti,
            &TableLayout {
                ncol: 2,
                pk_flags: Some(alloc::vec![1, 0]),
            },
        );
        let row = alloc::vec![Value::Integer(1), Value::Null];
        let (old, new) = if ChangeOp::Insert == ChangeOp::Insert {
            (None, Some(&row[..]))
        } else {
            (Some(&row[..]), None)
        };
        st.preupdate_one(ti, ChangeOp::Insert, 0, old, new, false);
        let out = serialize(&st, |_, _, pk| {
            assert_eq!(pk, [Value::Integer(1)]);
            Some(alloc::vec![Value::Integer(1), Value::Integer(2)])
        });
        assert_eq!(
            hex(&out),
            "5402010074001200010000000000000001010000000000000002"
        );
    }

    /// A composite-PK INSERT of (1, 2, 3) into `t(a,b,c, PRIMARY KEY(a,b))`.
    #[test]
    fn composite_insert_matches_oracle() {
        let mut st = SessionState::new();
        st.auto_attach = true;
        let ti = st.find_table("t").unwrap();
        st.init_table(
            ti,
            &TableLayout {
                ncol: 3,
                pk_flags: Some(alloc::vec![1, 2, 0]),
            },
        );
        let row = alloc::vec![Value::Integer(1), Value::Integer(2), Value::Null];
        let (old, new) = if ChangeOp::Insert == ChangeOp::Insert {
            (None, Some(&row[..]))
        } else {
            (Some(&row[..]), None)
        };
        st.preupdate_one(ti, ChangeOp::Insert, 0, old, new, false);
        let out = serialize(&st, |_, _, pk| {
            assert_eq!(pk, [Value::Integer(1), Value::Integer(2)]);
            Some(alloc::vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(3)
            ])
        });
        assert_eq!(
            hex(&out),
            "540301020074001200010000000000000001\
             010000000000000002010000000000000003"
        );
    }

    // --- patchset (byte-verified against the SQLite 3.50.4 oracle) ---------

    /// A patchset INSERT is byte-identical to a changeset INSERT except the
    /// table-header op byte is `'P'` (0x50) instead of `'T'` (0x54).
    #[test]
    fn patchset_insert_matches_oracle() {
        let mut st = SessionState::new();
        st.auto_attach = true;
        let ti = st.find_table("t").unwrap();
        st.init_table(
            ti,
            &TableLayout {
                ncol: 2,
                pk_flags: Some(alloc::vec![1, 0]),
            },
        );
        let row = alloc::vec![Value::Integer(1), Value::Null];
        let (old, new) = if ChangeOp::Insert == ChangeOp::Insert {
            (None, Some(&row[..]))
        } else {
            (Some(&row[..]), None)
        };
        st.preupdate_one(ti, ChangeOp::Insert, 0, old, new, false);
        let out = serialize_patchset(&st, |_, _, _| {
            Some(alloc::vec![Value::Integer(1), Value::Integer(2)])
        });
        assert_eq!(
            hex(&out),
            "5002010074001200010000000000000001010000000000000002"
        );
    }

    /// A patchset UPDATE (single-INTEGER-PK table `t(a pk, b, c)`, setting `b`)
    /// carries a single record: PK present, changed column present, unchanged
    /// column `0x00` — no `old.*` record.
    #[test]
    fn patchset_update_matches_oracle() {
        let mut st = SessionState::new();
        st.auto_attach = true;
        let ti = st.find_table("t").unwrap();
        st.init_table(
            ti,
            &TableLayout {
                ncol: 3,
                pk_flags: Some(alloc::vec![1, 0, 0]),
            },
        );
        let row = alloc::vec![Value::Integer(1), Value::Integer(2), Value::Integer(3)];
        let (old, new) = if ChangeOp::Update == ChangeOp::Insert {
            (None, Some(&row[..]))
        } else {
            (Some(&row[..]), None)
        };
        st.preupdate_one(ti, ChangeOp::Update, 0, old, new, false);
        let out = serialize_patchset(&st, |_, _, _| {
            Some(alloc::vec![
                Value::Integer(1),
                Value::Integer(20),
                Value::Integer(3)
            ])
        });
        assert_eq!(
            hex(&out),
            "50030100007400170001000000000000000101000000000000001400"
        );
    }

    /// A patchset DELETE carries only the primary-key columns (non-PK columns
    /// omitted entirely — no `0x00` placeholder).
    #[test]
    fn patchset_delete_matches_oracle() {
        let mut st = SessionState::new();
        st.auto_attach = true;
        let ti = st.find_table("t").unwrap();
        st.init_table(
            ti,
            &TableLayout {
                ncol: 3,
                pk_flags: Some(alloc::vec![1, 0, 0]),
            },
        );
        let row = alloc::vec![Value::Integer(1), Value::Integer(2), Value::Integer(3)];
        let (old, new) = if ChangeOp::Delete == ChangeOp::Insert {
            (None, Some(&row[..]))
        } else {
            (Some(&row[..]), None)
        };
        st.preupdate_one(ti, ChangeOp::Delete, 0, old, new, false);
        // The row is gone at patchset time → DELETE.
        let out = serialize_patchset(&st, |_, _, _| None);
        assert_eq!(hex(&out), "500301000074000900010000000000000001");
    }

    /// A composite-PK patchset DELETE keeps both PK columns, dropping the non-PK
    /// column.
    #[test]
    fn patchset_composite_delete_matches_oracle() {
        let mut st = SessionState::new();
        st.auto_attach = true;
        let ti = st.find_table("t").unwrap();
        st.init_table(
            ti,
            &TableLayout {
                ncol: 3,
                pk_flags: Some(alloc::vec![1, 2, 0]),
            },
        );
        let row = alloc::vec![Value::Integer(1), Value::Integer(2), Value::Integer(3)];
        let (old, new) = if ChangeOp::Delete == ChangeOp::Insert {
            (None, Some(&row[..]))
        } else {
            (Some(&row[..]), None)
        };
        st.preupdate_one(ti, ChangeOp::Delete, 0, old, new, false);
        let out = serialize_patchset(&st, |_, _, _| None);
        assert_eq!(
            hex(&out),
            "500301020074000900010000000000000001010000000000000002"
        );
    }

    /// A composite-PK patchset UPDATE (`t(a,b,c, PRIMARY KEY(a,b))`, setting
    /// `c`) keeps both PK columns plus the changed column in the single record.
    #[test]
    fn patchset_composite_update_matches_oracle() {
        let mut st = SessionState::new();
        st.auto_attach = true;
        let ti = st.find_table("t").unwrap();
        st.init_table(
            ti,
            &TableLayout {
                ncol: 3,
                pk_flags: Some(alloc::vec![1, 2, 0]),
            },
        );
        let row = alloc::vec![Value::Integer(1), Value::Integer(2), Value::Integer(3)];
        let (old, new) = if ChangeOp::Update == ChangeOp::Insert {
            (None, Some(&row[..]))
        } else {
            (Some(&row[..]), None)
        };
        st.preupdate_one(ti, ChangeOp::Update, 0, old, new, false);
        let out = serialize_patchset(&st, |_, _, _| {
            Some(alloc::vec![
                Value::Integer(1),
                Value::Integer(2),
                Value::Integer(30)
            ])
        });
        assert_eq!(
            hex(&out),
            "50030102007400170001000000000000000101000000000000000201000000000000001e"
        );
    }
}
