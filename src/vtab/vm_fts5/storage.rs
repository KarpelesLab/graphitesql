//! fts5_storage.c: the document store (`%_content`, `%_docsize`, the
//! totals record) and the glue between documents and the index.

use super::buffer::{Fts5Termset, append_varint, get_varint32};
use super::config::{
    FTS5_CONTENT_EXTERNAL, FTS5_CONTENT_NONE, FTS5_CONTENT_NORMAL, FTS5_CONTENT_UNINDEXED,
    FTS5_CURRENT_VERSION, FTS5_DETAIL_COLUMNS, FTS5_DETAIL_FULL, FTS5_DETAIL_NONE,
    FTS5_MAX_TOKEN_SIZE, Fts5Config, decode_locale_value, value_text,
};
use super::index::{Fts5Index, charlen_to_bytelen, entry_cksum};
use super::io::Fts5Io;
use super::tokenize::{FTS5_TOKEN_COLOCATED, FTS5_TOKENIZE_DOCUMENT};
use super::vtabio::{
    ContentKind, FTS5_STMT_DELETE_CONTENT, FTS5_STMT_DELETE_DOCSIZE, FTS5_STMT_INSERT_CONTENT,
    FTS5_STMT_LOOKUP, FTS5_STMT_LOOKUP_DOCSIZE, FTS5_STMT_LOOKUP2, FTS5_STMT_REPLACE_DOCSIZE,
    FTS5_STMT_SCAN, VtabIo, content_kind,
};
use super::{fts5_corrupt, sqlite_range};
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vtab::vm_internal::IgnInfo;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

/// The `apVal[]` of `xUpdate`: the values and their `sqlite3_value_nochange`
/// flags (`apVal[0]` old rowid, `apVal[1]` new rowid, then the columns).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Args<'v> {
    /// The values.
    pub vals: &'v [Value],
    /// `sqlite3_value_nochange` of each value.
    pub nochange: &'v [bool],
}

impl Args<'_> {
    fn nochange(&self, i: usize) -> bool {
        self.nochange.get(i).copied().unwrap_or(false)
    }
    fn get(&self, i: usize) -> &Value {
        self.vals.get(i).unwrap_or(&Value::Null)
    }
}

/// `struct Fts5Storage`.
#[derive(Debug, Default)]
pub(crate) struct Fts5Storage {
    /// `bTotalsValid`.
    pub b_totals_valid: bool,
    /// `nTotalRow`.
    pub n_total_row: i64,
    /// `aTotalSize`.
    pub a_total_size: Vec<i64>,
    /// `pSavedRow`: the content row (`zContentExprlist` columns) saved by
    /// `sqlite3Fts5StorageFindDeleteRow`.
    pub saved_row: Option<Vec<Value>>,
    /// `bTokenizeError`.
    pub b_tokenize_error: bool,
}

/// The text and locale to tokenize for a column value (`pText`/`pLoc`).
fn text_and_locale(
    cfg: &Fts5Config,
    v: &Value,
    allow_locale: bool,
) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>)> {
    if allow_locale && cfg.is_locale_value(v) {
        let Value::Blob(b) = v else { unreachable!() };
        let (t, l) = decode_locale_value(b)?;
        return Ok((Some(t), Some(l)));
    }
    Ok((value_text(v), None))
}

impl Fts5Storage {
    /// `sqlite3Fts5StorageOpen` (`bCreate`: the shadow tables).
    pub fn new(cfg: &Fts5Config) -> Fts5Storage {
        Fts5Storage {
            a_total_size: vec![0; cfg.n_col as usize],
            ..Default::default()
        }
    }

    /// The `bCreate` part of `sqlite3Fts5StorageOpen`.
    pub fn create(
        &mut self,
        cfg: &mut Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
    ) -> Result<()> {
        if cfg.e_content == FTS5_CONTENT_NORMAL || cfg.e_content == FTS5_CONTENT_UNINDEXED {
            let mut defn = alloc::string::String::from("id INTEGER PRIMARY KEY");
            for i in 0..cfg.n_col as usize {
                if cfg.e_content == FTS5_CONTENT_NORMAL || cfg.ab_unindexed[i] != 0 {
                    defn.push_str(&alloc::format!(", c{i}"));
                }
            }
            if cfg.b_locale && cfg.e_content == FTS5_CONTENT_NORMAL {
                for i in 0..cfg.n_col as usize {
                    if cfg.ab_unindexed[i] == 0 {
                        defn.push_str(&alloc::format!(", l{i}"));
                    }
                }
            }
            io.create_shadow_table("content", &defn, false)?;
        }
        if cfg.b_columnsize {
            let cols = if cfg.b_contentless_delete {
                "id INTEGER PRIMARY KEY, sz BLOB, origin INTEGER"
            } else {
                "id INTEGER PRIMARY KEY, sz BLOB"
            };
            io.create_shadow_table("docsize", cols, false)?;
        }
        io.create_shadow_table("config", "k PRIMARY KEY, v", true)?;
        self.config_value(cfg, idx, io, "version", None, FTS5_CURRENT_VERSION)
    }

    /// `fts5StorageLoadTotals`.
    pub fn load_totals(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        b_cache: bool,
    ) -> Result<()> {
        if !self.b_totals_valid {
            self.a_total_size.resize(cfg.n_col as usize, 0);
            self.n_total_row = idx.get_averages(cfg, io, &mut self.a_total_size)?;
            self.b_totals_valid = b_cache;
        }
        Ok(())
    }

    /// `fts5StorageSaveTotals`.
    fn save_totals(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
    ) -> Result<()> {
        let mut buf = Vec::new();
        append_varint(&mut buf, self.n_total_row);
        for i in 0..cfg.n_col as usize {
            append_varint(&mut buf, self.a_total_size[i]);
        }
        idx.set_averages(cfg, io, &buf)
    }

    /// Tokenize `text` of column `i_col` into the index
    /// (`fts5StorageInsertCallback`): the number of tokens.
    fn index_text(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        i_col: i32,
        text: Option<&[u8]>,
        locale: Option<&[u8]>,
    ) -> Result<i32> {
        let mut sz_col = 0i32;
        cfg.set_locale(locale);
        let r = cfg.tokenize(FTS5_TOKENIZE_DOCUMENT, text, &mut |tflags, tok, _, _| {
            let tok = &tok[..tok.len().min(FTS5_MAX_TOKEN_SIZE)];
            if tflags & FTS5_TOKEN_COLOCATED == 0 || sz_col == 0 {
                sz_col += 1;
            }
            idx.write(cfg, io, i_col, sz_col - 1, tok)
        });
        if r.is_err() {
            self.b_tokenize_error = true;
        }
        cfg.clear_locale();
        r.map(|_| sz_col)
    }

    /// `sqlite3Fts5StorageFindDeleteRow`.
    pub fn find_delete_row(&mut self, cfg: &Fts5Config, io: &mut VtabIo, i_del: i64) -> Result<()> {
        let ign = io.storage_stmt(cfg, FTS5_STMT_LOOKUP2)?;
        self.saved_row = if ign_no_rows(ign) {
            None
        } else {
            ign_content_row(cfg, ign, io.content_lookup(cfg, i_del)?)
        };
        Ok(())
    }

    /// `fts5StorageDeleteFromIndex`.
    fn delete_from_index(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        i_del: i64,
        ap_val: Option<&[Value]>,
        b_save_row: bool,
    ) -> Result<()> {
        let row: Vec<Value>;
        let seek: Option<&[Value]> = if ap_val.is_none() {
            if b_save_row && self.saved_row.is_some() {
                row = self.saved_row.take().expect("saved row");
            } else {
                let ign = io.storage_stmt(cfg, FTS5_STMT_LOOKUP + usize::from(b_save_row))?;
                if ign_no_rows(ign) {
                    return Ok(());
                }
                match ign_content_row(cfg, ign, io.content_lookup(cfg, i_del)?) {
                    Some(r) => row = r,
                    None => return Ok(()),
                }
            }
            Some(&row)
        } else {
            None
        };
        let n = cfg.n_col as usize;
        for i_col in 1..=n {
            if cfg.ab_unindexed[i_col - 1] != 0 {
                continue;
            }
            let v = match (seek, ap_val) {
                (Some(r), _) => r.get(i_col).cloned().unwrap_or(Value::Null),
                (None, Some(a)) => a.get(i_col - 1).cloned().unwrap_or(Value::Null),
                _ => Value::Null,
            };
            let (text, mut loc) = text_and_locale(cfg, &v, cfg.b_locale)?;
            if loc.is_none()
                && cfg.b_locale
                && let Some(r) = seek
            {
                loc = r.get(i_col + n).and_then(value_text);
            }
            let sz = self.index_text(cfg, idx, io, -1, text.as_deref(), loc.as_deref())?;
            self.a_total_size[i_col - 1] -= i64::from(sz);
            if self.a_total_size[i_col - 1] < 0 {
                return Err(fts5_corrupt());
            }
        }
        if self.n_total_row < 1 {
            return Err(fts5_corrupt());
        }
        self.n_total_row -= 1;
        if b_save_row && let Some(r) = seek {
            self.saved_row = Some(r.to_vec());
        }
        Ok(())
    }

    /// `sqlite3Fts5StorageReleaseDeleteRow`.
    pub fn release_delete_row(&mut self) {
        self.saved_row = None;
    }

    /// `sqlite3Fts5StorageTokenizeError`.
    pub fn tokenize_error(&mut self) -> bool {
        core::mem::take(&mut self.b_tokenize_error)
    }

    /// `fts5StorageContentlessDelete`.
    fn contentless_delete(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        i_del: i64,
    ) -> Result<()> {
        self.load_totals(cfg, idx, io, true)?;
        let ign = io.storage_stmt(cfg, FTS5_STMT_LOOKUP_DOCSIZE)?;
        let root = io.content_root(ContentKind::Docsize)?;
        let mut i_origin = 0i64;
        let rec = ign_docsize_rec(cfg, ign, io.read_rowid_table(root, i_del)?);
        if let Some(rec) = rec {
            let blob = match rec.get(1) {
                Some(Value::Blob(b)) => b.clone(),
                Some(Value::Text(t)) => t.as_bytes().to_vec(),
                _ => Vec::new(),
            };
            let mut a_col = vec![0i32; cfg.n_col as usize];
            if decode_size_array(&mut a_col, &blob) {
                return Err(fts5_corrupt());
            }
            for (t, c) in self.a_total_size.iter_mut().zip(&a_col) {
                *t -= i64::from(*c);
            }
            i_origin = match rec.get(2) {
                Some(Value::Integer(i)) => *i,
                _ => 0,
            };
        }
        if i_origin != 0 {
            idx.contentless_delete(cfg, io, i_origin, i_del)?;
            self.n_total_row -= 1;
        }
        Ok(())
    }

    /// `fts5StorageInsertDocsize`.
    fn insert_docsize(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        i_rowid: Option<i64>,
        buf: Option<&[u8]>,
    ) -> Result<i64> {
        let ign = io.storage_stmt(cfg, FTS5_STMT_REPLACE_DOCSIZE)?;
        if ign_does_nothing(ign) {
            return Ok(i_rowid.unwrap_or_else(|| io.last_insert_rowid()));
        }
        let root = io.content_root(ContentKind::Docsize)?;
        let mut cols = vec![buf.map_or(Value::Null, |b| Value::Blob(b.to_vec()))];
        if cfg.b_contentless_delete {
            let o = if i_rowid.is_some() {
                idx.get_origin(cfg, io)?
            } else {
                0
            };
            cols.push(if i_rowid.is_some() {
                Value::Integer(o)
            } else {
                Value::Null
            });
        }
        io.insert_rowid_table(root, i_rowid, &cols, true, "docsize")
    }

    /// `sqlite3Fts5StorageDelete`.
    pub fn delete(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        i_del: i64,
        ap_val: Option<&[Value]>,
        b_save_row: bool,
    ) -> Result<()> {
        self.load_totals(cfg, idx, io, true)?;
        idx.begin_write(cfg, io, true, i_del)?;
        if cfg.b_contentless_delete {
            self.contentless_delete(cfg, idx, io, i_del)?;
            if b_save_row && cfg.e_content == FTS5_CONTENT_UNINDEXED {
                self.find_delete_row(cfg, io, i_del)?;
            }
        } else {
            self.delete_from_index(cfg, idx, io, i_del, ap_val, b_save_row)?;
        }
        if cfg.b_columnsize {
            // (An ignored DELETE still deletes.)
            io.storage_stmt(cfg, FTS5_STMT_DELETE_DOCSIZE)?;
            let root = io.content_root(ContentKind::Docsize)?;
            io.delete_rowid_table(root, i_del)?;
        }
        if cfg.e_content == FTS5_CONTENT_NORMAL || cfg.e_content == FTS5_CONTENT_UNINDEXED {
            // (An ignored DELETE still deletes.)
            io.storage_stmt(cfg, FTS5_STMT_DELETE_CONTENT)?;
            let root = io.content_root(ContentKind::Content)?;
            io.delete_rowid_table(root, i_del)?;
        }
        Ok(())
    }

    /// `sqlite3Fts5StorageDeleteAll`.
    pub fn delete_all(
        &mut self,
        cfg: &mut Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
    ) -> Result<()> {
        self.b_totals_valid = false;
        cfg.i_cookie = idx.read_cookie(cfg, io)?;
        let r = io.roots()?;
        let _ = r;
        // DELETE FROM %_data; DELETE FROM %_idx;
        io.stmt_once(|db, name| format!("DELETE FROM '{db}'.'{name}_data'"))?;
        io.data_delete_range_raw(i64::MIN, i64::MAX)?;
        io.stmt_once(|db, name| format!("DELETE FROM '{db}'.'{name}_idx'"))?;
        clear_idx(io)?;
        if cfg.b_columnsize {
            io.stmt_once(|db, name| format!("DELETE FROM '{db}'.'{name}_docsize'"))?;
            let root = io.content_root(ContentKind::Docsize)?;
            io.clear_rowid_table(root)?;
        }
        if cfg.e_content == FTS5_CONTENT_UNINDEXED {
            io.stmt_once(|db, name| format!("DELETE FROM '{db}'.'{name}_content'"))?;
            let root = io.content_root(ContentKind::Content)?;
            io.clear_rowid_table(root)?;
        }
        cfg.i_cookie += 1;
        idx.reinit(cfg, io)?;
        self.config_value(cfg, idx, io, "version", None, FTS5_CURRENT_VERSION)
    }

    /// `sqlite3Fts5StorageRebuild`.
    pub fn rebuild(
        &mut self,
        cfg: &mut Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
    ) -> Result<()> {
        self.delete_all(cfg, idx, io)?;
        self.load_totals(cfg, idx, io, true)?;
        let cfg: &Fts5Config = cfg;
        let ign = io.storage_stmt(cfg, FTS5_STMT_SCAN)?;
        let rows = scan_ignoring(cfg, ign, io.content_scan(cfg, 0, 0, false, true)?, false);
        let n = cfg.n_col as usize;
        for row in rows {
            let i_rowid = match row.first() {
                Some(Value::Integer(i)) => *i,
                _ => 0,
            };
            let mut buf = Vec::new();
            idx.begin_write(cfg, io, false, i_rowid)?;
            for i_col in 0..n {
                let mut sz = 0;
                if cfg.ab_unindexed[i_col] == 0 {
                    let v = row.get(i_col + 1).cloned().unwrap_or(Value::Null);
                    let (text, mut loc) =
                        text_and_locale(cfg, &v, cfg.e_content == FTS5_CONTENT_EXTERNAL)?;
                    if loc.is_none()
                        && cfg.b_locale
                        && !(cfg.e_content == FTS5_CONTENT_EXTERNAL && cfg.is_locale_value(&v))
                    {
                        loc = row.get(i_col + 1 + n).and_then(value_text);
                    }
                    sz = self.index_text(
                        cfg,
                        idx,
                        io,
                        i_col as i32,
                        text.as_deref(),
                        loc.as_deref(),
                    )?;
                }
                append_varint(&mut buf, i64::from(sz));
                self.a_total_size[i_col] += i64::from(sz);
            }
            self.n_total_row += 1;
            if cfg.b_columnsize {
                self.insert_docsize(cfg, idx, io, Some(i_rowid), Some(&buf))?;
            }
        }
        self.save_totals(cfg, idx, io)
    }

    /// `sqlite3Fts5StorageOptimize`.
    pub fn optimize(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
    ) -> Result<()> {
        idx.optimize(cfg, io)
    }

    /// `sqlite3Fts5StorageMerge`.
    pub fn merge(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        n_merge: i32,
    ) -> Result<()> {
        idx.merge(cfg, io, n_merge)
    }

    /// `sqlite3Fts5StorageReset`.
    pub fn reset(&mut self, idx: &mut Fts5Index, io: &mut VtabIo) -> Result<()> {
        idx.reset(io)
    }

    /// `sqlite3Fts5StorageContentInsert`: the rowid.
    pub fn content_insert(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        b_replace: bool,
        ap: Args<'_>,
    ) -> Result<i64> {
        if cfg.e_content != FTS5_CONTENT_NORMAL && cfg.e_content != FTS5_CONTENT_UNINDEXED {
            if let Value::Integer(i) = ap.get(1) {
                return Ok(*i);
            }
            // fts5StorageNewRowid
            if !cfg.b_columnsize {
                return Err(super::sqlite_mismatch());
            }
            return self.insert_docsize(cfg, idx, io, None, None);
        }
        let ign = io.storage_stmt(cfg, FTS5_STMT_INSERT_CONTENT + usize::from(b_replace))?;
        let n = cfg.n_col as usize;
        // ?1 rowid, ?2.. columns (c*), then ?(nCol+2+i) locales.
        let mut binds: Vec<Value> = vec![Value::Null; 2 * n + 2];
        binds[0] = ap.get(1).clone();
        for i in 2..=n + 1 {
            let b_unindexed = cfg.ab_unindexed[i - 2] != 0;
            if cfg.e_content == FTS5_CONTENT_NORMAL || b_unindexed {
                let mut v = ap.get(i).clone();
                if let Some(sr) = self.saved_row.as_ref().filter(|_| ap.nochange(i)) {
                    v = sr.get(i - 1).cloned().unwrap_or(Value::Null);
                    if cfg.b_locale && !b_unindexed {
                        binds[n + i - 1] = sr.get(n + i - 1).cloned().unwrap_or(Value::Null);
                    }
                } else if cfg.is_locale_value(&v) {
                    let Value::Blob(b) = &v else { unreachable!() };
                    let (t, l) = decode_locale_value(b)?;
                    binds[i - 1] = crate::vtab::vm_fts5::vtabio::text(&t);
                    if !b_unindexed {
                        binds[n + i - 1] = crate::vtab::vm_fts5::vtabio::text(&l);
                    }
                    continue;
                }
                binds[i - 1] = v;
            }
        }
        // The record of the %_content row: c* in column order, then l*.
        let mut cols = Vec::new();
        for i in 0..n {
            if cfg.e_content == FTS5_CONTENT_NORMAL || cfg.ab_unindexed[i] != 0 {
                cols.push(binds[i + 1].clone());
            }
        }
        if cfg.b_locale && cfg.e_content == FTS5_CONTENT_NORMAL {
            for i in 0..n {
                if cfg.ab_unindexed[i] == 0 {
                    cols.push(binds[n + 1 + i].clone());
                }
            }
        }
        let rowid = match &binds[0] {
            Value::Null => None,
            Value::Integer(i) => Some(*i),
            other => {
                // The rowid alias column's affinity: an integer-valued
                // number or text becomes the rowid, anything else fails.
                let mut m = crate::vm::vdbe::mem::Mem::null();
                m.set_value(other);
                m.apply_affinity(b'D');
                if m.flags & crate::vm::vdbe::mem::MEM_INT != 0 {
                    Some(m.i)
                } else {
                    return Err(super::sqlite_mismatch());
                }
            }
        };
        // An ignored INSERT stores nothing: the new row's rowid is
        // `sqlite3_last_insert_rowid()` as it was.
        if ign_does_nothing(ign) {
            return Ok(rowid.unwrap_or_else(|| io.last_insert_rowid()));
        }
        let root = io.content_root(ContentKind::Content)?;
        io.insert_rowid_table(root, rowid, &cols, b_replace, "content")
    }

    /// `sqlite3Fts5StorageIndexInsert`.
    pub fn index_insert(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        ap: Args<'_>,
        i_rowid: i64,
    ) -> Result<()> {
        self.load_totals(cfg, idx, io, true)?;
        idx.begin_write(cfg, io, false, i_rowid)?;
        let n = cfg.n_col as usize;
        let mut buf = Vec::new();
        for i_col in 0..n {
            let mut sz = 0;
            if cfg.ab_unindexed[i_col] == 0 {
                let mut loc: Option<Vec<u8>> = None;
                let v = if let Some(sr) = self.saved_row.as_ref().filter(|_| ap.nochange(i_col + 2))
                {
                    if cfg.e_content == FTS5_CONTENT_NORMAL && cfg.b_locale {
                        loc = sr.get(i_col + 1 + n).and_then(value_text);
                    }
                    sr.get(i_col + 1).cloned().unwrap_or(Value::Null)
                } else {
                    ap.get(i_col + 2).clone()
                };
                let (text, l2) = text_and_locale(cfg, &v, cfg.b_locale)?;
                if l2.is_some() {
                    loc = l2;
                }
                sz =
                    self.index_text(cfg, idx, io, i_col as i32, text.as_deref(), loc.as_deref())?;
            }
            append_varint(&mut buf, i64::from(sz));
            self.a_total_size[i_col] += i64::from(sz);
        }
        self.n_total_row += 1;
        if cfg.b_columnsize {
            self.insert_docsize(cfg, idx, io, Some(i_rowid), Some(&buf))?;
        }
        Ok(())
    }

    /// `sqlite3Fts5StorageIntegrity`.
    pub fn integrity(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        i_arg: i32,
    ) -> Result<()> {
        let n = cfg.n_col as usize;
        let mut a_total = vec![0i64; n];
        let mut a_col_size = vec![0i32; n];
        let b_use_cksum = cfg.e_content == FTS5_CONTENT_NORMAL
            || (cfg.e_content == FTS5_CONTENT_EXTERNAL && i_arg != 0);
        let mut cksum: u64 = 0;
        if b_use_cksum {
            let ign = io.storage_stmt(cfg, FTS5_STMT_SCAN)?;
            let rows = scan_ignoring(cfg, ign, io.content_scan(cfg, 0, 0, false, true)?, false);
            for row in rows {
                let i_rowid = match row.first() {
                    Some(Value::Integer(i)) => *i,
                    _ => 0,
                };
                if cfg.b_columnsize {
                    self.docsize(cfg, io, i_rowid, &mut a_col_size)?;
                }
                let mut termset = (cfg.e_detail == FTS5_DETAIL_NONE).then(Fts5Termset::new);
                for i in 0..n {
                    if cfg.ab_unindexed[i] != 0 {
                        continue;
                    }
                    let v = row.get(i + 1).cloned().unwrap_or(Value::Null);
                    let (text, mut loc) =
                        text_and_locale(cfg, &v, cfg.e_content == FTS5_CONTENT_EXTERNAL)?;
                    if cfg.e_content == FTS5_CONTENT_NORMAL && cfg.b_locale {
                        loc = row.get(i + 1 + n).and_then(value_text);
                    }
                    if cfg.e_detail == FTS5_DETAIL_COLUMNS {
                        termset = Some(Fts5Termset::new());
                    }
                    let mut sz_col = 0i32;
                    cfg.set_locale(loc.as_deref());
                    let r = cfg.tokenize(
                        FTS5_TOKENIZE_DOCUMENT,
                        text.as_deref(),
                        &mut |tflags, tok, _, _| {
                            let tok = &tok[..tok.len().min(FTS5_MAX_TOKEN_SIZE)];
                            if tflags & FTS5_TOKEN_COLOCATED == 0 || sz_col == 0 {
                                sz_col += 1;
                            }
                            let (i_pos, i_col) = match cfg.e_detail {
                                FTS5_DETAIL_FULL => (sz_col - 1, i as i32),
                                FTS5_DETAIL_COLUMNS => (i as i32, 0),
                                _ => (0, 0),
                            };
                            let present = termset.as_mut().is_some_and(|t| t.add(0, tok));
                            if !present {
                                cksum ^= entry_cksum(i_rowid, i_col, i_pos, 0, tok);
                            }
                            for (ii, &n_char) in cfg.a_prefix.iter().enumerate() {
                                let n_byte = charlen_to_bytelen(tok, n_char) as usize;
                                if n_byte > 0 {
                                    let pre = &tok[..n_byte.min(tok.len())];
                                    let present =
                                        termset.as_mut().is_some_and(|t| t.add(ii as i32 + 1, pre));
                                    if !present {
                                        cksum ^=
                                            entry_cksum(i_rowid, i_col, i_pos, ii as i32 + 1, pre);
                                    }
                                }
                            }
                            Ok(())
                        },
                    );
                    cfg.clear_locale();
                    r?;
                    if cfg.b_columnsize && sz_col != a_col_size[i] {
                        return Err(fts5_corrupt());
                    }
                    a_total[i] += i64::from(sz_col);
                    if cfg.e_detail == FTS5_DETAIL_COLUMNS {
                        termset = None;
                    }
                }
            }
            self.load_totals(cfg, idx, io, false)?;
            for i in 0..n {
                if self.a_total_size[i] != a_total[i] {
                    return Err(fts5_corrupt());
                }
            }
            if cfg.e_content == FTS5_CONTENT_NORMAL {
                io.stmt_once(|db, name| format!("SELECT count(*) FROM '{db}'.'{name}_content'"))?;
                let n_row = io.count_rows("content")?;
                if n_row != self.n_total_row {
                    return Err(fts5_corrupt());
                }
            }
            if cfg.b_columnsize {
                io.stmt_once(|db, name| format!("SELECT count(*) FROM '{db}'.'{name}_docsize'"))?;
                let n_row = io.count_rows("docsize")?;
                if n_row != self.n_total_row {
                    return Err(fts5_corrupt());
                }
            }
        }
        idx.integrity_check(cfg, io, cksum, b_use_cksum)
    }

    /// `sqlite3Fts5StorageDocsize`.
    pub fn docsize(
        &mut self,
        cfg: &Fts5Config,
        io: &mut VtabIo,
        i_rowid: i64,
        a_col: &mut [i32],
    ) -> Result<()> {
        let ign = io.storage_stmt(cfg, FTS5_STMT_LOOKUP_DOCSIZE)?;
        let root = io.content_root(ContentKind::Docsize)?;
        let mut b_corrupt = true;
        let rec = ign_docsize_rec(cfg, ign, io.read_rowid_table(root, i_rowid)?);
        if let Some(rec) = rec {
            let blob = match rec.get(1) {
                Some(Value::Blob(b)) => b.clone(),
                Some(Value::Text(t)) => t.as_bytes().to_vec(),
                _ => Vec::new(),
            };
            if !decode_size_array(a_col, &blob) {
                b_corrupt = false;
            }
        }
        if b_corrupt {
            Err(fts5_corrupt())
        } else {
            Ok(())
        }
    }

    /// `sqlite3Fts5StorageSize`.
    pub fn size(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        i_col: i32,
    ) -> Result<i64> {
        self.load_totals(cfg, idx, io, false)?;
        if i_col < 0 {
            Ok(self.a_total_size.iter().sum())
        } else if i_col < cfg.n_col {
            Ok(self.a_total_size[i_col as usize])
        } else {
            Err(sqlite_range())
        }
    }

    /// `sqlite3Fts5StorageRowCount`.
    pub fn row_count(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
    ) -> Result<i64> {
        self.load_totals(cfg, idx, io, false)?;
        if self.n_total_row <= 0 {
            return Err(fts5_corrupt());
        }
        Ok(self.n_total_row)
    }

    /// `sqlite3Fts5StorageSync`.
    pub fn sync(
        &mut self,
        cfg: &mut Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
    ) -> Result<()> {
        idx.sync_config(cfg);
        let last = io.last_insert_rowid();
        let mut r = Ok(());
        if self.b_totals_valid {
            r = self.save_totals(cfg, idx, io);
            if r.is_ok() {
                self.b_totals_valid = false;
            }
        }
        if r.is_ok() {
            r = idx.sync(cfg, io);
        }
        io.set_last_insert_rowid(last);
        r
    }

    /// `sqlite3Fts5StorageRollback`.
    pub fn rollback(
        &mut self,
        cfg: &Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
    ) -> Result<()> {
        self.b_totals_valid = false;
        idx.rollback(cfg, io)
    }

    /// `sqlite3Fts5StorageConfigValue`.
    pub fn config_value(
        &mut self,
        cfg: &mut Fts5Config,
        idx: &mut Fts5Index,
        io: &mut VtabIo,
        z: &str,
        p_val: Option<&Value>,
        i_val: i32,
    ) -> Result<()> {
        let v = p_val.cloned().unwrap_or(Value::Integer(i64::from(i_val)));
        io.config_write(z, &v)?;
        if p_val.is_some() {
            let i_new = cfg.i_cookie + 1;
            idx.set_cookie(cfg, io, i_new)?;
            cfg.i_cookie = i_new;
        }
        Ok(())
    }
}

/// `DELETE FROM %Q.'%q_idx'`.
fn clear_idx(io: &mut VtabIo) -> Result<()> {
    io.clear_idx()
}

/// `fts5StorageDecodeSizeArray`: true on error.
pub(crate) fn decode_size_array(a_col: &mut [i32], blob: &[u8]) -> bool {
    let mut off = 0usize;
    for c in a_col.iter_mut() {
        if off >= blob.len() {
            return true;
        }
        let (v, n) = get_varint32(&blob[off..]);
        *c = v as i32;
        off += n;
    }
    off != blob.len()
}

#[allow(dead_code)]
fn _kind(cfg: &Fts5Config) -> ContentKind {
    content_kind(cfg)
}

#[allow(dead_code)]
fn _e() -> Error {
    fts5_corrupt()
}

/// A lookup by key (`WHERE id=?`) prepared with an ignored SELECT finds
/// no row. (Ignored column reads are modelled per reference: see
/// [`ign_content_row`], [`ign_docsize_rec`].)
pub(crate) fn ign_no_rows(ign: IgnInfo) -> bool {
    ign.flags & crate::vtab::vm_internal::IGN_SELECT != 0
}

/// A write prepared with its INSERT / UPDATE / DELETE ignored: it does
/// nothing.
pub(crate) fn ign_does_nothing(ign: IgnInfo) -> bool {
    ign.flags & crate::vtab::vm_internal::IGN_WRITE != 0
}

/// Which positions of the content statements' result (`zContentExprlist`,
/// `fts5ConfigMakeExprlist`) are column references (each one a
/// `SQLITE_READ` call, in order), the others `NULL` literals.
fn exprlist_reads(cfg: &Fts5Config) -> Vec<bool> {
    let n = cfg.n_col as usize;
    let mut v = vec![true];
    if cfg.e_content != FTS5_CONTENT_NONE {
        for i in 0..n {
            v.push(
                cfg.e_content == FTS5_CONTENT_EXTERNAL
                    || cfg.e_content == FTS5_CONTENT_NORMAL
                    || cfg.ab_unindexed[i] != 0,
            );
        }
    }
    if cfg.e_content == FTS5_CONTENT_NORMAL && cfg.b_locale {
        for i in 0..n {
            v.push(cfg.ab_unindexed[i] == 0);
        }
    }
    v
}

/// Null the result columns whose read `ign` ignored, `reads` telling which
/// positions are column references. Returns the number of reads of the
/// result columns (the `WHERE` clause's come after).
fn null_ignored(reads: &[bool], ign: IgnInfo, row: &mut [Value]) -> usize {
    let mut k = 0;
    for (pos, is_read) in reads.iter().enumerate() {
        if *is_read {
            if ign.read_ignored(k)
                && let Some(v) = row.get_mut(pos)
            {
                *v = Value::Null;
            }
            k += 1;
        }
    }
    k
}

/// The row a content lookup (`SELECT <exprlist> FROM <content> T WHERE
/// T.<rowid>=?`) prepared with `ign` returns: none for an ignored SELECT
/// or an ignored read of the rowid in the `WHERE` clause (it reads NULL),
/// the columns whose read was ignored NULL.
pub(crate) fn ign_content_row(
    cfg: &Fts5Config,
    ign: IgnInfo,
    row: Option<Vec<Value>>,
) -> Option<Vec<Value>> {
    if ign.flags == 0 && ign.reads == 0 {
        return row;
    }
    if ign_no_rows(ign) {
        return None;
    }
    let mut row = row?;
    let n = null_ignored(&exprlist_reads(cfg), ign, &mut row);
    if ign.read_ignored_from(n) {
        return None;
    }
    Some(row)
}

/// The rows of a content scan prepared with `ign` (`has_where`: the
/// rowid-range scans, whose `WHERE` on the rowid then finds nothing if
/// its read was ignored): see [`ign_content_row`].
pub(crate) fn scan_ignoring(
    cfg: &Fts5Config,
    ign: IgnInfo,
    rows: Vec<Vec<Value>>,
    has_where: bool,
) -> Vec<Vec<Value>> {
    if ign.flags == 0 && ign.reads == 0 {
        return rows;
    }
    if ign_no_rows(ign) {
        return Vec::new();
    }
    let reads = exprlist_reads(cfg);
    let mut out = Vec::with_capacity(rows.len());
    for mut row in rows {
        let n = null_ignored(&reads, ign, &mut row);
        if has_where && ign.read_ignored_from(n) {
            return Vec::new();
        }
        out.push(row);
    }
    out
}

/// The `%_docsize` record (`id, sz[, origin]`) a `SELECT sz[,origin] FROM
/// %_docsize WHERE id=?` prepared with `ign` reads: see
/// [`ign_content_row`].
pub(crate) fn ign_docsize_rec(
    cfg: &Fts5Config,
    ign: IgnInfo,
    rec: Option<Vec<Value>>,
) -> Option<Vec<Value>> {
    if ign.flags == 0 && ign.reads == 0 {
        return rec;
    }
    if ign_no_rows(ign) {
        return None;
    }
    let mut rec = rec?;
    let mut reads = vec![false, true];
    if cfg.b_contentless_delete {
        reads.push(true);
    }
    let n = null_ignored(&reads, ign, &mut rec);
    if ign.read_ignored_from(n) {
        return None;
    }
    Some(rec)
}
