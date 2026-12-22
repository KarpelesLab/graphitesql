//! The changeset iterator: `sqlite3changeset_start`, `_start_v2`,
//! `_start_strm`, `_start_v2_strm`, `_next`, `_op`, `_pk`, `_old`, `_new`,
//! `_conflict`, `_fk_conflicts` and `_finalize`.
//!
//! A port of SQLite's `sqlite3_changeset_iter`: the same reads of the same
//! sizes at the same moments, the same corruption checks, and the same
//! values — which are views into the input buffer rather than copies.

// A port of C code that walks parallel arrays by index.
#![allow(clippy::needless_range_loop)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use super::input::{Input, get_i64, varint_get, varint_get_safe};
use super::{ChangeOp, OP_DELETE, OP_INSERT, OP_UPDATE};
use crate::error::{Error, Result};
use crate::value::{Value, ValueRef};

/// `SQLITE_CHANGESETSTART_INVERT`: [`ChangesetIter::start_v2`] flag that
/// iterates the changeset as if it had been inverted.
pub const CHANGESETSTART_INVERT: i32 = 0x0002;

/// `SQLITE_CORRUPT_BKPT` for changeset input.
pub(crate) fn corrupt() -> Error {
    Error::Corrupt(String::from("changeset is malformed"))
}

/// `SQLITE_MISUSE`.
pub(crate) fn misuse() -> Error {
    Error::Error(String::from("bad parameter or other API misuse"))
}

/// `SQLITE_RANGE`.
pub(crate) fn range() -> Error {
    Error::Error(String::from("column index out of range"))
}

/// A field of the current change: its type byte and where its payload is
/// in the input (a position counted from the start of the whole input).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Field {
    ty: u8,
    pos: usize,
    len: usize,
}

/// What the current change is: `sqlite3changeset_op`'s outputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ChangeInfo<'a> {
    /// The table the change applies to.
    pub table: &'a str,
    /// The number of columns in the table (as recorded in the changeset).
    pub column_count: usize,
    /// `INSERT`, `UPDATE` or `DELETE`.
    pub op: ChangeOp,
    /// Whether the change was made indirectly (by a trigger or foreign-key
    /// action, or while the session was in indirect mode).
    pub indirect: bool,
}

/// One step of [`ChangesetIter::next_one`].
pub(crate) enum Step {
    Done,
    /// A change; with the raw record's (position, length) when asked for.
    Row(Option<(usize, usize)>),
}

/// An iterator over the changes of a changeset or patchset, mirroring
/// SQLite's `sqlite3_changeset_iter`.
///
/// Create one over a blob with [`start`](Self::start) /
/// [`start_v2`](Self::start_v2), or over a stream read through an
/// `xInput`-like callback with [`start_strm`](Self::start_strm) /
/// [`start_v2_strm`](Self::start_v2_strm). Then call [`next`](Self::next)
/// until it returns `false`, inspecting each change with [`op`](Self::op),
/// [`pk`](Self::pk), [`old`](Self::old) and [`new`](Self::new). The values
/// are borrowed views into the input buffer, valid until the next call to
/// [`next`](Self::next).
///
/// A streaming iterator reads its input a chunk (the
/// [streaming chunk size](super::config_strm_size)) at a time, only as far
/// as the changes it has visited, and drops what it has consumed — memory
/// stays bounded by the chunk size and the largest change, as in SQLite.
///
/// The same type is handed to the conflict handler of
/// [`Connection::changeset_apply_v2`](crate::Connection::changeset_apply_v2),
/// where [`conflict`](Self::conflict) and
/// [`fk_conflicts`](Self::fk_conflicts) also answer.
pub struct ChangesetIter<'a> {
    pub(crate) input: Input<'a>,
    /// `bPatchset`.
    pub(crate) patchset: bool,
    /// `bInvert`.
    pub(crate) invert: bool,
    /// `bSkipEmpty`: skip UPDATEs that change nothing (apply).
    pub(crate) skip_empty: bool,
    /// `rc`: a sticky error.
    pub(crate) rc: Option<Error>,
    /// `zTab` (None before the first table header).
    pub(crate) tab: Option<Vec<u8>>,
    /// `nCol`.
    pub(crate) ncol: usize,
    /// `op` (an `SQLITE_*` op code).
    pub(crate) op: u8,
    /// `bIndirect`.
    pub(crate) indirect: u8,
    /// `abPK`.
    pub(crate) abpk: Vec<u8>,
    /// `apValue`: old.* then new.* (2 × `ncol`).
    vals: Vec<Option<Field>>,
    /// Whether `next` has produced a change (`apValue` set up).
    has_row: bool,
    /// `pConflict`: the conflicting row while a conflict handler runs.
    pub(crate) conflict: Option<Vec<Value>>,
    /// The foreign-key violation count, for a `FOREIGN_KEY` conflict.
    pub(crate) fk: Option<i32>,
}

impl core::fmt::Debug for ChangesetIter<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ChangesetIter")
            .field("table", &self.tab.as_deref().map(String::from_utf8_lossy))
            .field("op", &self.op)
            .field("patchset", &self.patchset)
            .finish_non_exhaustive()
    }
}

impl<'a> ChangesetIter<'a> {
    fn with_input(input: Input<'a>, invert: bool, skip_empty: bool) -> ChangesetIter<'a> {
        ChangesetIter {
            input,
            patchset: false,
            invert,
            skip_empty,
            rc: None,
            tab: None,
            ncol: 0,
            op: 0,
            indirect: 0,
            abpk: Vec::new(),
            vals: Vec::new(),
            has_row: false,
            conflict: None,
            fk: None,
        }
    }

    pub(crate) fn blob(data: &'a [u8], invert: bool, skip_empty: bool) -> ChangesetIter<'a> {
        Self::with_input(Input::blob(data), invert, skip_empty)
    }

    pub(crate) fn strm(
        input: impl FnMut(&mut [u8]) -> Result<usize> + 'a,
        invert: bool,
        skip_empty: bool,
    ) -> ChangesetIter<'a> {
        Self::with_input(Input::stream(Box::new(input)), invert, skip_empty)
    }

    /// An iterator over `changeset`, a changeset or patchset blob
    /// (`sqlite3changeset_start`).
    pub fn start(changeset: &'a [u8]) -> ChangesetIter<'a> {
        Self::blob(changeset, false, false)
    }

    /// [`start`](Self::start) with `flags` (`sqlite3changeset_start_v2`):
    /// [`CHANGESETSTART_INVERT`] iterates the changeset as if inverted —
    /// INSERT and DELETE swap, and an UPDATE's old and new values swap. A
    /// patchset cannot be inverted (the first change reports corruption).
    pub fn start_v2(changeset: &'a [u8], flags: i32) -> ChangesetIter<'a> {
        Self::blob(changeset, flags & CHANGESETSTART_INVERT != 0, false)
    }

    /// An iterator over a changeset or patchset read through `input`
    /// (`sqlite3changeset_start_strm`): `input` fills the slice it is given
    /// (of the [streaming chunk size](super::config_strm_size)) with up to
    /// that many bytes and returns the count, 0 at the end of the input.
    pub fn start_strm(input: impl FnMut(&mut [u8]) -> Result<usize> + 'a) -> ChangesetIter<'a> {
        Self::strm(input, false, false)
    }

    /// [`start_strm`](Self::start_strm) with `flags`
    /// (`sqlite3changeset_start_v2_strm`), as [`start_v2`](Self::start_v2).
    pub fn start_v2_strm(
        input: impl FnMut(&mut [u8]) -> Result<usize> + 'a,
        flags: i32,
    ) -> ChangesetIter<'a> {
        Self::strm(input, flags & CHANGESETSTART_INVERT != 0, false)
    }

    /// Record `e` as the sticky error and return it.
    fn fail(&mut self, e: Error) -> Error {
        self.rc = Some(e.clone());
        e
    }

    fn buffer(&mut self, n: usize) -> Result<()> {
        match self.input.buffer(n) {
            Ok(()) => Ok(()),
            Err(e) => Err(self.fail(e)),
        }
    }

    /// `sessionChangesetBufferTblhdr`: buffer the table header after its
    /// `'T'`/`'P'` byte; returns its size.
    pub(crate) fn buffer_tblhdr(input: &mut Input<'_>) -> Result<usize> {
        input.buffer(9)?;
        let next = input.next;
        let nbuf = input.n_data().saturating_sub(next);
        let (ncol, mut nread) = varint_get_safe(&input.data()[next.min(input.n_data())..], nbuf);
        if !(0..=65536).contains(&ncol) {
            return Err(corrupt());
        }
        input.buffer(nread + ncol as usize + 100)?;
        nread += ncol as usize;
        loop {
            while input.next + nread < input.n_data() && input.byte(input.next + nread) != 0 {
                nread += 1;
            }
            if input.next + nread < input.n_data() {
                break;
            }
            input.buffer(nread + 100)?;
            if input.next + nread >= input.n_data() {
                return Err(corrupt());
            }
        }
        Ok(nread + 1)
    }

    /// `sessionChangesetReadTblhdr`.
    fn read_tblhdr(&mut self) -> Result<()> {
        let mut ncopy = match Self::buffer_tblhdr(&mut self.input) {
            Ok(n) => n,
            Err(e) => return Err(self.fail(e)),
        };
        let next = self.input.next;
        let (ncol, nvar) = varint_get(&self.input.data()[next..]);
        if ncol <= 0 {
            return Err(self.fail(corrupt()));
        }
        let ncol = ncol as usize;
        ncopy -= nvar;
        self.input.next += nvar;
        let start = self.input.next;
        let hdr = &self.input.data()[start..start + ncopy];
        self.abpk = hdr[..ncol].to_vec();
        // The name runs to the NUL (the last byte of the header).
        self.tab = Some(hdr[ncol..ncopy - 1].to_vec());
        self.ncol = ncol;
        self.vals = alloc::vec![None; ncol * 2];
        self.input.next += ncopy;
        Ok(())
    }

    /// `sessionChangesetBufferRecord`: buffer a record of `ncol` fields at
    /// the read position; returns its size.
    pub(crate) fn buffer_record(input: &mut Input<'_>, ncol: usize) -> Result<usize> {
        let mut nbyte: usize = 0;
        for _ in 0..ncol {
            input.buffer(nbyte + 10)?;
            if input.next + nbyte >= input.n_data() {
                return Err(corrupt());
            }
            let ty = input.byte(input.next + nbyte);
            nbyte += 1;
            match ty {
                3 | 4 => {
                    let at = input.next + nbyte;
                    let nrem = input.n_data() - at;
                    let (n, k) = varint_get_safe(&input.data()[at..], nrem);
                    nbyte += k + n as usize;
                    input.buffer(nbyte)?;
                }
                1 | 2 => nbyte += 8,
                0 | 5 => {}
                _ => return Err(corrupt()),
            }
            if input.next + nbyte > input.n_data() {
                return Err(corrupt());
            }
        }
        Ok(nbyte)
    }

    /// `sessionReadRecord` into `vals[off..off + ncol]` (only the PK fields
    /// when `pk_only`); returns whether the record was empty.
    fn read_record(&mut self, off: usize, pk_only: bool) -> Result<bool> {
        let ncol = self.ncol;
        let abpk = if pk_only { Some(&self.abpk[..]) } else { None };
        match read_record(&mut self.input, ncol, abpk, &mut self.vals[off..off + ncol]) {
            Ok(e) => Ok(e),
            Err(e) => Err(self.fail(e)),
        }
    }

    /// `sessionChangesetNextOne`: advance one change. With `want_rec` the
    /// change's raw record is buffered and returned instead of decoded.
    pub(crate) fn next_one(
        &mut self,
        want_rec: bool,
        b_new: &mut bool,
        b_empty: &mut bool,
    ) -> Result<Step> {
        if let Some(e) = &self.rc {
            return Err(e.clone());
        }
        self.vals.fill(None);
        self.conflict = None;
        self.buffer(2)?;
        self.input.current = self.input.next;
        self.input.discard();
        if self.input.next >= self.input.n_data() {
            self.has_row = false;
            return Ok(Step::Done);
        }
        let mut op = self.input.byte(self.input.next);
        self.input.next += 1;
        while op == b'T' || op == b'P' {
            if self.tab.is_some() && self.patchset != (op == b'P') {
                return Err(self.fail(corrupt()));
            }
            *b_new = true;
            self.patchset = op == b'P';
            self.read_tblhdr()?;
            self.buffer(2)?;
            self.input.current = self.input.next;
            if self.input.next >= self.input.n_data() {
                self.has_row = false;
                return Ok(Step::Done);
            }
            op = self.input.byte(self.input.next);
            self.input.next += 1;
        }
        if self.tab.is_none() || (self.patchset && self.invert) {
            return Err(self.fail(corrupt()));
        }
        if !matches!(op, OP_UPDATE | OP_DELETE | OP_INSERT)
            || self.input.next >= self.input.n_data()
        {
            return Err(self.fail(corrupt()));
        }
        self.op = op;
        self.indirect = self.input.byte(self.input.next);
        self.input.next += 1;
        self.has_row = true;
        let ncol = self.ncol;

        if want_rec {
            let nval = if !self.patchset && op == OP_UPDATE {
                ncol * 2
            } else if self.patchset && op == OP_DELETE {
                self.abpk.iter().filter(|b| **b != 0).count()
            } else {
                ncol
            };
            let n = match Self::buffer_record(&mut self.input, nval) {
                Ok(n) => n,
                Err(e) => return Err(self.fail(e)),
            };
            let pos = self.input.base + self.input.next;
            self.input.next += n;
            return Ok(Step::Row(Some((pos, n))));
        }

        let (old_off, new_off) = if self.invert { (ncol, 0) } else { (0, ncol) };
        if op != OP_INSERT && (!self.patchset || op == OP_DELETE) {
            self.read_record(old_off, self.patchset)?;
        }
        if op != OP_DELETE {
            *b_empty = self.read_record(new_off, false)?;
            if op == OP_INSERT
                && self.vals[new_off..new_off + ncol]
                    .iter()
                    .any(Option::is_none)
            {
                return Err(self.fail(corrupt()));
            }
        }
        if (self.patchset || self.invert) && op == OP_UPDATE {
            // The PK fields are in new.*; move them to old.*.
            for i in 0..ncol {
                if self.abpk[i] != 0 {
                    self.vals[i] = self.vals[i + ncol].take();
                    if self.vals[i].is_none() {
                        return Err(self.fail(corrupt()));
                    }
                }
            }
        } else if self.invert {
            if self.op == OP_INSERT {
                self.op = OP_DELETE;
            } else if self.op == OP_DELETE {
                self.op = OP_INSERT;
            }
        }
        if !self.patchset && self.op == OP_UPDATE {
            for i in 0..ncol {
                if self.abpk[i] != 0 && self.vals[i].is_none() {
                    return Err(self.fail(corrupt()));
                }
                if self.abpk[i] == 0 && self.vals[i + ncol].is_none() {
                    self.vals[i] = None;
                }
            }
        }
        Ok(Step::Row(None))
    }

    /// `sessionChangesetNext`: [`next_one`](Self::next_one), skipping
    /// no-op UPDATEs when configured to.
    pub(crate) fn next_inner(&mut self, want_rec: bool, b_new: &mut bool) -> Result<Step> {
        loop {
            let mut empty = false;
            let step = self.next_one(want_rec, b_new, &mut empty)?;
            if matches!(step, Step::Row(_)) && self.skip_empty && empty {
                continue;
            }
            return Ok(step);
        }
    }

    /// Advance to the next change (`sqlite3changeset_next`): `true` when
    /// there is one, `false` at the end.
    ///
    /// # Errors
    /// [`Error::Corrupt`] for a malformed changeset, or any error the input
    /// callback returns; the iterator then stays in error.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<bool> {
        if self.fk.is_some() {
            return Err(misuse());
        }
        let mut b_new = false;
        Ok(matches!(self.next_inner(false, &mut b_new)?, Step::Row(_)))
    }

    /// The raw bytes of a record field position from [`next_one`](Self::next_one).
    pub(crate) fn raw(&self, pos: usize, len: usize) -> &[u8] {
        let at = pos - self.input.base;
        &self.input.data()[at..at + len]
    }

    /// The current change's record bytes (after its op and indirect
    /// bytes), as SQLite's `aData[iCurrent+2 .. iNext]`.
    pub(crate) fn current_record(&self) -> &[u8] {
        &self.input.data()[self.input.current + 2..self.input.next]
    }

    /// The current table's name, as bytes.
    pub(crate) fn tab_bytes(&self) -> &[u8] {
        self.tab.as_deref().unwrap_or(&[])
    }

    /// What the current change is (`sqlite3changeset_op`).
    ///
    /// # Errors
    /// `SQLITE_MISUSE` when the iterator is not on a change.
    pub fn op(&self) -> Result<ChangeInfo<'_>> {
        if !self.has_row {
            return Err(misuse());
        }
        let table = core::str::from_utf8(self.tab_bytes()).unwrap_or("");
        Ok(ChangeInfo {
            table,
            column_count: self.ncol,
            op: op_of(self.op),
            indirect: self.indirect != 0,
        })
    }

    /// The table's primary-key flags (`sqlite3changeset_pk`): one byte per
    /// column, non-zero for a primary-key column.
    pub fn pk(&self) -> &[u8] {
        &self.abpk
    }

    fn field(&self, f: Option<Field>) -> Result<Option<ValueRef<'_>>> {
        let Some(f) = f else { return Ok(None) };
        let b = if (1..=4).contains(&f.ty) {
            self.raw(f.pos, f.len)
        } else {
            &[]
        };
        Ok(Some(match f.ty {
            1 => ValueRef::Integer(get_i64(b)),
            2 => ValueRef::Real(f64::from_bits(get_i64(b) as u64)),
            3 => ValueRef::Text(core::str::from_utf8(b).map_err(|_| {
                Error::Error(String::from(
                    "changeset text is not UTF-8: read it with old_value/new_value",
                ))
            })?),
            4 => ValueRef::Blob(b),
            _ => ValueRef::Null,
        }))
    }

    fn field_owned(&self, f: Option<Field>) -> Option<Value> {
        let f = f?;
        let b = if (1..=4).contains(&f.ty) {
            self.raw(f.pos, f.len)
        } else {
            &[]
        };
        Some(match f.ty {
            1 => Value::Integer(get_i64(b)),
            2 => Value::Real(f64::from_bits(get_i64(b) as u64)),
            3 => Value::Text(crate::value::Text::from_bytes(b.to_vec())),
            4 => Value::Blob(b.to_vec()),
            _ => Value::Null,
        })
    }

    fn check_col(&self, i: usize) -> Result<()> {
        if i >= self.ncol {
            return Err(range());
        }
        Ok(())
    }

    fn old_field(&self, i: usize) -> Result<Option<Field>> {
        if !self.has_row || (self.op != OP_UPDATE && self.op != OP_DELETE) {
            return Err(misuse());
        }
        self.check_col(i)?;
        Ok(self.vals[i])
    }

    fn new_field(&self, i: usize) -> Result<Option<Field>> {
        if !self.has_row || (self.op != OP_UPDATE && self.op != OP_INSERT) {
            return Err(misuse());
        }
        self.check_col(i)?;
        Ok(self.vals[self.ncol + i])
    }

    /// Column `i` of the change's old.* record (`sqlite3changeset_old`),
    /// borrowed from the input; `None` when the record leaves it undefined
    /// (an UPDATE's unchanged, non-key column, or a patchset's).
    ///
    /// # Errors
    /// `SQLITE_MISUSE` unless the change is an UPDATE or DELETE;
    /// `SQLITE_RANGE` for a column out of range; an error for text that is
    /// not UTF-8 (which [`old_value`](Self::old_value) reads).
    pub fn old(&self, i: usize) -> Result<Option<ValueRef<'_>>> {
        let f = self.old_field(i)?;
        self.field(f)
    }

    /// Column `i` of the change's new.* record (`sqlite3changeset_new`),
    /// borrowed from the input; `None` when undefined (an UPDATE's
    /// unchanged column).
    ///
    /// # Errors
    /// `SQLITE_MISUSE` unless the change is an UPDATE or INSERT; otherwise
    /// as [`old`](Self::old).
    #[allow(clippy::new_ret_no_self)]
    pub fn new(&self, i: usize) -> Result<Option<ValueRef<'_>>> {
        let f = self.new_field(i)?;
        self.field(f)
    }

    /// [`old`](Self::old) as an owned value (byte-exact for any text).
    ///
    /// # Errors
    /// As [`old`](Self::old), bar the UTF-8 one.
    pub fn old_value(&self, i: usize) -> Result<Option<Value>> {
        Ok(self.field_owned(self.old_field(i)?))
    }

    /// [`new`](Self::new) as an owned value (byte-exact for any text).
    ///
    /// # Errors
    /// As [`new`](Self::new), bar the UTF-8 one.
    pub fn new_value(&self, i: usize) -> Result<Option<Value>> {
        Ok(self.field_owned(self.new_field(i)?))
    }

    /// Column `i` of the row in the database that conflicts with the
    /// change (`sqlite3changeset_conflict`). Only inside a conflict
    /// handler called for a `Data` or `Conflict` conflict.
    ///
    /// # Errors
    /// `SQLITE_MISUSE` elsewhere; `SQLITE_RANGE` for a column out of range.
    pub fn conflict(&self, i: usize) -> Result<&Value> {
        let Some(row) = &self.conflict else {
            return Err(misuse());
        };
        self.check_col(i)?;
        row.get(i).ok_or_else(range)
    }

    /// The number of foreign-key violations left in the database
    /// (`sqlite3changeset_fk_conflicts`). Only inside a conflict handler
    /// called for a `ForeignKey` conflict.
    ///
    /// # Errors
    /// `SQLITE_MISUSE` elsewhere.
    pub fn fk_conflicts(&self) -> Result<i32> {
        self.fk.ok_or_else(misuse)
    }

    /// End the iteration (`sqlite3changeset_finalize`): the error that
    /// stopped it, if one did.
    ///
    /// # Errors
    /// The iterator's sticky error.
    pub fn finalize(self) -> Result<()> {
        match self.rc {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// `sessionRetryIterInit`: an iterator over a buffer of changes (no
    /// table header) to `tab`, for the apply's constraint retries.
    pub(crate) fn retry(
        buf: &'a [u8],
        patchset: bool,
        invert: bool,
        tab: &[u8],
        ncol: usize,
        abpk: &[u8],
    ) -> ChangesetIter<'a> {
        let mut it = ChangesetIter::blob(buf, invert, true);
        it.patchset = patchset;
        it.tab = Some(tab.to_vec());
        it.ncol = ncol;
        it.abpk = abpk[..ncol.min(abpk.len())].to_vec();
        it.abpk.resize(ncol, 0);
        it.vals = alloc::vec![None; ncol * 2];
        it
    }

    /// The raw bytes of the current change, op byte included
    /// (`aData[iCurrent .. iNext]`).
    pub(crate) fn current_change(&self) -> &[u8] {
        &self.input.data()[self.input.current..self.input.next]
    }

    /// An iterator for the `ForeignKey` conflict call: no change, `n`
    /// violations.
    pub(crate) fn fk_view(n: i32) -> ChangesetIter<'static> {
        let mut it = ChangesetIter::blob(&[], false, false);
        it.fk = Some(n);
        it
    }
}

/// `sessionReadRecord`: read a record of `ncol` fields (only the PK fields
/// when `abpk` is given) into `out`; returns whether every field was
/// undefined.
pub(crate) fn read_record(
    input: &mut Input<'_>,
    ncol: usize,
    abpk: Option<&[u8]>,
    out: &mut [Option<Field>],
) -> Result<bool> {
    let mut empty = true;
    for (i, slot) in out.iter_mut().enumerate().take(ncol) {
        if abpk.is_some_and(|pk| pk[i] == 0) {
            continue;
        }
        input.buffer(9)?;
        if input.next >= input.n_data() {
            return Err(corrupt());
        }
        let ty = input.byte(input.next);
        input.next += 1;
        if ty == 0 {
            continue;
        }
        empty = false;
        // Any type byte but the four with a payload reads as NULL.
        let mut field = Field {
            ty: 5,
            pos: 0,
            len: 0,
        };
        match ty {
            3 | 4 => {
                let at = input.next;
                let nrem = input.n_data() - at;
                let (n, k) = varint_get_safe(&input.data()[at..], nrem);
                input.next += k;
                input.buffer(n as usize)?;
                let n = n as usize;
                if input.next > input.n_data() || n > input.n_data() - input.next {
                    return Err(corrupt());
                }
                field = Field {
                    ty,
                    pos: input.base + input.next,
                    len: n,
                };
                input.next += n;
            }
            1 | 2 => {
                if input.n_data() - input.next < 8 {
                    return Err(corrupt());
                }
                field = Field {
                    ty,
                    pos: input.base + input.next,
                    len: 8,
                };
                input.next += 8;
            }
            _ => {}
        }
        *slot = Some(field);
    }
    Ok(empty)
}

/// Append the serialized form of a field read by [`read_record`]
/// (`sessionAppendValue`; undefined is 0x00).
pub(crate) fn append_field(out: &mut Vec<u8>, input: &Input<'_>, f: Option<Field>) {
    let Some(f) = f else {
        out.push(0);
        return;
    };
    out.push(f.ty);
    if !(1..=4).contains(&f.ty) {
        return;
    }
    let at = f.pos - input.base;
    let b = &input.data()[at..at + f.len];
    if f.ty == 3 || f.ty == 4 {
        super::append_varint(out, f.len as u64);
    }
    out.extend_from_slice(b);
}

/// The public op of an `SQLITE_*` op code.
pub(crate) fn op_of(op: u8) -> ChangeOp {
    match op {
        OP_INSERT => ChangeOp::Insert,
        OP_DELETE => ChangeOp::Delete,
        _ => ChangeOp::Update,
    }
}
