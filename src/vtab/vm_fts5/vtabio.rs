//! [`VtabIo`]: the shadow-table statements of the FTS5 port run on the
//! b-trees of the table's database, inside a module method of the VM
//! (`VtabCtx`), plus the content-table reads of fts5_storage.c.
//!
//! The shadow tables are ordinary SQLite tables; the writes here produce
//! exactly the rows the C module's statements produce (`%_data`,
//! `%_content`, `%_docsize` keep the rowid alias column as NULL in the
//! record; `%_idx` and `%_config` are WITHOUT ROWID b-trees keyed on their
//! PRIMARY KEY). An external content table (`content=…`) is read through a
//! nested statement compiled by the VM.

use super::config::{
    FTS5_CONTENT_EXTERNAL, FTS5_CONTENT_NONE, FTS5_CONTENT_NORMAL,
    FTS5_CURRENT_VERSION_SECUREDELETE, Fts5Config,
};
use super::fts5_corrupt;
use super::io::Fts5Io;
use crate::btree::{IndexCursor, TableCursor};
use crate::error::{Error, Result};
use crate::format::header::TextEncoding;
use crate::format::record::decode_record;
use crate::pager::{PageSource, WritePager};
use crate::value::{Collation, Text, Value};
use crate::vm::codegen::vtab::VtabCtx;
use crate::vtab::vm_internal::StmtSlot;
use crate::vtab::vm_shadow as sh;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// The roots of a table's shadow tables as of a schema cookie (0 for a
/// shadow table that does not exist).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Roots {
    cookie: u32,
    data: u32,
    idx: u32,
    config: u32,
    content: u32,
    docsize: u32,
}

/// The per-table cache of [`Roots`].
#[derive(Debug, Default)]
pub(crate) struct ShadowCache {
    roots: Cell<Option<Roots>>,
    /// The compiled nested statements on an external content table, by
    /// schema cookie: `(cookie, sql) -> program`.
    pub(crate) nested: RefCell<Vec<(u32, String, Rc<crate::vm::vdbe::Vdbe>)>>,
    /// The statements the C module caches on its table object (for the
    /// authorizer: see [`crate::vtab::vm_internal`]).
    pub(crate) stmts: RefCell<Fts5Stmts>,
}

/// The cached statements of an FTS5 table (`Fts5Index`'s and
/// `Fts5Storage`'s `sqlite3_stmt *` members).
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Fts5Stmts {
    /// `Fts5Index.pWriter`.
    pub writer: StmtSlot,
    /// `Fts5Index.pDeleter`.
    pub deleter: StmtSlot,
    /// `Fts5Index.pIdxWriter`.
    pub idx_writer: StmtSlot,
    /// `Fts5Index.pIdxDeleter`.
    pub idx_deleter: StmtSlot,
    /// `Fts5Index.pIdxSelect`.
    pub idx_select: StmtSlot,
    /// `Fts5Index.pIdxNextSelect`.
    pub idx_next_select: StmtSlot,
    /// `Fts5Index.pDataVersion`.
    pub data_version: StmtSlot,
    /// `Fts5Index.pDeleteFromIdx`.
    pub delete_from_idx: StmtSlot,
    /// `Fts5Index.pIdxKeyUpdate`.
    pub idx_key_update: StmtSlot,
    /// `Fts5Index.pIdxClearDlidx`.
    pub idx_clear_dlidx: StmtSlot,
    /// `Fts5Storage.aStmt[]`, by `FTS5_STMT_*`.
    pub storage: [StmtSlot; 12],
}

impl ShadowCache {
    /// Forget the cached roots (the schema of the table changed).
    pub fn reset(&self) {
        self.roots.set(None);
        self.nested.borrow_mut().clear();
    }
}

/// The text value `z`.
pub(crate) fn text(z: &[u8]) -> Value {
    Value::Text(Text::from_bytes(z.to_vec()))
}

/// Shadow-table access for one module call.
pub(crate) struct VtabIo<'c, 'a, 'e> {
    /// The module call's connection.
    pub ctx: &'c mut VtabCtx<'a, 'e>,
    /// The table's database.
    pub i_db: i32,
    /// The table name (`zName`).
    pub z_name: &'c str,
    /// The shadow-table roots.
    pub cache: &'c ShadowCache,
}

const BIN2: [Collation; 2] = [Collation::Binary, Collation::Binary];
const ASC2: [bool; 2] = [false, false];

impl<'c, 'a, 'e> VtabIo<'c, 'a, 'e> {
    /// `db->aDb[iDb]` for reading.
    pub fn src(&self) -> Result<&dyn PageSource> {
        self.ctx
            .src(self.i_db)
            .ok_or_else(|| Error::Error(format!("no such table: {}_data", self.z_name)))
    }

    /// `db->aDb[iDb]` for writing.
    pub fn wp(&mut self) -> Result<&mut WritePager> {
        self.ctx.writer(self.i_db)
    }

    fn enc(&self) -> TextEncoding {
        self.src()
            .map(|s| s.header().text_encoding)
            .unwrap_or(TextEncoding::Utf8)
    }

    /// The shadow-table roots (cached by schema cookie).
    pub fn roots(&self) -> Result<Roots> {
        let src = self.src()?;
        let cookie = src.header().schema_cookie;
        if let Some(r) = self.cache.roots.get()
            && r.cookie == cookie
        {
            return Ok(r);
        }
        let rows = sh::master_rows(src)?;
        let root = |suffix: &str| {
            sh::table_root(&rows, &format!("{}_{}", self.z_name, suffix))
                .or_else(|| index_root(&rows, &format!("{}_{}", self.z_name, suffix)))
                .unwrap_or(0)
        };
        let r = Roots {
            cookie,
            data: root("data"),
            idx: root("idx"),
            config: root("config"),
            content: root("content"),
            docsize: root("docsize"),
        };
        self.cache.roots.set(Some(r));
        Ok(r)
    }

    fn need(root: u32) -> Result<u32> {
        if root == 0 {
            Err(fts5_corrupt())
        } else {
            Ok(root)
        }
    }

    /// `pConfig->zDb`: the name of the table's database.
    pub fn z_db(&self) -> String {
        match self.ctx.db_names.get(self.i_db as usize) {
            Some(n) if !n.is_empty() => n.clone(),
            _ if self.i_db == 1 => String::from("temp"),
            _ => String::from("main"),
        }
    }

    /// Use the cached statement `slot` picks (preparing it, for the
    /// authorizer, when it is not prepared or expired); `sql` makes its
    /// text from `zDb` and `zName` quoted with `%q`.
    pub fn stmt(
        &mut self,
        slot: impl FnOnce(&mut Fts5Stmts) -> &mut StmtSlot,
        sql: impl FnOnce(&str, &str) -> String,
    ) -> Result<()> {
        let mut stmts = self.cache.stmts.borrow_mut();
        let s = slot(&mut stmts);
        let (db, name) = (self.z_db(), String::from(self.z_name));
        s.prepare(self.ctx, self.i_db, || sql(&q(&db), &q(&name)))
            .map_err(prepare_error_code)
    }

    /// The text of `Fts5Storage` statement `e_stmt` (`fts5StorageGetStmt`).
    fn storage_sql(&self, cfg: &Fts5Config, e_stmt: usize) -> String {
        let (db, name) = (q(&self.z_db()), q(self.z_name));
        // `zContent` names the table's database as the port's
        // configuration does ("main" for an attached one): use its name.
        let content = cfg.z_content.as_deref().unwrap_or("");
        let content = match content.strip_prefix(&format!("{}.", qq(&cfg.z_db))) {
            Some(rest) => format!("'{db}'.{rest}"),
            None => String::from(content),
        };
        let rid = qq(cfg.z_content_rowid.as_deref().unwrap_or("rowid"));
        let exprlist = &cfg.z_content_exprlist;
        match e_stmt {
            FTS5_STMT_SCAN_ASC => format!(
                "SELECT {exprlist} FROM {content} T WHERE T.{rid} >= ? AND T.{rid} <= ? ORDER BY T.{rid} ASC"
            ),
            FTS5_STMT_SCAN_DESC => format!(
                "SELECT {exprlist} FROM {content} T WHERE T.{rid} <= ? AND T.{rid} >= ? ORDER BY T.{rid} DESC"
            ),
            FTS5_STMT_LOOKUP | FTS5_STMT_LOOKUP2 => {
                format!("SELECT {exprlist} FROM {content} T WHERE T.{rid}=?")
            }
            FTS5_STMT_INSERT_CONTENT | FTS5_STMT_REPLACE_CONTENT => {
                let n = cfg.n_col as usize;
                let mut binds: Vec<String> = Vec::new();
                for i in 0..=n {
                    if i == 0
                        || cfg.e_content == FTS5_CONTENT_NORMAL
                        || cfg.ab_unindexed[i - 1] != 0
                    {
                        binds.push(format!("?{}", i + 1));
                    }
                }
                let mut z = binds.join(",");
                if cfg.b_locale && cfg.e_content == FTS5_CONTENT_NORMAL {
                    for i in 0..n {
                        if cfg.ab_unindexed[i] == 0 {
                            z.push_str(&format!(",?{}", n + i + 2));
                        }
                    }
                }
                let verb = if e_stmt == FTS5_STMT_INSERT_CONTENT {
                    "INSERT"
                } else {
                    "REPLACE"
                };
                format!("{verb} INTO '{db}'.'{name}_content' VALUES({z})")
            }
            FTS5_STMT_DELETE_CONTENT => format!("DELETE FROM '{db}'.'{name}_content' WHERE id=?"),
            FTS5_STMT_REPLACE_DOCSIZE => format!(
                "REPLACE INTO '{db}'.'{name}_docsize' VALUES(?,?{})",
                if cfg.b_contentless_delete { ",?" } else { "" }
            ),
            FTS5_STMT_DELETE_DOCSIZE => format!("DELETE FROM '{db}'.'{name}_docsize' WHERE id=?"),
            FTS5_STMT_LOOKUP_DOCSIZE => format!(
                "SELECT sz{} FROM '{db}'.'{name}_docsize' WHERE id=?",
                if cfg.b_contentless_delete {
                    ",origin"
                } else {
                    ""
                }
            ),
            FTS5_STMT_REPLACE_CONFIG => format!("REPLACE INTO '{db}'.'{name}_config' VALUES(?,?)"),
            _ => format!("SELECT {exprlist} FROM {content} AS T"),
        }
    }

    /// `fts5StorageGetStmt`: use cached storage statement `e_stmt`.
    ///
    /// Returns the statement's [`IGN_READ`](crate::vtab::vm_internal::IGN_READ)…
    /// flags: what the authorizer's `SQLITE_IGNORE` answers at its prepare
    /// made of it.
    pub fn storage_stmt(
        &mut self,
        cfg: &Fts5Config,
        e_stmt: usize,
    ) -> Result<crate::vtab::vm_internal::IgnInfo> {
        let sql = self.storage_sql(cfg, e_stmt);
        let mut stmts = self.cache.stmts.borrow_mut();
        let s = &mut stmts.storage[e_stmt];
        s.prepare(self.ctx, self.i_db, || sql)
            .map_err(|e| storage_prepare_error(cfg, e_stmt, e))?;
        Ok(s.ign_info())
    }

    /// `sqlite3Fts5StorageStmt`: take cached storage statement `e_stmt`
    /// for a cursor (prepared if needed); give it back with
    /// [`storage_stmt_release`].
    pub fn storage_stmt_take(&mut self, cfg: &Fts5Config, e_stmt: usize) -> Result<StmtSlot> {
        let sql = self.storage_sql(cfg, e_stmt);
        let mut slot = core::mem::take(&mut self.cache.stmts.borrow_mut().storage[e_stmt]);
        slot.prepare(self.ctx, self.i_db, || sql)
            .map_err(|e| storage_prepare_error(cfg, e_stmt, e))?;
        Ok(slot)
    }

    /// [`stmt`](Self::stmt) for a statement whose parameter 1 (`segid=?`)
    /// is bound to `segid` (see [`StmtSlot::prepare_bound`]).
    fn stmt_segid(
        &mut self,
        slot: impl FnOnce(&mut Fts5Stmts) -> &mut StmtSlot,
        segid: i32,
        sql: impl FnOnce(&str, &str) -> String,
    ) -> Result<()> {
        let mut stmts = self.cache.stmts.borrow_mut();
        let s = slot(&mut stmts);
        let (db, name) = (self.z_db(), String::from(self.z_name));
        let small = u32::from(segid == 0 || segid == 1);
        s.prepare_bound(self.ctx, self.i_db, || sql(&q(&db), &q(&name)), 1, small)
            .map_err(prepare_error_code)
    }

    /// `sqlite3_prepare` of a statement run once (`sql` as for
    /// [`stmt`](Self::stmt)).
    pub fn stmt_once(&mut self, sql: impl FnOnce(&str, &str) -> String) -> Result<()> {
        let (db, name) = (self.z_db(), String::from(self.z_name));
        crate::vtab::vm_internal::auth_prepare(self.ctx, self.i_db, &sql(&q(&db), &q(&name)))
            .map_err(prepare_error_code)
    }

    /// `fts5StorageCount`: `SELECT count(*) FROM %Q.'%q_%s'` on shadow
    /// table `suffix` (an ignored `count` function reads NULL, 0).
    pub fn storage_count(&mut self, suffix: &str) -> Result<i64> {
        use crate::vm::codegen::auth::{SQLITE_IGNORE, action};
        let sql = format!(
            "SELECT count(*) FROM '{}'.'{}_{suffix}'",
            q(&self.z_db()),
            q(self.z_name)
        );
        let answers = crate::vtab::vm_internal::auth_prepare_answers(self.ctx, &sql, true)
            .map_err(prepare_error_code)?;
        if answers
            .iter()
            .any(|(code, _, _, _, rc)| *code == action::FUNCTION && *rc == SQLITE_IGNORE)
        {
            return Ok(0);
        }
        self.count_rows(suffix)
    }

    /// Set `db->lastRowid` the way a nested INSERT into a rowid table does.
    fn set_last_rowid(&mut self, rowid: i64) {
        self.ctx.env.last_insert_rowid.set(rowid);
    }

    /// `sqlite3_last_insert_rowid`.
    pub fn last_insert_rowid(&self) -> i64 {
        self.ctx.env.last_insert_rowid.get()
    }

    /// `sqlite3_set_last_insert_rowid`.
    pub fn set_last_insert_rowid(&mut self, v: i64) {
        self.ctx.env.last_insert_rowid.set(v);
    }

    // ---------------------------------------------------------------
    // rowid tables (%_content, %_docsize)
    // ---------------------------------------------------------------

    /// The record of row `rowid` of rowid table `root`.
    pub fn read_rowid_table(&self, root: u32, rowid: i64) -> Result<Option<Vec<Value>>> {
        let src = self.src()?;
        sh::read_row(src, root, rowid)
    }

    /// `INSERT` (`b_replace == false`) or `REPLACE` of row `rowid` (`None`:
    /// a new rowid) of rowid table `root`, whose record is `[NULL, cols…]`.
    /// Returns the rowid; sets `lastRowid`.
    pub fn insert_rowid_table(
        &mut self,
        root: u32,
        rowid: Option<i64>,
        cols: &[Value],
        b_replace: bool,
        z_table: &str,
    ) -> Result<i64> {
        let id = match rowid {
            Some(r) => {
                if !b_replace && sh::read_row(self.src()?, root, r)?.is_some() {
                    let _ = z_table;
                    return Err(Error::ConstraintCode(
                        String::from("constraint failed"),
                        1555,
                    ));
                }
                r
            }
            None => sh::new_rowid(self.src()?, root)?,
        };
        let mut rec = Vec::with_capacity(cols.len() + 1);
        rec.push(Value::Null);
        rec.extend_from_slice(cols);
        let wp = self.wp()?;
        sh::write_row(wp, root, id, &rec)?;
        self.set_last_rowid(id);
        Ok(id)
    }

    /// `DELETE FROM … WHERE id=?` on rowid table `root`.
    pub fn delete_rowid_table(&mut self, root: u32, rowid: i64) -> Result<()> {
        let wp = self.wp()?;
        sh::delete_row(wp, root, rowid)
    }

    /// `DELETE FROM …` (every row) of rowid table `root`.
    pub fn clear_rowid_table(&mut self, root: u32) -> Result<()> {
        let wp = self.wp()?;
        crate::btree::clear_table(wp, root)
    }

    /// The rowids of rowid table `root` within `[lo, hi]`, ascending.
    pub fn rowids_in(&self, root: u32, lo: i64, hi: i64) -> Result<Vec<i64>> {
        let src = self.src()?;
        let mut out = Vec::new();
        if lo > hi {
            return Ok(out);
        }
        let mut c = TableCursor::new(src, root);
        c.seek(lo)?;
        let mut ok = c.is_valid();
        while ok {
            let r = c.rowid()?;
            if r > hi {
                break;
            }
            out.push(r);
            ok = c.next()?;
        }
        Ok(out)
    }

    /// The first row of rowid table `root` with a rowid `>= lo` (and `<=
    /// hi`): its rowid and record.
    pub fn first_row_from(&self, root: u32, lo: i64, hi: i64) -> Result<Option<(i64, Vec<Value>)>> {
        let src = self.src()?;
        let mut c = TableCursor::new(src, root);
        c.seek(lo)?;
        if !c.is_valid() {
            return Ok(None);
        }
        let r = c.rowid()?;
        if r > hi {
            return Ok(None);
        }
        Ok(Some((r, decode_record(&c.payload()?, self.enc())?)))
    }

    /// `DELETE FROM %Q.'%q_idx'`.
    pub fn clear_idx(&mut self) -> Result<()> {
        let root = Self::need(self.roots()?.idx)?;
        let wp = self.wp()?;
        crate::btree::clear_index(wp, root)
    }

    /// `SELECT count(*) FROM %Q.'%q_%s'`.
    pub fn count_rows(&self, suffix: &str) -> Result<i64> {
        let r = self.roots()?;
        let root = match suffix {
            "content" => r.content,
            "docsize" => r.docsize,
            _ => r.data,
        };
        let root = Self::need(root)?;
        sh::count_rows(self.src()?, root)
    }

    // ---------------------------------------------------------------
    // WITHOUT ROWID helpers (%_idx, %_config)
    // ---------------------------------------------------------------

    /// Every record of index b-tree `root` whose decoded fields satisfy
    /// `keep`, starting at the first record `before` says is not below.
    fn idx_records(
        &self,
        root: u32,
        mut before: impl FnMut(&[Value]) -> bool,
        mut stop: impl FnMut(&[Value]) -> bool,
    ) -> Result<Vec<Vec<Value>>> {
        let src = self.src()?;
        let enc = src.header().text_encoding;
        let mut c = IndexCursor::new(src, root);
        c.seek(|rec| Ok(before(&decode_record(rec, enc)?)))?;
        let mut out = Vec::new();
        while let Some(p) = c.next()? {
            let v = decode_record(&p, enc)?;
            if stop(&v) {
                break;
            }
            out.push(v);
        }
        Ok(out)
    }

    fn idx_seg_rows(&self, root: u32, segid: i32) -> Result<Vec<Vec<Value>>> {
        let s = i64::from(segid);
        self.idx_records(root, |v| int_of(v.first()) < s, |v| int_of(v.first()) != s)
    }
}

/// The root of the WITHOUT ROWID table `z_name`'s primary-key index: SQLite
/// records it in `sqlite_schema` as the table's rootpage too.
fn index_root(rows: &[sh::MasterRow], z_name: &str) -> Option<u32> {
    rows.iter()
        .find(|r| r.typ() == "table" && r.name().eq_ignore_ascii_case(z_name))
        .map(|r| r.rootpage() as u32)
}

fn int_of(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Integer(i)) => *i,
        Some(Value::Real(r)) => *r as i64,
        _ => 0,
    }
}

fn bytes_of(v: Option<&Value>) -> Vec<u8> {
    match v {
        Some(Value::Blob(b)) => b.clone(),
        Some(Value::Text(t)) => t.as_bytes().to_vec(),
        Some(Value::Integer(i)) => format!("{i}").into_bytes(),
        _ => Vec::new(),
    }
}

impl Fts5Io for VtabIo<'_, '_, '_> {
    fn data_read(&mut self, id: i64) -> Result<Option<Vec<u8>>> {
        let root = Self::need(self.roots()?.data)?;
        Ok(self
            .read_rowid_table(root, id)?
            .map(|cols| match cols.get(1) {
                Some(Value::Blob(b)) => b.clone(),
                Some(Value::Text(t)) => t.as_bytes().to_vec(),
                _ => Vec::new(),
            }))
    }

    fn data_write(&mut self, id: i64, block: &[u8]) -> Result<()> {
        self.stmt(
            |s| &mut s.writer,
            |db, name| format!("REPLACE INTO '{db}'.'{name}_data'(id, block) VALUES(?,?)"),
        )?;
        let root = Self::need(self.roots()?.data)?;
        self.insert_rowid_table(root, Some(id), &[Value::Blob(block.to_vec())], true, "data")?;
        Ok(())
    }

    fn data_delete_range(&mut self, lo: i64, hi: i64) -> Result<()> {
        self.stmt(
            |s| &mut s.deleter,
            |db, name| format!("DELETE FROM '{db}'.'{name}_data' WHERE id>=? AND id<=?"),
        )?;
        self.data_delete_range_raw(lo, hi)
    }

    fn idx_insert(&mut self, segid: i32, term: &[u8], pgno: i64) -> Result<()> {
        self.stmt(
            |s| &mut s.idx_writer,
            |db, name| format!("INSERT INTO '{db}'.'{name}_idx'(segid,term,pgno) VALUES(?,?,?)"),
        )?;
        let root = Self::need(self.roots()?.idx)?;
        let enc = self.enc();
        let s = i64::from(segid);
        let exists = !self
            .idx_records(
                root,
                |v| (int_of(v.first()), bytes_of(v.get(1))) < (s, term.to_vec()),
                |v| !(int_of(v.first()) == s && bytes_of(v.get(1)) == term),
            )?
            .is_empty();
        if exists {
            return Err(Error::ConstraintCode(
                format!(
                    "UNIQUE constraint failed: {}_idx.segid, {}_idx.term",
                    self.z_name, self.z_name
                ),
                1555,
            ));
        }
        let rec = sh::encode_record_in(
            &[
                Value::Integer(s),
                Value::Blob(term.to_vec()),
                Value::Integer(pgno),
            ],
            enc,
        );
        let wp = self.wp()?;
        crate::btree::insert_index(wp, root, &rec, &BIN2, &ASC2)
    }

    fn idx_delete_segment(&mut self, segid: i32) -> Result<()> {
        self.stmt(
            |s| &mut s.idx_deleter,
            |db, name| format!("DELETE FROM '{db}'.'{name}_idx' WHERE segid=?"),
        )?;
        let root = Self::need(self.roots()?.idx)?;
        let enc = self.enc();
        let rows = self.idx_seg_rows(root, segid)?;
        let wp = self.wp()?;
        for v in rows {
            crate::btree::delete_index(wp, root, &sh::encode_record_in(&v, enc), &BIN2, &ASC2)?;
        }
        Ok(())
    }

    fn idx_select(&mut self, segid: i32, term: &[u8]) -> Result<Option<i64>> {
        self.stmt_segid(
            |s| &mut s.idx_select,
            segid,
            |db, name| {
                format!(
                    "SELECT pgno FROM '{db}'.'{name}_idx' WHERE segid=? AND term<=? ORDER BY term DESC LIMIT 1"
                )
            },
        )?;
        let root = Self::need(self.roots()?.idx)?;
        let s = i64::from(segid);
        let rows = self.idx_records(
            root,
            |v| int_of(v.first()) < s,
            |v| int_of(v.first()) != s || bytes_of(v.get(1)).as_slice() > term,
        )?;
        Ok(rows.last().map(|v| int_of(v.get(2))))
    }

    fn idx_next_select(&mut self, segid: i32, term: &[u8]) -> Result<Option<i64>> {
        self.stmt_segid(
            |s| &mut s.idx_next_select,
            segid,
            |db, name| {
                format!(
                    "SELECT pgno FROM '{db}'.'{name}_idx' WHERE segid=? AND term>? ORDER BY term ASC LIMIT 1"
                )
            },
        )?;
        let root = Self::need(self.roots()?.idx)?;
        let s = i64::from(segid);
        let t = term.to_vec();
        let rows = self.idx_records(
            root,
            |v| (int_of(v.first()), bytes_of(v.get(1))) <= (s, t.clone()),
            |_| false,
        )?;
        Ok(rows
            .first()
            .filter(|v| int_of(v.first()) == s)
            .map(|v| int_of(v.get(2))))
    }

    fn idx_delete_page(&mut self, segid: i32, pgno_half: i64) -> Result<()> {
        self.stmt(
            |s| &mut s.delete_from_idx,
            |db, name| {
                format!("DELETE FROM '{db}'.'{name}_idx' WHERE (segid, (pgno/2)) = (?1, ?2)")
            },
        )?;
        let root = Self::need(self.roots()?.idx)?;
        let enc = self.enc();
        let rows = self.idx_seg_rows(root, segid)?;
        let wp = self.wp()?;
        for v in rows {
            if int_of(v.get(2)) / 2 == pgno_half {
                crate::btree::delete_index(wp, root, &sh::encode_record_in(&v, enc), &BIN2, &ASC2)?;
            }
        }
        Ok(())
    }

    fn idx_key_update(&mut self, term: &[u8], segid: i32, pgno_half: i64) -> Result<()> {
        self.stmt(
            |s| &mut s.idx_key_update,
            |db, name| {
                format!(
                    "UPDATE OR FAIL '{db}'.'{name}_idx' SET term=?1 WHERE (segid, (pgno/2)) = (?2, ?3)"
                )
            },
        )?;
        let root = Self::need(self.roots()?.idx)?;
        let enc = self.enc();
        let rows = self.idx_seg_rows(root, segid)?;
        let hits: Vec<Vec<Value>> = rows
            .iter()
            .filter(|v| int_of(v.get(2)) / 2 == pgno_half)
            .cloned()
            .collect();
        if hits.is_empty() {
            return Ok(());
        }
        // UPDATE OR FAIL: a conflict with another row of the segment.
        if rows
            .iter()
            .any(|v| bytes_of(v.get(1)) == term && int_of(v.get(2)) / 2 != pgno_half)
        {
            return Err(Error::ConstraintCode(
                format!(
                    "UNIQUE constraint failed: {}_idx.segid, {}_idx.term",
                    self.z_name, self.z_name
                ),
                1555,
            ));
        }
        let wp = self.wp()?;
        for v in hits {
            crate::btree::delete_index(wp, root, &sh::encode_record_in(&v, enc), &BIN2, &ASC2)?;
            let mut nv = v.clone();
            nv[1] = Value::Blob(term.to_vec());
            crate::btree::insert_index(wp, root, &sh::encode_record_in(&nv, enc), &BIN2, &ASC2)?;
        }
        Ok(())
    }

    fn idx_clear_dlidx(&mut self, segid: i32, pgno_half: i64) -> Result<()> {
        self.stmt(
            |s| &mut s.idx_clear_dlidx,
            |db, name| {
                format!(
                    "UPDATE '{db}'.'{name}_idx' SET pgno=(pgno & ~1) WHERE (segid, (pgno/2)) = (?1, ?2)"
                )
            },
        )?;
        let root = Self::need(self.roots()?.idx)?;
        let enc = self.enc();
        let rows = self.idx_seg_rows(root, segid)?;
        let wp = self.wp()?;
        for v in rows {
            let p = int_of(v.get(2));
            if p / 2 == pgno_half && p & 1 != 0 {
                crate::btree::delete_index(wp, root, &sh::encode_record_in(&v, enc), &BIN2, &ASC2)?;
                let mut nv = v.clone();
                nv[2] = Value::Integer(p & !1);
                crate::btree::insert_index(
                    wp,
                    root,
                    &sh::encode_record_in(&nv, enc),
                    &BIN2,
                    &ASC2,
                )?;
            }
        }
        Ok(())
    }

    fn idx_segment_rows(&mut self, segid: i32) -> Result<Vec<(Vec<u8>, i64, i64)>> {
        let db = self.z_db();
        self.stmt_once(|_, name| {
            format!(
                "SELECT segid, term, (pgno>>1), (pgno&1) FROM {}.'{name}_idx' WHERE segid={segid} ORDER BY 1, 2",
                qq(&db)
            )
        })?;
        let root = Self::need(self.roots()?.idx)?;
        Ok(self
            .idx_seg_rows(root, segid)?
            .into_iter()
            .map(|v| {
                let p = int_of(v.get(2));
                (bytes_of(v.get(1)), p >> 1, p & 1)
            })
            .collect())
    }

    fn data_version(&mut self) -> Result<i64> {
        let sql = format!("PRAGMA {}.data_version", qq(&self.z_db()));
        let mut stmts = self.cache.stmts.borrow_mut();
        stmts
            .data_version
            .prepare_no_cookie(self.ctx, self.i_db, || sql)
            .map_err(prepare_error_code)?;
        drop(stmts);
        Ok(self.src()?.commit_token() as i64)
    }

    fn config_write(&mut self, key: &str, v: &Value) -> Result<()> {
        self.stmt(
            |s| &mut s.storage[FTS5_STMT_REPLACE_CONFIG],
            |db, name| format!("REPLACE INTO '{db}'.'{name}_config' VALUES(?,?)"),
        )?;
        self.config_write_raw(key, v)
    }

    fn config_write_version(&mut self, v: &Value) -> Result<()> {
        let db = self.z_db();
        self.stmt_once(|_, name| {
            format!(
                "REPLACE INTO {}.'{name}_config' VALUES ('version', {})",
                qq(&db),
                FTS5_CURRENT_VERSION_SECUREDELETE
            )
        })?;
        self.config_write_raw("version", v)
    }
    fn config_load_auth(&mut self) -> Result<()> {
        let db = self.z_db();
        let sql = format!("SELECT k, v FROM {}.'{}_config'", qq(&db), q(self.z_name));
        let answers = crate::vtab::vm_internal::auth_prepare_answers(self.ctx, &sql, true)
            .map_err(prepare_error_code)?;
        // An ignored read finds no `version`.
        super::table::config_load_ignored(&answers, self.z_name)
    }

    fn config_rows(&mut self) -> Result<Vec<(Value, Value)>> {
        let root = Self::need(self.roots()?.config)?;
        Ok(self
            .idx_records(root, |_| false, |_| false)?
            .into_iter()
            .map(|mut r| {
                r.resize(2, Value::Null);
                let v = r.pop().unwrap_or(Value::Null);
                let k = r.pop().unwrap_or(Value::Null);
                (k, v)
            })
            .collect())
    }

    fn create_shadow_table(&mut self, suffix: &str, defn: &str, without_rowid: bool) -> Result<()> {
        let db = self.z_db();
        self.stmt_once(|_, name| {
            format!(
                "CREATE TABLE {}.'{name}_{}'({defn}){}",
                qq(&db),
                q(suffix),
                if without_rowid { " WITHOUT ROWID" } else { "" }
            )
        })?;
        let z = format!("{}_{}", self.z_name, suffix);
        let sql = format!(
            "CREATE TABLE '{}'({}){}",
            z.replace('\'', "''"),
            defn,
            if without_rowid { " WITHOUT ROWID" } else { "" }
        );
        let wp = self.wp()?;
        let r = if without_rowid {
            create_without_rowid(wp, &z, &sql)
        } else {
            sh::create_table(wp, &z, &sql).map(|_| ())
        };
        self.cache.reset();
        r.map_err(|e| {
            Error::Error(format!(
                "fts5: error creating shadow table {}_{}: {}",
                self.z_name,
                suffix,
                match e {
                    Error::Error(m) => m,
                    other => alloc::string::ToString::to_string(&other),
                }
            ))
        })
    }
}

/// The comparison of two `%_config` keys (`k` has no affinity: the record
/// order of SQLite values, BINARY text).
fn cmp_config_key(a: Option<&Value>, b: &Value) -> core::cmp::Ordering {
    let a = a.cloned().unwrap_or(Value::Null);
    crate::value::cmp_values_coll(&a, b, Collation::Binary)
}

/// A nested `CREATE TABLE … WITHOUT ROWID`: an index b-tree root recorded as
/// the table's rootpage.
fn create_without_rowid(wp: &mut WritePager, z_name: &str, z_sql: &str) -> Result<()> {
    {
        let rows = sh::master_rows(&*wp)?;
        if rows
            .iter()
            .any(|r| r.typ() != "trigger" && r.name().eq_ignore_ascii_case(z_name))
        {
            return Err(Error::Error(format!("table \"{z_name}\" already exists")));
        }
    }
    let root = crate::btree::create_index_root(wp)?;
    let rowid = sh::new_rowid(&*wp, 1)?;
    sh::write_row(
        wp,
        1,
        rowid,
        &[
            sh::text("table"),
            sh::text(z_name),
            sh::text(z_name),
            Value::Integer(i64::from(root)),
            sh::text(z_sql),
        ],
    )?;
    let h = wp.header_mut();
    h.schema_cookie = h.schema_cookie.wrapping_add(1);
    Ok(())
}

/// The content table of a configuration (`zContent` / `zContentExprlist`):
/// which shadow table (or external table) the content statements read,
/// and how its records map onto the expression list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ContentKind {
    /// `%_content` (normal or contentless_unindexed tables).
    Content,
    /// `%_docsize` (a contentless table with columnsize=1): rowids only.
    Docsize,
    /// An external content table.
    External,
    /// No content table (`zContent == 0`).
    None,
}

/// The content kind of `cfg`.
pub(crate) fn content_kind(cfg: &Fts5Config) -> ContentKind {
    if cfg.z_content.is_none() {
        ContentKind::None
    } else if cfg.e_content == FTS5_CONTENT_EXTERNAL {
        ContentKind::External
    } else if cfg.e_content == FTS5_CONTENT_NONE {
        ContentKind::Docsize
    } else {
        ContentKind::Content
    }
}

/// The `zContentExprlist` row (`[rowid, col0.., (l0..)]`) of a `%_content`
/// / `%_docsize` record.
pub(crate) fn content_row(
    cfg: &Fts5Config,
    kind: ContentKind,
    rowid: i64,
    rec: &[Value],
) -> Vec<Value> {
    let n = cfg.n_col as usize;
    let mut out = Vec::with_capacity(1 + 2 * n);
    out.push(Value::Integer(rowid));
    if kind == ContentKind::Docsize {
        return out;
    }
    let mut k = 1usize; // record field 0 is the rowid alias
    let field = |k: usize| rec.get(k).cloned().unwrap_or(Value::Null);
    for i in 0..n {
        if cfg.e_content == FTS5_CONTENT_NORMAL || cfg.ab_unindexed[i] != 0 {
            out.push(field(k));
            k += 1;
        } else {
            out.push(Value::Null);
        }
    }
    if cfg.e_content == FTS5_CONTENT_NORMAL && cfg.b_locale {
        for i in 0..n {
            if cfg.ab_unindexed[i] == 0 {
                out.push(field(k));
                k += 1;
            } else {
                out.push(Value::Null);
            }
        }
    }
    out
}

impl VtabIo<'_, '_, '_> {
    /// The root of the content table of a `Content` / `Docsize` kind.
    pub fn content_root(&self, kind: ContentKind) -> Result<u32> {
        let r = self.roots()?;
        Self::need(match kind {
            ContentKind::Content => r.content,
            ContentKind::Docsize => r.docsize,
            _ => 0,
        })
    }

    /// `FTS5_STMT_LOOKUP`: `SELECT <exprlist> FROM <content> T WHERE
    /// T.<rowid>=?`.
    pub fn content_lookup(&mut self, cfg: &Fts5Config, rowid: i64) -> Result<Option<Vec<Value>>> {
        let kind = content_kind(cfg);
        match kind {
            ContentKind::Content | ContentKind::Docsize => {
                let root = self.content_root(kind)?;
                Ok(self
                    .read_rowid_table(root, rowid)?
                    .map(|rec| content_row(cfg, kind, rowid, &rec)))
            }
            ContentKind::External => {
                let sql = format!(
                    "SELECT {} FROM {} T WHERE T.{}=?",
                    cfg.z_content_exprlist,
                    cfg.z_content.as_deref().unwrap_or(""),
                    super::config::quote_q(cfg.z_content_rowid.as_deref().unwrap_or("rowid"))
                );
                let rows = self.nested(cfg, &sql, &[Value::Integer(rowid)], Some(1))?;
                Ok(rows.into_iter().next())
            }
            ContentKind::None => Err(fts5_corrupt()),
        }
    }

    /// `FTS5_STMT_SCAN_ASC` / `_DESC` / `FTS5_STMT_SCAN`: the rows with a
    /// rowid in `[lo, hi]`, in rowid order (`desc`: descending).
    pub fn content_scan(
        &mut self,
        cfg: &Fts5Config,
        lo: i64,
        hi: i64,
        desc: bool,
        all: bool,
    ) -> Result<Vec<Vec<Value>>> {
        let kind = content_kind(cfg);
        match kind {
            ContentKind::Content | ContentKind::Docsize => {
                let root = self.content_root(kind)?;
                let (lo, hi) = if all { (i64::MIN, i64::MAX) } else { (lo, hi) };
                let mut out = Vec::new();
                let src = self.src()?;
                let enc = src.header().text_encoding;
                if lo <= hi {
                    let mut c = TableCursor::new(src, root);
                    c.seek(lo)?;
                    let mut ok = c.is_valid();
                    while ok {
                        let r = c.rowid()?;
                        if r > hi {
                            break;
                        }
                        let rec = decode_record(&c.payload()?, enc)?;
                        out.push(content_row(cfg, kind, r, &rec));
                        ok = c.next()?;
                    }
                }
                if desc {
                    out.reverse();
                }
                Ok(out)
            }
            ContentKind::External => {
                let content = cfg.z_content.as_deref().unwrap_or("");
                let rid = super::config::quote_q(cfg.z_content_rowid.as_deref().unwrap_or("rowid"));
                if all {
                    let sql = format!("SELECT {} FROM {} AS T", cfg.z_content_exprlist, content);
                    self.nested(cfg, &sql, &[], None)
                } else {
                    let sql = if desc {
                        format!(
                            "SELECT {} FROM {} T WHERE T.{rid} <= ? AND T.{rid} >= ? ORDER BY T.{rid} DESC",
                            cfg.z_content_exprlist, content
                        )
                    } else {
                        format!(
                            "SELECT {} FROM {} T WHERE T.{rid} >= ? AND T.{rid} <= ? ORDER BY T.{rid} ASC",
                            cfg.z_content_exprlist, content
                        )
                    };
                    let (a, b) = if desc { (hi, lo) } else { (lo, hi) };
                    self.nested(cfg, &sql, &[Value::Integer(a), Value::Integer(b)], None)
                }
            }
            ContentKind::None => Err(fts5_corrupt()),
        }
    }

    /// Run the nested statement `sql` on the table's database (compiled
    /// once per schema cookie) with parameters `vars`, collecting at most
    /// `limit` rows.
    pub fn nested(
        &mut self,
        cfg: &Fts5Config,
        sql: &str,
        vars: &[Value],
        limit: Option<usize>,
    ) -> Result<Vec<Vec<Value>>> {
        let cookie = self.src()?.header().schema_cookie;
        // The programs depend on PRAGMA trusted_schema (FROM_DDL).
        let trusted = self.ctx.db_flags & crate::vm::codegen::vtab::SQLITE_TRUSTED_SCHEMA;
        let key = format!("{trusted}:{sql}");
        let cached = self
            .cache
            .nested
            .borrow()
            .iter()
            .find(|(c, s, _)| *c == cookie && *s == key)
            .map(|(_, _, p)| Rc::clone(p));
        let prog = match cached {
            Some(p) => p,
            None => {
                if content_chain_is_recursive(self.src()?, cfg)? {
                    // fts5BestIndexMethod under pConfig->bLock: the content
                    // statement would query this table again.
                    return Err(Error::Error(String::from(
                        "recursively defined fts5 content table",
                    )));
                }
                // The statement names the table's database, so a missing
                // table is reported with it.
                let p = Rc::new(self.compile_nested(cfg, sql).map_err(|e| match e {
                    Error::Error(m) | Error::ErrorAt(m, _) if m.starts_with("no such table: ") => {
                        Error::Error(format!("no such table: {}.{}", cfg.z_db, &m[15..]))
                    }
                    e => e,
                })?);
                let mut n = self.cache.nested.borrow_mut();
                n.retain(|(c, _, _)| *c == cookie);
                n.push((cookie, key, Rc::clone(&p)));
                p
            }
        };
        cfg.b_lock.set(cfg.b_lock.get() + 1);
        let r = crate::vm::codegen::vtab::sqlite3_vtab_nested_run(
            self.ctx, self.i_db, &prog, vars, limit,
        );
        cfg.b_lock.set(cfg.b_lock.get() - 1);
        r
    }

    /// Compile a nested statement against the schema of the table's
    /// database (named `main` in the program).
    fn compile_nested(&self, cfg: &Fts5Config, sql: &str) -> Result<crate::vm::vdbe::Vdbe> {
        // The statement names the table's database; the program runs on
        // that database as `main`.
        let z_db = super::config::quote_q(&cfg.z_db);
        let sql = sql.replace(&format!("{z_db}."), "");
        let sql = ids_double_quoted(&sql);
        let src = self.src()?;
        crate::vm::codegen::vtab::sqlite3_vtab_nested_prepare_from_ddl(src, &sql, self.ctx.db_flags)
    }
}

/// The single-quoted names of a content statement (`T.'id'`, `'src'`) as
/// double-quoted identifiers (SQLite resolves a string in those positions
/// as a name).
fn ids_double_quoted(sql: &str) -> String {
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\'' {
            let mut j = i + 1;
            let mut name = Vec::new();
            while j < b.len() {
                if b[j] == b'\'' {
                    if b.get(j + 1) == Some(&b'\'') {
                        name.push(b'\'');
                        j += 2;
                        continue;
                    }
                    break;
                }
                name.push(b[j]);
                j += 1;
            }
            let n = String::from_utf8_lossy(&name).replace('"', "\"\"");
            out.push('"');
            out.push_str(&n);
            out.push('"');
            i = j + 1;
        } else {
            let start = i;
            while i < b.len() && b[i] != b'\'' {
                i += 1;
            }
            out.push_str(&sql[start..i]);
        }
    }
    out
}

/// The table name of a `zContent` value (`'db'.'name'`).
fn content_table_name(z_content: &str) -> Option<String> {
    let b = z_content.as_bytes();
    if b.first() != Some(&b'\'') {
        return None;
    }
    // Skip the quoted database name.
    let mut i = 1;
    while i < b.len() {
        if b[i] == b'\'' {
            if b.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            break;
        }
        i += 1;
    }
    let rest = z_content.get(i + 1..)?.strip_prefix('.')?;
    let inner = rest.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(inner.replace("''", "'"))
}

/// Whether the external content table of `cfg` leads, through the
/// `content=` options of other fts5 tables of the same database, back to
/// the table itself: SQLite's `bLock` makes the nested `xBestIndex` of the
/// table fail with "recursively defined fts5 content table".
fn content_chain_is_recursive(src: &dyn PageSource, cfg: &Fts5Config) -> Result<bool> {
    let Some(mut target) = cfg.z_content.as_deref().and_then(content_table_name) else {
        return Ok(false);
    };
    let rows = sh::master_rows(src)?;
    for _ in 0..rows.len().min(64) {
        if target.eq_ignore_ascii_case(&cfg.z_name) {
            return Ok(true);
        }
        let Some(row) = rows
            .iter()
            .find(|r| r.typ() == "table" && r.name().eq_ignore_ascii_case(&target))
        else {
            return Ok(false);
        };
        let Some(Value::Text(z_sql)) = row.cols.get(4) else {
            return Ok(false);
        };
        let Ok(crate::sql::ast::Statement::CreateVirtualTable(vt)) =
            crate::sql::parse_one(z_sql.as_str())
        else {
            return Ok(false);
        };
        if !vt.module.eq_ignore_ascii_case("fts5") {
            return Ok(false);
        }
        let mut az: Vec<&str> = alloc::vec!["fts5", &cfg.z_db, &vt.name];
        az.extend(vt.args.iter().map(|s| s.as_str()));
        let Ok(next) = Fts5Config::parse(&az) else {
            return Ok(false);
        };
        if next.e_content != FTS5_CONTENT_EXTERNAL {
            return Ok(false);
        }
        match next.z_content.as_deref().and_then(content_table_name) {
            Some(t) => target = t,
            None => return Ok(false),
        }
    }
    Ok(false)
}

/// `FTS5_STMT_*`: the statements of `Fts5Storage.aStmt[]`.
/// The error of an internal statement fts5 failed to prepare, reported by
/// its result code alone (`fts5IndexPrepareStmt`, `sqlite3_exec`, …):
/// `authorization denied` for `SQLITE_AUTH`, `SQL logic error` for the
/// `SQLITE_ERROR` of a function the authorizer refused.
pub(crate) fn prepare_error_code(e: Error) -> Error {
    let refused_function = matches!(
        &e,
        Error::Error(m) | Error::ErrorAt(m, _) if m.starts_with("not authorized to use function")
    );
    Error::Error(String::from(if refused_function {
        "SQL logic error"
    } else {
        "authorization denied"
    }))
}

/// [`prepare_error_code`] for `Fts5Storage` statement `e_stmt`
/// (`fts5StorageGetStmt`): those read by xFilter / xUpdate / xSync with
/// `pzErrmsg` set keep the prepare's message (`sqlite3_errmsg`), as
/// SQLite 3.55 reports it.
fn storage_prepare_error(cfg: &Fts5Config, e_stmt: usize, e: Error) -> Error {
    let keeps_message = matches!(
        e_stmt,
        FTS5_STMT_SCAN_ASC
            | FTS5_STMT_SCAN_DESC
            | FTS5_STMT_LOOKUP
            | FTS5_STMT_LOOKUP2
            | FTS5_STMT_DELETE_CONTENT
            | FTS5_STMT_DELETE_DOCSIZE
            | FTS5_STMT_LOOKUP_DOCSIZE
            | FTS5_STMT_SCAN
    );
    if keeps_message && cfg.auth_errmsg.get() {
        e
    } else {
        prepare_error_code(e)
    }
}

pub(crate) const FTS5_STMT_SCAN_ASC: usize = 0;
pub(crate) const FTS5_STMT_SCAN_DESC: usize = 1;
pub(crate) const FTS5_STMT_LOOKUP: usize = 2;
pub(crate) const FTS5_STMT_LOOKUP2: usize = 3;
pub(crate) const FTS5_STMT_INSERT_CONTENT: usize = 4;
pub(crate) const FTS5_STMT_REPLACE_CONTENT: usize = 5;
pub(crate) const FTS5_STMT_DELETE_CONTENT: usize = 6;
pub(crate) const FTS5_STMT_REPLACE_DOCSIZE: usize = 7;
pub(crate) const FTS5_STMT_DELETE_DOCSIZE: usize = 8;
pub(crate) const FTS5_STMT_LOOKUP_DOCSIZE: usize = 9;
pub(crate) const FTS5_STMT_REPLACE_CONFIG: usize = 10;
pub(crate) const FTS5_STMT_SCAN: usize = 11;

/// `sqlite3Fts5StorageStmtRelease`: a cursor gives back storage statement
/// `e_stmt` (kept when the cache slot is empty, else finalized).
pub(crate) fn storage_stmt_release(cache: &ShadowCache, e_stmt: usize, slot: StmtSlot) {
    let mut stmts = cache.stmts.borrow_mut();
    if !stmts.storage[e_stmt].is_prepared() {
        stmts.storage[e_stmt] = slot;
    }
}

/// `%q`: `z` with its single quotes doubled.
pub(crate) fn q(z: &str) -> String {
    z.replace('\'', "''")
}

/// `%Q`: `z` single-quoted (`%q` inside quotes).
pub(crate) fn qq(z: &str) -> String {
    format!("'{}'", q(z))
}

impl VtabIo<'_, '_, '_> {
    /// `%_config` row `key` set to `v`.
    fn config_write_raw(&mut self, key: &str, v: &Value) -> Result<()> {
        let root = Self::need(self.roots()?.config)?;
        let enc = self.enc();
        let k = text(key.as_bytes());
        let old = self.idx_records(
            root,
            |r| cmp_config_key(r.first(), &k) == core::cmp::Ordering::Less,
            |r| cmp_config_key(r.first(), &k) != core::cmp::Ordering::Equal,
        )?;
        let wp = self.wp()?;
        for r in old {
            crate::btree::delete_index(wp, root, &sh::encode_record_in(&r, enc), &BIN2, &ASC2)?;
        }
        let rec = sh::encode_record_in(&[k, v.clone()], enc);
        crate::btree::insert_index(wp, root, &rec, &BIN2, &ASC2)
    }

    /// The rows of `%_data` with an id in `[lo, hi]` deleted (no statement
    /// of the C module's cache: `DELETE FROM %_data` of
    /// `sqlite3Fts5StorageDeleteAll` is run once).
    pub fn data_delete_range_raw(&mut self, lo: i64, hi: i64) -> Result<()> {
        let root = Self::need(self.roots()?.data)?;
        for r in self.rowids_in(root, lo, hi)? {
            self.delete_rowid_table(root, r)?;
        }
        Ok(())
    }
}
