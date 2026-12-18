//! Raw DEFLATE (RFC 1951) compression and decompression, the zlib wrapper
//! (RFC 1950) and the CRC-32 / Adler-32 checksums.
//!
//! The compressor is a faithful port of zlib 1.3's `deflate.c` (`fill_window`,
//! the hash chains, `longest_match`, `deflate_stored` / `deflate_fast` /
//! `deflate_slow`) and `trees.c` (Huffman tree construction with zlib's exact
//! tie-breaking, `_tr_flush_block`'s stored / static / dynamic block choice and
//! the bit buffer), for the default parameters (32 KiB window, `memLevel` 8,
//! `Z_DEFAULT_STRATEGY`). For a whole input compressed in one `deflate(...,
//! Z_FINISH)` call — what zlib's `compress()` and SQLite's `zipfile` and
//! `sqlar` extensions do — the output is byte-identical to zlib's at every
//! level 0..=9.
//!
//! The decompressor accepts any valid DEFLATE stream and rejects the same
//! malformed ones zlib's `inflate()` does.
//!
//! Pure `core` + `alloc`, no `unsafe`, no dependencies.

mod checksum;
mod compress;
mod inflate;
mod trees;

pub use checksum::{adler32, crc32};
pub use compress::{compress, compress_bound, deflate_bound, deflate_raw};
pub use inflate::{inflate_raw, uncompress};

/// zlib's `Z_OK`.
pub const Z_OK: i32 = 0;
/// zlib's `Z_STREAM_END`.
pub const Z_STREAM_END: i32 = 1;
/// zlib's `Z_DATA_ERROR`: the input is not a valid stream.
pub const Z_DATA_ERROR: i32 = -3;
/// zlib's `Z_BUF_ERROR`: no progress was possible (or, for `uncompress()`,
/// the output did not fit).
pub const Z_BUF_ERROR: i32 = -5;

#[cfg(test)]
mod tests;
