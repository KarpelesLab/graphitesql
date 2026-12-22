//! `SessionInput`: the read side shared by every changeset consumer — a
//! whole blob, or a stream pulled through an `xInput` callback in chunks of
//! the [streaming chunk size](super::config_strm_size).
//!
//! The buffering policy is SQLite's, step for step (`sessionInputBuffer`,
//! `sessionDiscardData`), so a streaming consumer asks its callback for the
//! same number of bytes at the same moments as SQLite does: interleaved
//! with output chunks and conflict callbacks in the same order. Consumed
//! input is discarded only where SQLite discards it (a plain iterator; not
//! apply, a change group or invert, which keep what they read).

// A port of C code that walks parallel arrays by index.
#![allow(clippy::needless_range_loop)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::error::{Error, Result};

/// An `xInput` callback: fill the slice (as many bytes as it likes, up to
/// its length), return the count, 0 at the end of the input.
pub(crate) type InputFn<'a> = Box<dyn FnMut(&mut [u8]) -> Result<usize> + 'a>;

enum Src<'a> {
    Blob(&'a [u8]),
    Strm { buf: Vec<u8>, f: InputFn<'a> },
}

/// `SessionInput`. Offsets (`current`, `next`) index [`data`](Self::data);
/// [`base`](Self::base) is how many bytes were discarded before it, so
/// `base + offset` is a position in the whole input that stays valid across
/// discards.
pub(crate) struct Input<'a> {
    /// `bNoDiscard`: keep everything read (apply, change groups).
    pub(crate) no_discard: bool,
    /// `iCurrent`: start of the current change.
    pub(crate) current: usize,
    /// `iNext`: the next byte to read.
    pub(crate) next: usize,
    /// `bEof`: the callback has signalled the end (always set for a blob).
    eof: bool,
    /// Bytes discarded from the front of a stream so far.
    pub(crate) base: usize,
    src: Src<'a>,
}

impl<'a> Input<'a> {
    /// An input over a whole blob.
    pub(crate) fn blob(data: &'a [u8]) -> Input<'a> {
        Input {
            no_discard: false,
            current: 0,
            next: 0,
            eof: true,
            base: 0,
            src: Src::Blob(data),
        }
    }

    /// An input pulled through `f`.
    pub(crate) fn stream(f: InputFn<'a>) -> Input<'a> {
        Input {
            no_discard: false,
            current: 0,
            next: 0,
            eof: false,
            base: 0,
            src: Src::Strm { buf: Vec::new(), f },
        }
    }

    /// Whether the input is a stream.
    pub(crate) fn is_stream(&self) -> bool {
        matches!(self.src, Src::Strm { .. })
    }

    /// `aData`: the bytes buffered so far (from [`base`](Self::base) on).
    #[inline]
    pub(crate) fn data(&self) -> &[u8] {
        match &self.src {
            Src::Blob(d) => d,
            Src::Strm { buf, .. } => buf,
        }
    }

    /// `nData`.
    #[inline]
    pub(crate) fn n_data(&self) -> usize {
        self.data().len()
    }

    /// The byte at `i` (`aData[i]`); 0 past the end, like reading the
    /// zeroed slack of SQLite's buffer (callers check bounds first where
    /// it matters).
    #[inline]
    pub(crate) fn byte(&self, i: usize) -> u8 {
        self.data().get(i).copied().unwrap_or(0)
    }

    /// `sessionDiscardData`: drop the bytes before the current change once
    /// at least a chunk of them has piled up.
    pub(crate) fn discard(&mut self) {
        let chunk = super::strm_chunk_size();
        let current = self.current;
        if let Src::Strm { buf, .. } = &mut self.src
            && current >= chunk
        {
            buf.drain(..current);
            self.next -= current;
            self.base += current;
            self.current = 0;
        }
    }

    /// `sessionInputBuffer`: make sure `n` bytes past [`next`](Self::next)
    /// are buffered, or everything that is left. Each read asks the
    /// callback for one chunk.
    pub(crate) fn buffer(&mut self, n: usize) -> Result<()> {
        if !self.is_stream() {
            return Ok(());
        }
        while !self.eof && self.next + n >= self.n_data() {
            let chunk = super::strm_chunk_size();
            if !self.no_discard {
                self.discard();
            }
            let Src::Strm { buf, f } = &mut self.src else {
                unreachable!()
            };
            let len = buf.len();
            buf.resize(len + chunk, 0);
            let got = match f(&mut buf[len..]) {
                Ok(got) => got,
                Err(e) => {
                    buf.truncate(len);
                    return Err(e);
                }
            };
            if got > chunk {
                buf.truncate(len);
                return Err(Error::Error(String::from(
                    "changeset input callback returned more bytes than requested",
                )));
            }
            buf.truncate(len + got);
            if got == 0 {
                self.eof = true;
            }
        }
        Ok(())
    }
}

/// `sessionVarintGet` (a 32-bit SQLite varint, masked to 31 bits as the
/// session module reads them): the value and the bytes it took. Bytes past
/// the end of `a` read as zero.
pub(crate) fn varint_get(a: &[u8]) -> (i64, usize) {
    // `getVarint32`: the full varint, saturated to 0xffffffff, as an int.
    let fin = |v: u64, n: usize| {
        let v = if v > u64::from(u32::MAX) {
            u32::MAX
        } else {
            v as u32
        };
        (i64::from(v & 0x7fff_ffff), n)
    };
    let mut v: u64 = 0;
    for i in 0..9 {
        let b = a.get(i).copied().unwrap_or(0);
        if i == 8 {
            v = (v << 8) | u64::from(b);
            return fin(v, 9);
        }
        v = (v << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            return fin(v, i + 1);
        }
    }
    fin(v, 9)
}

/// `sessionVarintGetSafe`: as [`varint_get`] over at most `n` bytes
/// (missing bytes read as zero, like SQLite's zero-padded copy).
pub(crate) fn varint_get_safe(a: &[u8], n: usize) -> (i64, usize) {
    varint_get(&a[..n.min(a.len())])
}

/// `sessionVarintLen`.
#[allow(dead_code)]
pub(crate) fn varint_len(v: u64) -> usize {
    let mut n = 1;
    let mut v = v >> 7;
    while v != 0 && n < 9 {
        n += 1;
        v >>= 7;
    }
    n
}

/// `sessionSerialLen`: the size of the field starting at `a[0]`. Unknown
/// types (0x00 undefined, 0xFF replaced, NULL) are one byte.
pub(crate) fn serial_len(a: &[u8]) -> usize {
    match a.first().copied().unwrap_or(0) {
        1 | 2 => 9,
        3 | 4 => {
            let (n, v) = varint_get(a.get(1..).unwrap_or(&[]));
            v + 1 + n.max(0) as usize
        }
        _ => 1,
    }
}

/// `sessionSkipRecord`: the bytes taken by a record of `ncol` fields.
pub(crate) fn skip_record(a: &[u8], ncol: usize) -> usize {
    let mut off = 0;
    for _ in 0..ncol {
        off += serial_len(a.get(off..).unwrap_or(&[]));
    }
    off
}

/// `sessionGetI64`.
pub(crate) fn get_i64(a: &[u8]) -> i64 {
    let mut b = [0u8; 8];
    let k = a.len().min(8);
    b[..k].copy_from_slice(&a[..k]);
    i64::from_be_bytes(b)
}
