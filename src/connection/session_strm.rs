//! The streaming forms of the session interfaces on a [`Connection`]:
//! `sqlite3session_changeset_strm`, `sqlite3session_patchset_strm` and
//! `sqlite3changeset_apply_strm` / `_v2_strm`.
//!
//! Output is handed to an `xOutput`-like callback in pieces, at the same
//! change boundaries SQLite flushes at (see
//! [`config_strm_size`](crate::session::config_strm_size)); input is pulled
//! through an `xInput`-like callback that fills the slice it is given and
//! returns the byte count, 0 at the end.

use super::Connection;
use super::session_apply::{Filter, default_conflict};
use crate::error::{Error, Result};
use crate::session::{
    ChangesetIter, ConflictAction, ConflictType, Session, StrmOut, serialize_impl,
};
use alloc::string::String;
use alloc::vec::Vec;

impl Connection {
    /// [`session_changeset`](Self::session_changeset) streaming
    /// (`sqlite3session_changeset_strm`): the changeset is passed to `output`
    /// in pieces — each time a change leaves more than the
    /// [streaming chunk size](crate::session::config_strm_size) buffered, then
    /// the rest. The pieces put together equal
    /// [`session_changeset`](Self::session_changeset)'s blob.
    ///
    /// # Errors
    /// As [`session_changeset`](Self::session_changeset), and any error
    /// `output` returns, which ends the output.
    pub fn session_changeset_strm(
        &self,
        session: &Session,
        output: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.session_strm(session, false, output)
    }

    /// [`session_patchset`](Self::session_patchset) streaming
    /// (`sqlite3session_patchset_strm`), in pieces as
    /// [`session_changeset_strm`](Self::session_changeset_strm).
    ///
    /// # Errors
    /// As [`session_changeset_strm`](Self::session_changeset_strm).
    pub fn session_patchset_strm(
        &self,
        session: &Session,
        output: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.session_strm(session, true, output)
    }

    fn session_strm(
        &self,
        session: &Session,
        patchset: bool,
        mut output: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<()> {
        self.session_generate(session, patchset, Some(&mut output))
            .map(drop)
    }

    /// `sessionGenerateChangeset`: the changeset or patchset of `session`,
    /// whole or through `sink`.
    pub(crate) fn session_generate(
        &self,
        session: &Session,
        patchset: bool,
        sink: Option<crate::session::OutputFn<'_>>,
    ) -> Result<Vec<u8>> {
        let state = session.state.borrow();
        let mut err: Option<Error> = None;
        let db = String::from(state.db());
        let mut strm = match sink {
            Some(s) => StrmOut::stream(s),
            None => StrmOut::buffer(),
        };
        let r = serialize_impl(
            &state,
            patchset,
            |table, rowid, pk| match self.session_read_row(&db, table, rowid, pk) {
                Ok(row) => row,
                Err(e) => {
                    err.get_or_insert(e);
                    None
                }
            },
            &mut strm,
        );
        match err {
            Some(e) => Err(e),
            None => r,
        }
    }

    /// [`changeset_apply`](Self::changeset_apply) of a changeset or patchset
    /// read through `input` (`sqlite3changeset_apply_strm`): `input` fills the
    /// slice it is given (of the
    /// [streaming chunk size](crate::session::config_strm_size)) with up to
    /// that many bytes and returns the count, 0 at the end of the input. Any
    /// read size, down to a byte at a time, is accepted.
    ///
    /// # Errors
    /// As [`changeset_apply`](Self::changeset_apply), and any error `input`
    /// returns (nothing is applied then).
    pub fn changeset_apply_strm(
        &mut self,
        input: impl FnMut(&mut [u8]) -> Result<usize>,
    ) -> Result<()> {
        self.changeset_apply_with_strm(input, default_conflict)
    }

    /// [`changeset_apply_with`](Self::changeset_apply_with) of a changeset
    /// read through `input`, as
    /// [`changeset_apply_strm`](Self::changeset_apply_strm).
    ///
    /// # Errors
    /// As [`changeset_apply_with`](Self::changeset_apply_with), and any error
    /// `input` returns.
    pub fn changeset_apply_with_strm(
        &mut self,
        input: impl FnMut(&mut [u8]) -> Result<usize>,
        mut on_conflict: impl FnMut(ConflictType) -> ConflictAction,
    ) -> Result<()> {
        let it = ChangesetIter::strm(input, false, true);
        self.session_apply(it, Filter::None, &mut |t, _| on_conflict(t), false, 0)
            .map(drop)
    }

    /// [`changeset_apply_rebase`](Self::changeset_apply_rebase) of a
    /// changeset read through `input` (`sqlite3changeset_apply_v2_strm` with
    /// a rebase buffer), as
    /// [`changeset_apply_strm`](Self::changeset_apply_strm).
    ///
    /// # Errors
    /// As [`changeset_apply_rebase`](Self::changeset_apply_rebase), and any
    /// error `input` returns.
    pub fn changeset_apply_rebase_strm(
        &mut self,
        input: impl FnMut(&mut [u8]) -> Result<usize>,
        mut on_conflict: impl FnMut(ConflictType) -> ConflictAction,
    ) -> Result<Vec<u8>> {
        let it = ChangesetIter::strm(input, false, true);
        self.session_apply(it, Filter::None, &mut |t, _| on_conflict(t), true, 0)
    }
}
