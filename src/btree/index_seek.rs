//! Positioned index b-tree lookups: equality-prefix and range seeks.
//!
//! Each lookup positions an [`IndexCursor`] at the first qualifying entry with
//! a binary search per page (like SQLite's `sqlite3BtreeIndexMoveto`), then
//! steps forward in key order until the upper bound is passed. Keys are
//! compared against the encoded records in place
//! ([`cmp_key_to_record`]), so entries are only decoded when the caller wants
//! the full record.

use super::cursor::IndexCursor;
use crate::error::Result;
use crate::format::record::{cmp_key_to_record, decode_record, record_trailing_rowid};
use crate::pager::PageSource;
use crate::value::{Collation, Value};
use alloc::vec::Vec;
use core::cmp::Ordering;

/// Find the rowids of all index entries whose leading columns equal `key`
/// (an equality-prefix lookup), in index order. The index record is
/// `(indexed cols…, rowid)`, so the trailing rowid is returned for each match.
pub fn index_seek_rowids(
    src: &dyn PageSource,
    root: u32,
    key: &[Value],
    colls: &[Collation],
    descs: &[bool],
) -> Result<Vec<i64>> {
    index_range_rowids(
        src,
        root,
        Some((key, true)),
        Some((key, true)),
        colls,
        descs,
    )
}

/// Like [`index_seek_rowids`], but returns the full decoded *records* of the
/// matching entries — what a `WITHOUT ROWID` table's clustered b-tree needs.
pub fn index_seek_records(
    src: &dyn PageSource,
    root: u32,
    key: &[Value],
    colls: &[Collation],
    descs: &[bool],
) -> Result<Vec<Vec<Value>>> {
    index_range_records(
        src,
        root,
        Some((key, true)),
        Some((key, true)),
        colls,
        descs,
    )
}

/// Range variant of [`index_seek_rowids`]: the rowids of every index entry
/// whose leading column(s) fall within the bounds, in index order.
/// `lower`/`upper` are optional `(key_prefix, inclusive)` constraints in
/// stored-key order (a `DESC` column, flagged in `descs`, has its value order
/// reversed, so callers building bounds in value space must swap them).
pub fn index_range_rowids(
    src: &dyn PageSource,
    root: u32,
    lower: Option<(&[Value], bool)>,
    upper: Option<(&[Value], bool)>,
    colls: &[Collation],
    descs: &[bool],
) -> Result<Vec<i64>> {
    let mut out = Vec::new();
    range_walk(src, root, lower, upper, colls, descs, &mut |rec| {
        out.push(record_trailing_rowid(rec)?);
        Ok(())
    })?;
    Ok(out)
}

/// Record-returning variant of [`index_range_rowids`] — for a `WITHOUT ROWID`
/// table's clustered b-tree, whose entries are the rows.
pub fn index_range_records(
    src: &dyn PageSource,
    root: u32,
    lower: Option<(&[Value], bool)>,
    upper: Option<(&[Value], bool)>,
    colls: &[Collation],
    descs: &[bool],
) -> Result<Vec<Vec<Value>>> {
    let enc = src.header().text_encoding;
    let mut out = Vec::new();
    range_walk(src, root, lower, upper, colls, descs, &mut |rec| {
        out.push(decode_record(rec, enc)?);
        Ok(())
    })?;
    Ok(out)
}

/// Seek to the first entry at or past `lower`, then hand each entry's encoded
/// record to `visit` in key order until one lies beyond `upper`.
fn range_walk(
    src: &dyn PageSource,
    root: u32,
    lower: Option<(&[Value], bool)>,
    upper: Option<(&[Value], bool)>,
    colls: &[Collation],
    descs: &[bool],
    visit: &mut dyn FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let enc = src.header().text_encoding;
    let mut cur = IndexCursor::new(src, root);
    if let Some((lk, inc)) = lower {
        // An entry is "before" the range when the lower key sorts above it
        // (or equals it, for an exclusive bound).
        cur.seek(|rec| {
            Ok(match cmp_key_to_record(lk, rec, colls, descs, enc)? {
                Ordering::Greater => true,
                Ordering::Equal => !inc,
                Ordering::Less => false,
            })
        })?;
    }
    while let Some(rec) = cur.next_ref()? {
        if let Some((uk, inc)) = upper {
            match cmp_key_to_record(uk, &rec, colls, descs, enc)? {
                Ordering::Less => break,
                Ordering::Equal if !inc => break,
                _ => {}
            }
        }
        visit(&rec)?;
    }
    Ok(())
}
