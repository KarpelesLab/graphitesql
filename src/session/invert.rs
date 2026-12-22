//! `sqlite3changeset_invert` / `_invert_strm` (`sessionChangesetInvert`),
//! reading the input as it goes, as SQLite does.

// A port of C code that walks parallel arrays by index.
#![allow(clippy::needless_range_loop)]

use alloc::vec::Vec;

use super::input::{Input, varint_get};
use super::iter::{ChangesetIter, Field, append_field, corrupt, read_record};
use super::{OP_DELETE, OP_INSERT, OP_UPDATE, StrmOut, strm_chunk_size};
use crate::error::Result;

/// `sessionChangesetInvert`: a streaming output is flushed after each
/// record that leaves at least the chunk size buffered.
pub(crate) fn invert_input(input: &mut Input<'_>, strm: &mut StrmOut<'_>) -> Result<Vec<u8>> {
    let chunk = strm_chunk_size();
    let mut ncol = 0usize;
    let mut abpk: Vec<u8> = Vec::new();
    let mut vals: Vec<Option<Field>> = Vec::new();
    loop {
        input.buffer(2)?;
        if input.next + 1 >= input.n_data() {
            if input.next != input.n_data() {
                return Err(corrupt());
            }
            break;
        }
        let ty = input.byte(input.next);
        match ty {
            b'T' => {
                input.next += 1;
                let nbyte = ChangesetIter::buffer_tblhdr(input)?;
                let at = input.next;
                let (n, nvar) = varint_get(&input.data()[at..]);
                ncol = n as usize;
                let pk_end = (at + nvar + ncol).min(input.n_data());
                abpk = input.data()[(at + nvar).min(pk_end)..pk_end].to_vec();
                abpk.resize(ncol, 0);
                strm.buf.push(ty);
                strm.buf.extend_from_slice(&input.data()[at..at + nbyte]);
                input.next += nbyte;
                vals.clear();
            }
            OP_INSERT | OP_DELETE => {
                let indirect = input.byte(input.next + 1);
                let ty2 = if ty == OP_DELETE {
                    OP_INSERT
                } else {
                    OP_DELETE
                };
                input.next += 2;
                let nbyte = ChangesetIter::buffer_record(input, ncol)?;
                strm.buf.push(ty2);
                strm.buf.push(indirect);
                let at = input.next;
                strm.buf.extend_from_slice(&input.data()[at..at + nbyte]);
                input.next += nbyte;
            }
            OP_UPDATE => {
                if vals.is_empty() {
                    vals = alloc::vec![None; ncol * 2];
                }
                strm.buf.push(ty);
                strm.buf.push(input.byte(input.next + 1));
                input.next += 2;
                read_record(input, ncol, None, &mut vals[..ncol])?;
                read_record(input, ncol, None, &mut vals[ncol..])?;
                // New old.*: the PK from old.*, the rest from new.*.
                for i in 0..ncol {
                    let f = vals[i + if abpk[i] != 0 { 0 } else { ncol }];
                    append_field(&mut strm.buf, input, f);
                }
                // New new.*: old.* with the PK undefined.
                for i in 0..ncol {
                    let f = if abpk[i] != 0 { None } else { vals[i] };
                    append_field(&mut strm.buf, input, f);
                }
                vals.fill(None);
            }
            _ => return Err(corrupt()),
        }
        let full = strm.buf.len() >= chunk;
        strm.flush_if(full)?;
    }
    strm.finish()
}
