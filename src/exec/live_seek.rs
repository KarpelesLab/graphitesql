//! Seek-narrowed row sources for the VDBE's single-table scan.
//!
//! The VDBE single-table path streams the whole table in rowid order and lets
//! the program's `WHERE` reject rows, so a point lookup (`WHERE a = 5`) or an
//! index equality costs a full scan. The planner's seeks (`try_index_lookup`,
//! `try_index_in`, `try_index_or`, and an INTEGER PRIMARY KEY range) find a
//! *superset* of the rows the `WHERE` can accept. Here those candidates are
//! visited in ascending rowid order — exactly the order (and with exactly the
//! row contents) the full scan would have produced for them — so the program's
//! output is byte-identical to the full scan; only rows the `WHERE` rejects
//! anyway are skipped. Since any superset gives the same result, the access path
//! is chosen purely for cost.

use super::{Connection, InputRow, RangeBound, TableMeta, collect_range_constraints_coll};
use crate::btree::TableCursor;
use crate::error::Result;
use crate::exec::eval::Params;
use crate::sql::ast::Select;
use crate::value::Value;
use alloc::vec::Vec;

/// How the VDBE single-table scan should visit the table.
pub(super) enum LiveSource {
    /// These rows (decoded values + trailing rowid), in ascending rowid order.
    Rows(Vec<Vec<Value>>),
    /// Stream the rowid range `lo..=hi` (either end open).
    Range(Option<i64>, Option<i64>),
}

impl Connection {
    /// A narrowed row source for a rowid table `meta` (named `table_name`) under
    /// `sel`'s `WHERE`, or `None` to scan the whole table (no seek applies, or
    /// planning a seek failed — the full scan then behaves exactly as before).
    pub(super) fn live_seek_source(
        &self,
        meta: &TableMeta,
        table_name: &str,
        sel: &Select,
    ) -> Result<Option<LiveSource>> {
        if meta.without_rowid {
            return Ok(None);
        }
        let Some(where_expr) = &sel.where_clause else {
            return Ok(None);
        };
        let params = Params::default();
        // Equality / IN / OR seeks: selective by nature. Each yields a superset of
        // the matching rows (possibly read from a covering index, so only their
        // rowids are used).
        let seeks: [&dyn Fn() -> Result<Option<Vec<InputRow>>>; 3] = [
            &|| self.try_index_lookup(meta, table_name, sel, &params),
            &|| self.try_index_in(meta, table_name, sel, &params),
            &|| self.try_index_or(meta, table_name, sel, &params),
        ];
        for seek in seeks {
            match seek() {
                Ok(Some(rows)) => {
                    let mut rowids = Vec::with_capacity(rows.len());
                    for r in &rows {
                        match r.rowid {
                            Some(id) => rowids.push(id),
                            None => return Ok(None),
                        }
                    }
                    drop(rows);
                    return Ok(Some(LiveSource::Rows(self.fetch_rowids(meta, rowids)?)));
                }
                Ok(None) => {}
                Err(_) => return Ok(None),
            }
        }
        // An INTEGER PRIMARY KEY range: stream just that span of the table b-tree
        // (integer bounds only, as the tree-walker's rowid range does).
        if let Some(ipk) = meta.ipk {
            let mut ranges: alloc::collections::BTreeMap<usize, RangeBound> =
                alloc::collections::BTreeMap::new();
            collect_range_constraints_coll(where_expr, &meta.columns, &params, &mut ranges);
            if let Some(b) = ranges.get(&ipk) {
                let bound = |o: &Option<(Value, bool)>| match o {
                    None => Some(None),
                    Some((Value::Integer(i), _)) => Some(Some(*i)),
                    _ => None,
                };
                if let (Some(lo), Some(hi)) = (bound(&b.lower), bound(&b.upper)) {
                    return Ok(Some(LiveSource::Range(lo, hi)));
                }
            }
        }
        Ok(None)
    }

    /// Read the rows with the given rowids (any order, duplicates allowed) as
    /// decoded values + trailing rowid, in ascending rowid order. Consecutive
    /// rowids are reached by stepping the cursor rather than re-seeking.
    fn fetch_rowids(&self, meta: &TableMeta, mut rowids: Vec<i64>) -> Result<Vec<Vec<Value>>> {
        rowids.sort_unstable();
        rowids.dedup();
        let encoding = self.backend.source().header().text_encoding;
        let mut cur = TableCursor::new(self.backend.source(), meta.root);
        let mut out = Vec::with_capacity(rowids.len());
        let mut positioned = false;
        for rid in rowids {
            // Step forward a few entries when the next wanted rowid is close;
            // otherwise seek.
            let found;
            if positioned {
                let mut steps = 0;
                loop {
                    if !cur.is_valid() {
                        found = false;
                        break;
                    }
                    let here = cur.rowid()?;
                    if here >= rid {
                        found = here == rid;
                        break;
                    }
                    if steps == 4 {
                        found = cur.seek(rid)?;
                        break;
                    }
                    cur.next()?;
                    steps += 1;
                }
            } else {
                found = cur.seek(rid)?;
                positioned = true;
            }
            if found {
                let mut values = self.decode_full_row(meta, rid, &cur.payload()?, encoding)?;
                values.push(Value::Integer(rid));
                out.push(values);
            }
        }
        Ok(out)
    }
}

impl Connection {
    /// The covering-index analogue of `in_seek_fetch`: seek each `IN` key in a
    /// covering index and build the rows from the index records alone, in the
    /// same sorted-key order (rowids ascending within a key) the index walk
    /// yields. Rows are a superset of the matches — the caller re-applies the
    /// `WHERE`. A DESC leading key falls back to walking the whole index in key
    /// order (the key sort here is ascending; within one key the seek already
    /// returns records in tree order).
    pub(super) fn in_seek_covering(
        &self,
        meta: &TableMeta,
        root: u32,
        idx_cols: &[usize],
        colls: &[crate::value::Collation],
        descs: &[bool],
        keys: &[Vec<Value>],
    ) -> Result<Vec<InputRow>> {
        if descs.first() == Some(&true) {
            return self.covering_seek_rows(meta, root, idx_cols);
        }
        let mut keys: Vec<Vec<Value>> = keys.to_vec();
        let cmp_keys = |a: &Vec<Value>, b: &Vec<Value>| {
            for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
                let c = colls.get(i).copied().unwrap_or_default();
                let o = crate::value::cmp_values_coll(x, y, c);
                if o != core::cmp::Ordering::Equal {
                    return o;
                }
            }
            core::cmp::Ordering::Equal
        };
        keys.sort_by(cmp_keys);
        keys.dedup_by(|a, b| cmp_keys(a, b) == core::cmp::Ordering::Equal);
        let src = self.backend.source();
        let mut seen = alloc::collections::BTreeSet::new();
        let mut out = Vec::new();
        for key in &keys {
            for rec in crate::btree::index_seek_records(src, root, key, colls, descs)? {
                let rid = match rec.last() {
                    Some(Value::Integer(r)) => *r,
                    _ => return self.covering_seek_rows(meta, root, idx_cols),
                };
                if seen.insert(rid) {
                    out.push(super::covering_row(meta, idx_cols, rec)?);
                }
            }
        }
        Ok(out)
    }
}
