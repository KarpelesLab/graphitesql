//! `sqlite3_changegroup` and `sqlite3_rebaser`: the change-group hash
//! (`sessionChangesetToHash`, `sessionOneChangeToHash`,
//! `sessionChangeMerge`), its output, the `sqlite3changegroup_schema`,
//! `_add_change`, `_config` and `_change_*` interfaces, and rebasing
//! (`sessionRebase`). A port of SQLite's code, byte for byte.

// A port of C code that walks parallel arrays by index.
#![allow(clippy::needless_range_loop)]

use alloc::string::String;
use alloc::vec::Vec;

use super::input::{get_i64, serial_len, skip_record, varint_get};
use super::iter::{ChangesetIter, Step, misuse, range};
use super::{
    ChangeOp, OP_DELETE, OP_INSERT, OP_UPDATE, OutputFn, StrmOut, append_value, append_varint,
    strm_chunk_size,
};
use crate::error::{Error, Result};
use crate::value::Value;

/// `SQLITE_ERROR` from the session module.
pub(crate) fn sql_error() -> Error {
    Error::Error(String::from("SQL logic error"))
}

/// `SQLITE_SCHEMA` from the session module.
pub(crate) fn schema_error() -> Error {
    Error::Error(String::from("database schema has changed"))
}

/// A table's schema, read from a database for
/// [`Changegroup::schema`]: `sessionTableInfo`'s outputs plus the column
/// defaults (`sessionPrepareDfltStmt`'s row).
#[derive(Clone, Debug)]
pub(crate) struct TableSchema {
    pub(crate) name: String,
    /// `abPK` (with the implicit `_rowid_` column first for a table with
    /// no primary key).
    pub(crate) abpk: Vec<u8>,
    /// The default of each column, or the error evaluating them gave.
    pub(crate) defaults: core::result::Result<Vec<Value>, Error>,
}

/// One change in a group's hash (`SessionChange`).
#[derive(Clone, Debug)]
pub(crate) struct GChange {
    pub(crate) op: u8,
    pub(crate) indirect: u8,
    pub(crate) rec: Vec<u8>,
}

/// One table of a group (`SessionTable`).
#[derive(Debug)]
pub(crate) struct GTable {
    pub(crate) name: Vec<u8>,
    pub(crate) ncol: usize,
    pub(crate) abpk: Vec<u8>,
    /// Hash chains, head first.
    pub(crate) buckets: Vec<Vec<GChange>>,
    pub(crate) nentry: usize,
    /// Set when the table came from a database schema (`azCol`).
    pub(crate) schema: Option<TableSchema>,
}

/// SQLite's `HASH_APPEND`.
#[inline]
fn hash_append(h: u32, add: u32) -> u32 {
    (h << 3) ^ h ^ add
}

/// `sqlite3_strnicmp(a, b, len(b)+1)==0`: ASCII case-insensitive equality.
pub(crate) fn name_eq(a: &[u8], b: &[u8]) -> bool {
    a.eq_ignore_ascii_case(b)
}

impl GTable {
    /// `sessionChangeHash`.
    fn hash(&self, pk_only: bool, rec: &[u8], nbucket: usize) -> usize {
        let mut h = 0u32;
        let mut a = 0usize;
        for i in 0..self.ncol {
            let is_pk = self.abpk[i] != 0;
            if pk_only && !is_pk {
                continue;
            }
            if is_pk {
                let ty = rec.get(a).copied().unwrap_or(0);
                a += 1;
                h = hash_append(h, u32::from(ty));
                if ty == 1 || ty == 2 {
                    let v = get_i64(rec.get(a..).unwrap_or(&[])) as u64;
                    h = hash_append(h, (v & 0xFFFF_FFFF) as u32);
                    h = hash_append(h, ((v >> 32) & 0xFFFF_FFFF) as u32);
                    a += 8;
                } else if ty == 3 || ty == 4 {
                    let (n, k) = varint_get(rec.get(a..).unwrap_or(&[]));
                    a += k;
                    let n = n as usize;
                    for &b in rec.get(a..a + n).unwrap_or(&[]) {
                        h = hash_append(h, u32::from(b));
                    }
                    a += n;
                }
            } else {
                a += serial_len(rec.get(a..).unwrap_or(&[]));
            }
        }
        (h % nbucket as u32) as usize
    }

    /// `sessionChangeEqual`.
    fn equal(&self, left_pk_only: bool, a: &[u8], right_pk_only: bool, b: &[u8]) -> bool {
        let (mut a1, mut a2) = (0usize, 0usize);
        for i in 0..self.ncol {
            if self.abpk[i] != 0 {
                let n1 = serial_len(&a[a1..]);
                let n2 = serial_len(&b[a2..]);
                if n1 != n2 || a[a1..a1 + n1] != b[a2..a2 + n2] {
                    return false;
                }
                a1 += n1;
                a2 += n2;
            } else {
                if !left_pk_only {
                    a1 += serial_len(&a[a1..]);
                }
                if !right_pk_only {
                    a2 += serial_len(&b[a2..]);
                }
            }
        }
        true
    }

    /// `sessionGrowHash`.
    fn grow(&mut self, patchset: bool) {
        let n = self.buckets.len();
        if n == 0 || self.nentry >= n / 2 {
            let new_n = 2 * if n == 0 { 128 } else { n };
            let mut nb: Vec<Vec<GChange>> = (0..new_n).map(|_| Vec::new()).collect();
            let old = core::mem::take(&mut self.buckets);
            for bucket in old {
                for c in bucket {
                    let pk_only = c.op == OP_DELETE && patchset;
                    let h = self.hash(pk_only, &c.rec, new_n);
                    nb[h].insert(0, c);
                }
            }
            self.buckets = nb;
        }
    }

    /// `sessionAppendTableHdr`.
    fn append_hdr(&self, out: &mut Vec<u8>, patchset: bool) {
        out.push(if patchset { b'P' } else { b'T' });
        append_varint(out, self.ncol as u64);
        out.extend_from_slice(&self.abpk);
        out.extend_from_slice(&self.name);
        out.push(0);
    }
}

/// `sessionMergeRecord`: for each column, the right field if defined,
/// else the left.
fn merge_record(out: &mut Vec<u8>, ncol: usize, left: &[u8], right: &[u8]) {
    let (mut a1, mut a2) = (0usize, 0usize);
    for _ in 0..ncol {
        let n1 = serial_len(&left[a1..]);
        let n2 = serial_len(&right[a2..]);
        if right[a2] != 0 {
            out.extend_from_slice(&right[a2..a2 + n2]);
        } else {
            out.extend_from_slice(&left[a1..a1 + n1]);
        }
        a1 += n1;
        a2 += n2;
    }
}

/// `sessionMergeValue`: the "two" field if defined, else the "one" field;
/// both cursors advance.
fn merge_value<'x>(
    one: &'x [u8],
    o1: &mut usize,
    two: Option<&'x [u8]>,
    o2: &mut usize,
) -> &'x [u8] {
    let mut ret = None;
    if let Some(two) = two {
        let n2 = serial_len(&two[*o2..]);
        if two[*o2] != 0 {
            ret = Some(&two[*o2..*o2 + n2]);
        }
        *o2 += n2;
    }
    let n1 = serial_len(&one[*o1..]);
    let r = ret.unwrap_or(&one[*o1..*o1 + n1]);
    *o1 += n1;
    r
}

/// `sessionMergeUpdate`: false (nothing written) when the merged changeset
/// UPDATE changes nothing.
fn merge_update(
    out: &mut Vec<u8>,
    tab: &GTable,
    patchset: bool,
    old1: &[u8],
    old2: Option<&[u8]>,
    new1: &[u8],
    new2: Option<&[u8]>,
) -> bool {
    if !patchset {
        let mut required = false;
        let start = out.len();
        let (mut co1, mut co2, mut cn1, mut cn2) = (0, 0, 0, 0);
        for i in 0..tab.ncol {
            let o = merge_value(old1, &mut co1, old2, &mut co2);
            let n = merge_value(new1, &mut cn1, new2, &mut cn2);
            if tab.abpk[i] != 0 || o != n {
                if tab.abpk[i] == 0 {
                    required = true;
                }
                out.extend_from_slice(o);
            } else {
                out.push(0);
            }
        }
        if !required {
            out.truncate(start);
            return false;
        }
    }
    let (mut co1, mut co2, mut cn1, mut cn2) = (0, 0, 0, 0);
    for i in 0..tab.ncol {
        let o = merge_value(old1, &mut co1, old2, &mut co2);
        let n = merge_value(new1, &mut cn1, new2, &mut cn2);
        if !patchset && (tab.abpk[i] != 0 || o == n) {
            out.push(0);
        } else {
            out.extend_from_slice(n);
        }
    }
    true
}

/// `sessionChangeMerge`: combine an existing change (if any) with a new
/// one; `None` when they cancel out.
fn change_merge(
    tab: &GTable,
    rebase: bool,
    patchset: bool,
    exist: Option<GChange>,
    op2: u8,
    indirect: u8,
    rec: &[u8],
) -> Option<GChange> {
    let Some(exist) = exist else {
        let mut out = Vec::with_capacity(rec.len());
        if indirect == 0 || !rebase {
            out.extend_from_slice(rec);
        } else {
            let mut a = 0;
            for i in 0..tab.ncol {
                let n = serial_len(&rec[a..]);
                if rec[a] == 0 {
                    out.push(0);
                } else if tab.abpk[i] == 0 {
                    out.push(0xFF);
                } else {
                    out.extend_from_slice(&rec[a..a + n]);
                }
                a += n;
            }
        }
        return Some(GChange {
            op: op2,
            indirect,
            rec: out,
        });
    };
    if rebase {
        if exist.op == OP_DELETE && exist.indirect != 0 {
            return Some(exist);
        }
        let mut out = Vec::with_capacity(rec.len() + exist.rec.len());
        let (mut a1, mut a2) = (0usize, 0usize);
        for i in 0..tab.ncol {
            let n1 = serial_len(&exist.rec[a1..]);
            let n2 = serial_len(&rec[a2..]);
            if exist.rec[a1] == 0xFF || (tab.abpk[i] == 0 && indirect != 0) {
                out.push(0xFF);
            } else if rec[a2] == 0 {
                out.extend_from_slice(&exist.rec[a1..a1 + n1]);
            } else {
                out.extend_from_slice(&rec[a2..a2 + n2]);
            }
            a1 += n1;
            a2 += n2;
        }
        return Some(GChange {
            op: op2,
            indirect: u8::from(indirect != 0 || exist.indirect != 0),
            rec: out,
        });
    }
    let op1 = exist.op;
    if (op1 == OP_INSERT && op2 == OP_INSERT)
        || (op1 == OP_UPDATE && op2 == OP_INSERT)
        || (op1 == OP_DELETE && op2 == OP_UPDATE)
        || (op1 == OP_DELETE && op2 == OP_DELETE)
    {
        return Some(exist);
    }
    if op1 == OP_INSERT && op2 == OP_DELETE {
        return None;
    }
    let ncol = tab.ncol;
    let aexist = &exist.rec;
    let mut out = Vec::with_capacity(aexist.len() + rec.len());
    let op;
    if op1 == OP_INSERT {
        // INSERT + UPDATE
        op = OP_INSERT;
        let a1 = if patchset {
            rec
        } else {
            &rec[skip_record(rec, ncol)..]
        };
        merge_record(&mut out, ncol, aexist, a1);
    } else if op1 == OP_DELETE {
        // DELETE + INSERT
        op = OP_UPDATE;
        if patchset {
            out.extend_from_slice(rec);
        } else if !merge_update(&mut out, tab, patchset, aexist, None, rec, None) {
            return None;
        }
    } else if op2 == OP_UPDATE {
        // UPDATE + UPDATE
        op = OP_UPDATE;
        let (a1, a2) = if patchset {
            (&aexist[..], rec)
        } else {
            (
                &aexist[skip_record(aexist, ncol)..],
                &rec[skip_record(rec, ncol)..],
            )
        };
        if !merge_update(&mut out, tab, patchset, rec, Some(aexist), a1, Some(a2)) {
            return None;
        }
    } else {
        // UPDATE + DELETE
        op = OP_DELETE;
        if patchset {
            out.extend_from_slice(rec);
        } else {
            merge_record(&mut out, ncol, rec, aexist);
        }
    }
    Some(GChange {
        op,
        indirect: u8::from(indirect != 0 && exist.indirect != 0),
        rec: out,
    })
}

/// The change under construction by the `change_*` interfaces
/// (`ChangeData`).
#[derive(Debug, Default)]
struct ChangeData {
    /// Index of the table in the group, while a change is open.
    tab: Option<usize>,
    indirect: bool,
    op: u8,
    /// One field buffer per column (two rows for an UPDATE); empty is
    /// undefined.
    bufs: Vec<Vec<u8>>,
}

/// A change group: changesets (or patchsets) added to it are combined into
/// one whose effect equals applying them in order. Mirrors SQLite's
/// `sqlite3_changegroup` (`sqlite3changegroup_new`, `_schema`, `_config`,
/// `_add`, `_add_strm`, `_add_change`, `_change_*`, `_output`,
/// `_output_strm`). [`Changeset::concat`](super::Changeset::concat) is a
/// group of two.
#[derive(Default)]
pub struct Changegroup {
    /// `bPatch`.
    patch: bool,
    /// `pList`.
    pub(crate) tables: Vec<GTable>,
    /// The schema from [`schema`](Self::schema): `Some` once configured.
    schema: Option<Vec<TableSchema>>,
    cd: ChangeData,
}

impl core::fmt::Debug for Changegroup {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Changegroup")
            .field("patchset", &self.patch)
            .field("tables", &self.tables.len())
            .finish_non_exhaustive()
    }
}

impl Changegroup {
    /// An empty change group (`sqlite3changegroup_new`).
    pub fn new() -> Changegroup {
        Changegroup::default()
    }

    /// `sqlite3changegroup_config(SQLITE_CHANGEGROUP_CONFIG_PATCHSET)`:
    /// while the group holds no changes, `patchset > 0` makes it produce a
    /// patchset and `patchset == 0` a changeset (a negative value only
    /// queries). Returns whether it produces a patchset.
    pub fn config_patchset(&mut self, patchset: i32) -> bool {
        if self.tables.is_empty() && patchset >= 0 {
            self.patch = patchset > 0;
        }
        self.patch
    }

    /// Whether the group holds a patchset (else a changeset).
    pub fn is_patchset(&self) -> bool {
        self.patch
    }

    /// Give the group the schema of database `db` (`"main"`, `"temp"` or an
    /// attached name) of `conn` (`sqlite3changegroup_schema`). Every table
    /// added must then exist there with its primary key in the same
    /// columns; a change with fewer columns than the table is completed
    /// with the columns' default values, so changesets recorded before and
    /// after an `ALTER TABLE ADD COLUMN` combine. The group's output has the
    /// database's table shapes.
    ///
    /// The schema (and the column defaults) is read now, where SQLite reads
    /// each table the first time the group meets it.
    ///
    /// # Errors
    /// `SQLITE_MISUSE` once changes have been added or a schema was already
    /// given; an error reading the schema.
    pub fn schema(&mut self, conn: &crate::Connection, db: &str) -> Result<()> {
        if !self.tables.is_empty() || self.schema.is_some() {
            return Err(misuse());
        }
        self.schema = Some(conn.session_schema_snapshot(db)?);
        Ok(())
    }

    /// Add the changes of `changeset`, a changeset or patchset, to the
    /// group (`sqlite3changegroup_add`).
    ///
    /// # Errors
    /// [`Error::Corrupt`] for a malformed changeset; `SQLITE_ERROR` when it
    /// is a patchset and the group a changeset or the reverse;
    /// `SQLITE_SCHEMA` when a table's shape disagrees with what the group
    /// holds. The group is then in an undefined state, as in SQLite.
    pub fn add(&mut self, changeset: &[u8]) -> Result<()> {
        let mut it = ChangesetIter::blob(changeset, false, false);
        self.changeset_to_hash(&mut it, false)
    }

    /// [`add`](Self::add) a changeset read through `input`
    /// (`sqlite3changegroup_add_strm`): `input` fills the slice it is given
    /// (of the [streaming chunk size](super::config_strm_size)) with up to
    /// that many bytes and returns the count, 0 at the end of the input.
    ///
    /// # Errors
    /// As [`add`](Self::add), and any error `input` returns.
    pub fn add_strm(&mut self, input: impl FnMut(&mut [u8]) -> Result<usize>) -> Result<()> {
        let mut it = ChangesetIter::strm(input, false, false);
        self.changeset_to_hash(&mut it, false)
    }

    /// Add the change `iter` is on (`sqlite3changegroup_add_change`).
    ///
    /// # Errors
    /// `SQLITE_ERROR` when the iterator is not on a change, is in error, or
    /// was started with [`CHANGESETSTART_INVERT`](super::CHANGESETSTART_INVERT);
    /// otherwise as [`add`](Self::add).
    pub fn add_change(&mut self, iter: &mut ChangesetIter<'_>) -> Result<()> {
        if iter.input.current == iter.input.next || iter.rc.is_some() || iter.invert {
            return Err(sql_error());
        }
        iter.input.no_discard = true;
        self.one_change_iter_to_hash(iter, false)
    }

    /// `sessionChangesetToHash`.
    pub(crate) fn changeset_to_hash(
        &mut self,
        it: &mut ChangesetIter<'_>,
        rebase: bool,
    ) -> Result<()> {
        it.input.no_discard = true;
        loop {
            let mut b_new = false;
            match it.next_inner(true, &mut b_new)? {
                Step::Done => return Ok(()),
                Step::Row(_) => {
                    if rebase && it.patchset {
                        return Err(sql_error());
                    }
                    self.one_change_iter_to_hash(it, rebase)?;
                }
            }
        }
    }

    /// `sessionOneChangeIterToHash`.
    fn one_change_iter_to_hash(&mut self, it: &ChangesetIter<'_>, rebase: bool) -> Result<()> {
        if self.tables.is_empty() {
            self.patch = it.patchset;
        } else if it.patchset != self.patch {
            return Err(sql_error());
        }
        let ti = self.find_table(it.tab_bytes(), Some((it.ncol, &it.abpk)))?;
        let rec = it.current_record();
        self.one_change_to_hash(ti, it.op, it.indirect, it.ncol, rec, rebase)?;
        match &it.rc {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }

    /// `sessionChangesetFindTable`: the group's table called `name`,
    /// created if need be; with `shape` (from an iterator) checked for
    /// compatibility.
    fn find_table(&mut self, name: &[u8], shape: Option<(usize, &[u8])>) -> Result<usize> {
        let found = self.tables.iter().position(|t| name_eq(&t.name, name));
        let ti = match found {
            Some(i) => i,
            None => {
                if shape.is_none() && self.schema.is_none() {
                    return Err(sql_error());
                }
                let (ncol, abpk) = shape.map_or((0, &[][..]), |(n, a)| (n, a));
                let mut t = GTable {
                    name: name.to_vec(),
                    ncol,
                    abpk: abpk.to_vec(),
                    buckets: Vec::new(),
                    nentry: 0,
                    schema: None,
                };
                if let Some(schema) = &self.schema {
                    let Some(ts) = schema
                        .iter()
                        .find(|s| name_eq(s.name.as_bytes(), name))
                        .cloned()
                    else {
                        return Err(sql_error());
                    };
                    t.ncol = ts.abpk.len();
                    t.abpk = ts.abpk.clone();
                    t.schema = Some(ts);
                }
                self.tables.push(t);
                self.tables.len() - 1
            }
        };
        if let Some((ncol, abpk)) = shape {
            let t = &self.tables[ti];
            let compat = if t.schema.is_some() && ncol < t.ncol {
                (0..t.ncol).all(|i| t.abpk[i] == if i < ncol { abpk[i] } else { 0 })
            } else {
                t.ncol == ncol && t.abpk[..] == abpk[..ncol.min(abpk.len())]
            };
            if !compat {
                return Err(schema_error());
            }
        }
        Ok(ti)
    }

    /// `sessionChangesetExtendRecord`: complete a record of `ncol` columns
    /// to the table's width.
    fn extend_record(&self, tab: &GTable, ncol: usize, op: u8, rec: &[u8]) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(rec.len() + (tab.ncol - ncol) * 9);
        if op == OP_INSERT || (op == OP_DELETE && !self.patch) {
            out.extend_from_slice(rec);
            let schema = tab.schema.as_ref().ok_or_else(sql_error)?;
            let defaults = schema.defaults.as_ref().map_err(Clone::clone)?;
            for v in &defaults[ncol..tab.ncol] {
                append_value(&mut out, v);
            }
        } else if op == OP_UPDATE {
            let mut off = 0;
            if !self.patch {
                off = skip_record(rec, ncol);
                out.extend_from_slice(&rec[..off]);
                out.resize(out.len() + (tab.ncol - ncol), 0);
            }
            out.extend_from_slice(&rec[off..]);
            out.resize(out.len() + (tab.ncol - ncol), 0);
        } else {
            out.extend_from_slice(rec);
        }
        Ok(out)
    }

    /// `sessionOneChangeToHash`.
    fn one_change_to_hash(
        &mut self,
        ti: usize,
        op: u8,
        indirect: u8,
        ncol: usize,
        rec: &[u8],
        rebase: bool,
    ) -> Result<()> {
        let extended;
        let rec = if ncol < self.tables[ti].ncol {
            extended = self.extend_record(&self.tables[ti], ncol, op, rec)?;
            &extended[..]
        } else {
            rec
        };
        let patch = self.patch;
        let tab = &mut self.tables[ti];
        tab.grow(patch);
        let nbucket = tab.buckets.len();
        let h = tab.hash(patch && op == OP_DELETE, rec, nbucket);
        let mut exist = None;
        for j in 0..tab.buckets[h].len() {
            let (pk1, pk2) = if patch {
                (tab.buckets[h][j].op == OP_DELETE, op == OP_DELETE)
            } else {
                (false, false)
            };
            if tab.equal(pk1, &tab.buckets[h][j].rec, pk2, rec) {
                exist = Some(tab.buckets[h].remove(j));
                tab.nentry -= 1;
                break;
            }
        }
        if let Some(c) = change_merge(tab, rebase, patch, exist, op, indirect, rec) {
            tab.buckets[h].insert(0, c);
            tab.nentry += 1;
        }
        Ok(())
    }

    /// The combined changeset or patchset (`sqlite3changegroup_output`).
    ///
    /// # Errors
    /// None today; reserved for parity with the streaming form.
    pub fn output(&self) -> Result<Vec<u8>> {
        self.output_impl(&mut StrmOut::buffer())
    }

    /// [`output`](Self::output) through `output`
    /// (`sqlite3changegroup_output_strm`): the changeset is passed on in
    /// pieces, each time at least the [streaming chunk size](super::config_strm_size)
    /// is buffered at a change boundary, then the rest. The pieces put
    /// together equal [`output`](Self::output)'s.
    ///
    /// # Errors
    /// Any error `output` returns, which ends the output.
    pub fn output_strm(&self, mut output: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
        let sink: OutputFn<'_> = &mut output;
        self.output_impl(&mut StrmOut::stream(sink)).map(drop)
    }

    /// `sessionChangegroupOutput`.
    fn output_impl(&self, strm: &mut StrmOut<'_>) -> Result<Vec<u8>> {
        let chunk = strm_chunk_size();
        for tab in &self.tables {
            if tab.nentry == 0 {
                continue;
            }
            tab.append_hdr(&mut strm.buf, self.patch);
            for bucket in &tab.buckets {
                for c in bucket {
                    strm.buf.push(c.op);
                    strm.buf.push(c.indirect);
                    strm.buf.extend_from_slice(&c.rec);
                    let full = strm.buf.len() >= chunk;
                    strm.flush_if(full)?;
                }
            }
        }
        strm.finish()
    }

    /// Begin building a change to add one value at a time
    /// (`sqlite3changegroup_change_begin`): an `op` on `table`, flagged
    /// indirect or not. The table must be known to the group, from an
    /// added changeset or from the [`schema`](Self::schema). Then give its
    /// values with [`change_int64`](Self::change_int64) and the other
    /// `change_*` calls, and end it with
    /// [`change_finish`](Self::change_finish).
    ///
    /// # Errors
    /// `SQLITE_MISUSE` while another change is open; `SQLITE_ERROR` ("no such
    /// table") for a table the group does not know.
    pub fn change_begin(&mut self, op: ChangeOp, table: &str, indirect: bool) -> Result<()> {
        if self.cd.tab.is_some() {
            return Err(misuse());
        }
        let ti = self
            .find_table(table.as_bytes(), None)
            .map_err(|_| Error::Error(alloc::format!("no such table: {table}")))?;
        let ncol = self.tables[ti].ncol;
        let op = match op {
            ChangeOp::Insert => OP_INSERT,
            ChangeOp::Update => OP_UPDATE,
            ChangeOp::Delete => OP_DELETE,
        };
        let nreq = ncol * if op == OP_UPDATE { 2 } else { 1 };
        if self.cd.bufs.len() < nreq {
            self.cd.bufs.resize_with(nreq, Vec::new);
        }
        self.cd.tab = Some(ti);
        self.cd.op = op;
        self.cd.indirect = indirect;
        Ok(())
    }

    /// `checkChangeParams`: the buffer for column `col` of the new.* (or
    /// old.*) record of the open change.
    fn change_buf(&mut self, new: bool, col: usize) -> Result<&mut Vec<u8>> {
        let Some(ti) = self.cd.tab else {
            return Err(misuse());
        };
        let ncol = self.tables[ti].ncol;
        if col >= ncol {
            return Err(range());
        }
        if (new && self.cd.op == OP_DELETE) || (!new && self.cd.op == OP_INSERT) {
            return Err(sql_error());
        }
        let idx = if self.cd.op == OP_UPDATE && new {
            col + ncol
        } else {
            col
        };
        let b = &mut self.cd.bufs[idx];
        b.clear();
        Ok(b)
    }

    /// Set column `col` of the open change's new.* (`new`) or old.* record
    /// to `value` — the `sqlite3changegroup_change_int64` / `_null` /
    /// `_double` / `_text` / `_blob` family in one.
    ///
    /// # Errors
    /// `SQLITE_MISUSE` without an open change; `SQLITE_RANGE` for a column
    /// out of range; `SQLITE_ERROR` for a new.* value of a DELETE or an
    /// old.* value of an INSERT.
    pub fn change_value(&mut self, new: bool, col: usize, value: &Value) -> Result<()> {
        let b = self.change_buf(new, col)?;
        append_value(b, value);
        Ok(())
    }

    /// `sqlite3changegroup_change_int64`; see [`change_value`](Self::change_value).
    ///
    /// # Errors
    /// As [`change_value`](Self::change_value).
    pub fn change_int64(&mut self, new: bool, col: usize, value: i64) -> Result<()> {
        self.change_value(new, col, &Value::Integer(value))
    }

    /// `sqlite3changegroup_change_null`; see [`change_value`](Self::change_value).
    ///
    /// # Errors
    /// As [`change_value`](Self::change_value).
    pub fn change_null(&mut self, new: bool, col: usize) -> Result<()> {
        self.change_value(new, col, &Value::Null)
    }

    /// `sqlite3changegroup_change_double`; see [`change_value`](Self::change_value).
    ///
    /// # Errors
    /// As [`change_value`](Self::change_value).
    pub fn change_double(&mut self, new: bool, col: usize, value: f64) -> Result<()> {
        self.change_value(new, col, &Value::Real(value))
    }

    /// `sqlite3changegroup_change_text`; see [`change_value`](Self::change_value).
    ///
    /// # Errors
    /// As [`change_value`](Self::change_value).
    pub fn change_text(&mut self, new: bool, col: usize, value: &str) -> Result<()> {
        self.change_value(new, col, &Value::Text(value.into()))
    }

    /// `sqlite3changegroup_change_blob`; see [`change_value`](Self::change_value).
    ///
    /// # Errors
    /// As [`change_value`](Self::change_value).
    pub fn change_blob(&mut self, new: bool, col: usize, value: &[u8]) -> Result<()> {
        self.change_value(new, col, &Value::Blob(value.to_vec()))
    }

    /// End the open change (`sqlite3changegroup_change_finish`): add it to
    /// the group, combined with any change to the same row as
    /// [`add`](Self::add) does, or with `discard` drop it. Without an open
    /// change this does nothing.
    ///
    /// # Errors
    /// `SQLITE_ERROR` with SQLite's message ("invalid change: …") for a
    /// change whose values are incomplete or inconsistent; the change is
    /// dropped either way.
    pub fn change_finish(&mut self, discard: bool) -> Result<()> {
        let Some(ti) = self.cd.tab else {
            return Ok(());
        };
        let mut res = Ok(());
        if !discard {
            res = self.finish_change(ti);
        }
        let nzero = self.tables[ti].ncol * if self.cd.op == OP_UPDATE { 2 } else { 1 };
        for b in self.cd.bufs.iter_mut().take(nzero) {
            b.clear();
        }
        self.cd.tab = None;
        res
    }

    fn finish_change(&mut self, ti: usize) -> Result<()> {
        let tab = &self.tables[ti];
        let bufs = &self.cd.bufs;
        let op = self.cd.op;
        let mut nbuf = tab.ncol;
        let ncol = tab.ncol;
        let invalid = |m: String| Err(Error::Error(alloc::format!("invalid change: {m}")));
        let mut undef = 5u8;
        if op == OP_UPDATE {
            for ii in 0..ncol {
                if tab.abpk[ii] != 0 {
                    if bufs[ii].len() <= 1 {
                        return invalid(alloc::format!(
                            "{} value in PK of old.* record",
                            if bufs[ii].len() == 1 {
                                "null"
                            } else {
                                "undefined"
                            }
                        ));
                    } else if !bufs[ii + ncol].is_empty() {
                        return invalid(String::from("defined value in PK of new.* record"));
                    }
                } else if !self.patch && bufs[ii].is_empty() != bufs[ii + ncol].is_empty() {
                    return invalid(alloc::format!(
                        "column {ii} - old.* value is {}defined but new.* is {}defined",
                        if bufs[ii].is_empty() { "un" } else { "" },
                        if bufs[ii + ncol].is_empty() { "un" } else { "" }
                    ));
                }
            }
            undef = 0;
            if !self.patch {
                nbuf *= 2;
            }
        } else {
            for (ii, b) in bufs.iter().enumerate().take(nbuf) {
                let is_pk = tab.abpk[ii] != 0;
                if (op == OP_INSERT || !self.patch || is_pk) && b.is_empty() {
                    return invalid(alloc::format!("column {ii} is undefined"));
                }
                if b.len() == 1 && is_pk {
                    return invalid(String::from("null value in PK"));
                }
            }
        }
        let mut rec = Vec::new();
        for ii in 0..nbuf {
            let mut idx = ii;
            if self.patch && ii < ncol && tab.abpk[ii] == 0 {
                if op == OP_UPDATE {
                    idx += ncol;
                } else if op == OP_DELETE {
                    continue;
                }
            }
            let b = &bufs[idx];
            if b.is_empty() {
                rec.push(undef);
            } else {
                rec.extend_from_slice(b);
            }
        }
        let (op, indirect) = (self.cd.op, u8::from(self.cd.indirect));
        self.one_change_to_hash(ti, op, indirect, ncol, &rec, false)
    }
}

// ---------------------------------------------------------------------------
// The rebaser.
// ---------------------------------------------------------------------------

/// A changeset rebaser (`sqlite3_rebaser`). Configure it with the rebase
/// blobs [`Connection::changeset_apply_rebase`](crate::Connection::changeset_apply_rebase)
/// (or SQLite's `sqlite3changeset_apply_v2`) produced, in apply order, then
/// [`rebase`](Self::rebase) local changesets onto those remote changes.
#[derive(Default, Debug)]
pub struct Rebaser {
    grp: Changegroup,
}

impl Rebaser {
    /// An empty rebaser (`sqlite3rebaser_create`).
    pub fn new() -> Rebaser {
        Rebaser::default()
    }

    /// Add a rebase blob to the configuration (`sqlite3rebaser_configure`).
    ///
    /// # Errors
    /// [`Error::Corrupt`] for a malformed blob; `SQLITE_SCHEMA` when a
    /// table's shape disagrees with an earlier blob.
    pub fn configure(&mut self, rebase: &[u8]) -> Result<()> {
        let mut it = ChangesetIter::blob(rebase, false, false);
        self.grp.changeset_to_hash(&mut it, true)
    }

    /// Rebase `changeset` against the configuration and return the result
    /// (`sqlite3rebaser_rebase`).
    ///
    /// # Errors
    /// [`Error::Corrupt`] for a malformed changeset; `SQLITE_ERROR` for a
    /// patchset (which cannot be rebased); `SQLITE_SCHEMA` when a table has
    /// fewer columns than in the configuration.
    pub fn rebase(&self, changeset: &[u8]) -> Result<Vec<u8>> {
        let mut it = ChangesetIter::blob(changeset, false, false);
        self.rebase_impl(&mut it, &mut StrmOut::buffer())
    }

    /// [`rebase`](Self::rebase) streaming (`sqlite3rebaser_rebase_strm`):
    /// the changeset is read through `input` as it is rebased, and the
    /// result passed to `output` in pieces — each time a change leaves more
    /// than the [streaming chunk size](super::config_strm_size) buffered,
    /// then the rest.
    ///
    /// # Errors
    /// As [`rebase`](Self::rebase), and any error a callback returns.
    pub fn rebase_strm(
        &self,
        input: impl FnMut(&mut [u8]) -> Result<usize>,
        mut output: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut it = ChangesetIter::strm(input, false, false);
        let sink: OutputFn<'_> = &mut output;
        self.rebase_impl(&mut it, &mut StrmOut::stream(sink))
            .map(drop)
    }

    /// `sessionRebase`.
    fn rebase_impl(&self, it: &mut ChangesetIter<'_>, strm: &mut StrmOut<'_>) -> Result<Vec<u8>> {
        let chunk = strm_chunk_size();
        let mut tab: Option<&GTable> = None;
        loop {
            let mut b_new = false;
            let Step::Row(Some((pos, nrec))) = it.next_inner(true, &mut b_new)? else {
                break;
            };
            let out = &mut strm.buf;
            if b_new {
                let name = it.tab_bytes();
                tab = self.grp.tables.iter().find(|t| name_eq(&t.name, name));
                if it.patchset {
                    return Err(sql_error());
                }
                if tab.is_some_and(|t| t.ncol > it.ncol) {
                    return Err(schema_error());
                }
                out.push(if it.patchset { b'P' } else { b'T' });
                append_varint(out, it.ncol as u64);
                out.extend_from_slice(&it.abpk);
                out.extend_from_slice(it.tab_bytes());
                out.push(0);
            }
            let rec = it.raw(pos, nrec);
            let mut change = None;
            if let Some(t) = tab
                && !t.buckets.is_empty()
            {
                let h = t.hash(false, rec, t.buckets.len());
                change = t.buckets[h]
                    .iter()
                    .find(|c| t.equal(false, rec, false, &c.rec));
            }
            let mut done = false;
            if let Some(c) = change {
                match it.op {
                    OP_INSERT => {
                        if c.op == OP_INSERT {
                            done = true;
                            if c.indirect == 0 {
                                out.push(OP_UPDATE);
                                out.push(it.indirect);
                                out.extend_from_slice(&c.rec);
                                out.extend_from_slice(rec);
                            }
                        }
                    }
                    OP_UPDATE => {
                        done = true;
                        if c.op == OP_DELETE {
                            if c.indirect == 0 {
                                let skip = skip_record(rec, it.ncol);
                                out.push(OP_INSERT);
                                out.push(it.indirect);
                                append_record_merge(out, it.ncol, &rec[skip..], &c.rec);
                            }
                        } else {
                            append_partial_update(out, it, rec, &c.rec);
                        }
                    }
                    _ => {
                        done = true;
                        if c.op == OP_INSERT {
                            out.push(OP_DELETE);
                            out.push(it.indirect);
                            append_record_merge(out, it.ncol, &c.rec, rec);
                        }
                    }
                }
            }
            if !done {
                out.push(it.op);
                out.push(it.indirect);
                out.extend_from_slice(rec);
            }
            let full = strm.buf.len() > chunk;
            strm.flush_if(full)?;
        }
        if let Some(e) = &it.rc {
            return Err(e.clone());
        }
        strm.finish()
    }
}

/// `sessionAppendRecordMerge`: a copy of `a1`, with each undefined (or
/// replaced) field taken from `a2`.
fn append_record_merge(out: &mut Vec<u8>, ncol: usize, a1: &[u8], a2: &[u8]) {
    let (mut p1, mut p2) = (0usize, 0usize);
    for _ in 0..ncol {
        let nn1 = if p1 < a1.len() {
            serial_len(&a1[p1..])
        } else {
            0
        };
        let nn2 = if p2 < a2.len() {
            serial_len(&a2[p2..])
        } else {
            0
        };
        if nn1 == 0 || (nn2 > 0 && (a1[p1] == 0 || a1[p1] == 0xFF)) {
            out.extend_from_slice(&a2[p2..p2 + nn2]);
        } else {
            out.extend_from_slice(&a1[p1..p1 + nn1]);
        }
        p1 += nn1;
        p2 += nn2;
    }
}

/// `sessionAppendPartialUpdate`: rebase a local UPDATE (`rec`, old.* then
/// new.*) against a remote one (`change`).
fn append_partial_update(out: &mut Vec<u8>, it: &ChangesetIter<'_>, rec: &[u8], change: &[u8]) {
    let start = out.len();
    let mut data = false;
    out.push(OP_UPDATE);
    out.push(it.indirect);
    let (mut a1, mut a2) = (0usize, 0usize);
    for i in 0..it.ncol {
        let n1 = serial_len(&rec[a1..]);
        let n2 = if a2 >= change.len() {
            0
        } else {
            serial_len(&change[a2..])
        };
        let pk = it.abpk[i] != 0;
        if n2 == 0 || pk || change[a2] == 0 {
            if !pk && rec[a1] != 0 {
                data = true;
            }
            out.extend_from_slice(&rec[a1..a1 + n1]);
        } else if change[a2] != 0xFF && rec[a1] != 0 {
            data = true;
            out.extend_from_slice(&change[a2..a2 + n2]);
        } else {
            out.push(0);
        }
        a1 += n1;
        a2 += n2;
    }
    if data {
        a2 = 0;
        for i in 0..it.ncol {
            let n1 = serial_len(&rec[a1..]);
            let n2 = if a2 >= change.len() {
                0
            } else {
                serial_len(&change[a2..])
            };
            if it.abpk[i] != 0 || n2 == 0 || change[a2] != 0xFF {
                out.extend_from_slice(&rec[a1..a1 + n1]);
            } else {
                out.push(0);
            }
            a1 += n1;
            a2 += n2;
        }
    } else {
        out.truncate(start);
    }
}
