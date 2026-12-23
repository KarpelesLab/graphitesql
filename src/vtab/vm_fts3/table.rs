//! fts3.c: the `fts3` / `fts4` virtual-table module — the constructor
//! (`fts3InitVtab`: options, the declared schema, the shadow tables),
//! xBestIndex (`fts3BestIndexMethod`), the cursors (full scan, docid
//! lookup, full-text query), xUpdate, the transaction methods, xRename,
//! xIntegrity and xFindFunction (`snippet`, `offsets`, `matchinfo`,
//! `optimize`).
//!
//! A connected table keeps the `Fts3Table` state ([`Fts3Tab`]) — the
//! pending terms survive between the statements of a transaction — and
//! its open cursors, so that the overloaded functions find the cursor of
//! the pointer value (`fts3cursor`) the hidden table-named column holds.

use super::eval::{Fts3Cursor, cursor_seek, eval_next, eval_start};
use super::io::StmtCache;
use super::merge::{do_optimize, max_level, pending_terms_flush};
use super::tokenizer::Fts3Tokenizer;
use super::write::{PendingList, mem_text, pending_terms_clear};
use super::*;
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::{MEM_NULL, MEM_SUBTYPE, Mem};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::{Rc, Weak};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// The `fts3` module.
pub(crate) const FTS3_MODULE: VtabModuleDef = VtabModuleDef {
    name: "fts3",
    x_connect: fts3_connect,
    b_constraint: true,
    e_vtab_risk: SQLITE_VTABRISK_LOW,
};

/// The `fts4` module.
pub(crate) const FTS4_MODULE: VtabModuleDef = VtabModuleDef {
    name: "fts4",
    x_connect: fts3_connect,
    b_constraint: true,
    e_vtab_risk: SQLITE_VTABRISK_LOW,
};

/// `FTS3_FULLSCAN_SEARCH`.
const FTS3_FULLSCAN_SEARCH: i32 = 0;
/// `FTS3_DOCID_SEARCH`.
const FTS3_DOCID_SEARCH: i32 = 1;
/// `FTS3_FULLTEXT_SEARCH`.
const FTS3_FULLTEXT_SEARCH: i32 = 2;
/// `FTS3_HAVE_LANGID`.
const FTS3_HAVE_LANGID: i32 = 0x0001_0000;
/// `FTS3_HAVE_DOCID_GE`.
const FTS3_HAVE_DOCID_GE: i32 = 0x0002_0000;
/// `FTS3_HAVE_DOCID_LE`.
const FTS3_HAVE_DOCID_LE: i32 = 0x0004_0000;
/// The `eSubtype` of a `sqlite3_result_pointer` value.
pub(crate) const POINTER_SUBTYPE: u8 = b'p';

/// `struct Fts3Index`: the main terms index (`n_prefix == 0`) or a prefix
/// index, with its pending terms (`hPending`).
#[derive(Debug, Default)]
pub(crate) struct Fts3Index {
    /// `nPrefix`.
    pub n_prefix: i32,
    /// `hPending`: term → pending doclist.
    pub h_pending: BTreeMap<Vec<u8>, PendingList>,
}

/// `struct Fts3Table`.
#[derive(Debug)]
pub(crate) struct Fts3Tab {
    /// `zDb`.
    #[allow(dead_code)]
    pub z_db: String,
    /// `zName`.
    pub z_name: String,
    /// `nColumn`.
    pub n_column: i32,
    /// `azColumn`.
    pub az_column: Vec<String>,
    /// `abNotindexed`.
    pub ab_notindexed: Vec<bool>,
    /// `pTokenizer`.
    pub tokenizer: Rc<dyn Fts3Tokenizer>,
    /// `zContentTbl`.
    pub z_content_tbl: Option<String>,
    /// `zLanguageid`.
    pub z_languageid: Option<String>,
    /// `nAutoincrmerge` (0xff: unknown).
    pub n_autoincrmerge: i32,
    /// `nLeafAdd`.
    pub n_leaf_add: u32,
    /// `bLock`.
    pub b_lock: i32,
    /// `nWrite`.
    pub n_write: u64,
    /// `zReadExprlist`.
    pub z_read_exprlist: String,
    /// `zWriteExprlist`.
    pub z_write_exprlist: String,
    /// `nNodeSize`.
    pub n_node_size: i32,
    /// `bFts4`.
    pub b_fts4: bool,
    /// `bHasStat` (2: unknown).
    pub b_has_stat: u8,
    /// `bHasDocsize`.
    pub b_has_docsize: bool,
    /// `bDescIdx`.
    pub b_desc_idx: bool,
    /// `bIgnoreSavepoint`.
    pub b_ignore_savepoint: bool,
    /// `nPgsz` (0 until the database is first reached).
    pub n_pgsz: i32,
    /// `iSavepoint`.
    pub i_savepoint: i32,
    /// `aIndex` (empty for the table an `fts4aux` reads: `aIndex==0`).
    pub a_index: Vec<Fts3Index>,
    /// `nIndex`.
    pub n_index: i32,
    /// `nMaxPendingData`.
    pub n_max_pending_data: i64,
    /// `nPendingData`.
    pub n_pending_data: i64,
    /// `iPrevDocid`.
    pub i_prev_docid: i64,
    /// `iPrevLangid`.
    pub i_prev_langid: i32,
    /// `bPrevDelete`.
    pub b_prev_delete: bool,
    // -- port state --
    /// The database of the table.
    pub i_db: i32,
    /// `aStmt[]` / `pSeekStmt`: the compiled nested statements.
    pub stmts: StmtCache,
    /// Rows changed by the nested statements since last asked.
    pub n_shadow_changes: i64,
    /// The table is part of the open transaction (`db->aVTrans`).
    pub b_in_txn: bool,
    /// The root page of `%_segments` as of a schema cookie (`(cookie,
    /// root)`), for the block reads.
    pub seg_root: Cell<Option<(u32, u32)>>,
    /// The C module's prepared statements, for the authorizer.
    pub auth: super::authstmt::Fts3AuthStmts,
}

impl Fts3Tab {
    /// `MergeCount(p)`.
    pub fn merge_count(&self) -> i32 {
        FTS3_MERGE_COUNT
    }

    /// Run a nested DDL statement on the table's database.
    pub(crate) fn ddl(&mut self, db: &mut VtabCtx<'_, '_>, sql: &str) -> Result<()> {
        let r = super::io::run_ddl(db, self.i_db, sql)?;
        self.n_shadow_changes += r.n_change;
        self.stmts.clear();
        Ok(())
    }

    /// The `fts3DatabasePageSize` of xConnect, done when the database is
    /// first reached.
    fn ensure_pgsz(&mut self, db: &mut VtabCtx<'_, '_>) -> Result<()> {
        if self.n_pgsz == 0 && self.auth.connect_prepared {
            self.set_pgsz(db);
        }
        if self.n_pgsz == 0 {
            self.auth_content_cols(db)?;
            // fts3DatabasePageSize's `PRAGMA %Q.page_size` (xConnect): a
            // denied prepare makes the page size 1024.
            let c_sql = format!(
                "PRAGMA {}.page_size",
                super::authstmt::qq(&self.auth_db(db))
            );
            if self.auth_exec(db, &c_sql).is_err() {
                self.n_pgsz = 1024;
                self.n_node_size = self.n_pgsz - 35;
            }
            self.set_pgsz(db);
        }
        Ok(())
    }

    /// Read the page size (without the authorizer).
    fn set_pgsz(&mut self, db: &VtabCtx<'_, '_>) {
        if self.n_pgsz == 0
            && let Some(src) = db.src(self.i_db)
        {
            self.n_pgsz = src.header().page_size as i32;
            self.n_node_size = self.n_pgsz - 35;
        }
    }
}

/// `sqlite3Fts3CreateStatTable`.
pub(crate) fn create_stat_table(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<()> {
    let c_sql = format!(
        "CREATE TABLE IF NOT EXISTS {}.'{}_stat'(id INTEGER PRIMARY KEY, value BLOB);",
        super::authstmt::qq(&p.auth_db(db)),
        super::authstmt::q(&p.z_name)
    );
    p.auth_exec(db, &c_sql)?;
    let sql = format!(
        "CREATE TABLE IF NOT EXISTS {}(id INTEGER PRIMARY KEY, value BLOB);",
        quote_q(&format!("{}_stat", p.z_name))
    );
    p.ddl(db, &sql)?;
    p.b_has_stat = 1;
    Ok(())
}

/// The shared state of a connected table and its cursors.
#[derive(Debug)]
pub(crate) struct TabShared {
    pub tab: RefCell<Fts3Tab>,
    /// The open cursors, by id (the pointer values of the hidden column).
    csrs: RefCell<Vec<(i64, Weak<RefCell<Fts3Cursor>>)>>,
    next_id: Cell<i64>,
}

impl TabShared {
    fn register(&self, c: &Rc<RefCell<Fts3Cursor>>) -> i64 {
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let mut l = self.csrs.borrow_mut();
        l.retain(|(_, w)| w.strong_count() > 0);
        l.push((id, Rc::downgrade(c)));
        id
    }
    fn find(&self, id: i64) -> Option<Rc<RefCell<Fts3Cursor>>> {
        self.csrs
            .borrow()
            .iter()
            .find(|(i, _)| *i == id)
            .and_then(|(_, w)| w.upgrade())
    }
}

/// A connected table's handle on its shared state: its own, or — within
/// a transaction — the one kept with the database handle by the instance
/// connected before a catalog reload, which holds the pending terms
/// (SQLite keeps one `Fts3Table` per connected table for the life of the
/// connection; the VM reconnects a table when the catalog is reloaded).
#[derive(Debug)]
pub(crate) struct ModCell {
    sh: RefCell<Rc<TabShared>>,
    /// The key of the state in the database handle's store.
    key: String,
    i_db: i32,
}

impl ModCell {
    /// The state as of the last call with the connection.
    pub(crate) fn current(&self) -> Rc<TabShared> {
        Rc::clone(&self.sh.borrow())
    }

    /// The table's state: the one kept with the database handle when it
    /// belongs to the open transaction, else this instance's (which is
    /// kept there in turn).
    pub(crate) fn shared(&self, ctx: &VtabCtx<'_, '_>) -> Rc<TabShared> {
        if let Some(store) = ctx.src(self.i_db).and_then(|s| s.vtab_store()) {
            let mut st = store.borrow_mut();
            let found = st
                .get(&self.key)
                .and_then(|v| Rc::clone(v).downcast::<TabShared>().ok());
            let mine = self.current();
            match found {
                Some(f) if Rc::ptr_eq(&f, &mine) => {}
                // (A table borrowed by an outer call is busy: `bLock`.)
                Some(f)
                    if f.tab.try_borrow().is_ok_and(|t| t.b_in_txn)
                        && mine.tab.try_borrow().is_ok_and(|t| !t.b_in_txn) =>
                {
                    *self.sh.borrow_mut() = f;
                }
                _ => {
                    st.insert(self.key.clone(), mine as Rc<dyn core::any::Any>);
                }
            }
        }
        self.current()
    }

    /// Forget the state kept with the database handle (the table is
    /// dropped or renamed).
    fn forget(&self, ctx: &VtabCtx<'_, '_>) {
        if let Some(store) = ctx.src(self.i_db).and_then(|s| s.vtab_store()) {
            store.borrow_mut().remove(&self.key);
        }
    }
}

/// A connected `fts3` / `fts4` table.
#[derive(Debug, Clone)]
pub(crate) struct Fts3Module {
    pub cell: Rc<ModCell>,
}

/// `fts3IsSpecialColumn`: `(key length, dequoted value)`.
fn is_special_column(z: &str) -> Option<(usize, String)> {
    let b = z.as_bytes();
    let i = b.iter().position(|&c| c == b'=')?;
    // (a NUL ends the C string first)
    if b[..i].contains(&0) {
        return None;
    }
    let v = super::tokenizer::dequote(&b[i + 1..]);
    Some((i, String::from_utf8_lossy(&v).into_owned()))
}

/// `fts3QuoteId`.
fn quote_id_fn(z: &str) -> String {
    quote_id(z)
}

/// `fts3ReadExprList`.
fn read_exprlist(p: &Fts3Tab, z_func: Option<&str>) -> String {
    let mut z = String::new();
    match &p.z_content_tbl {
        None => {
            let f = z_func.map(quote_id_fn).unwrap_or_default();
            z.push_str("docid");
            for (i, c) in p.az_column.iter().enumerate() {
                z.push_str(&format!(",{f}(x.{})", quote_id(&format!("c{i}{c}"))));
            }
            if p.z_languageid.is_some() {
                z.push_str(", x.\"langid\"");
            }
        }
        Some(_) => {
            z.push_str("rowid");
            for c in &p.az_column {
                z.push_str(&format!(", x.{}", quote_id(c)));
            }
            if let Some(l) = &p.z_languageid {
                z.push_str(&format!(", x.{}", quote_id(l)));
            }
        }
    }
    let tbl = match &p.z_content_tbl {
        Some(c) => c.clone(),
        None => format!("{}_content", p.z_name),
    };
    z.push_str(&format!(" FROM {} AS x", quote_id(&tbl)));
    z
}

/// `fts3WriteExprList`.
fn write_exprlist(p: &Fts3Tab, z_func: Option<&str>) -> String {
    let f = z_func.map(quote_id_fn).unwrap_or_default();
    let mut z = String::from("?");
    for _ in 0..p.n_column {
        z.push_str(&format!(",{f}(?)"));
    }
    if p.z_languageid.is_some() {
        z.push_str(", ?");
    }
    z
}

/// `fts3GobbleInt`: the integer at `z[*i..]` (`None`: no digit).
fn gobble_int(z: &[u8], i: &mut isize) -> Option<i32> {
    const MAX_NPREFIX: i32 = 10_000_000;
    let start = (*i).max(0) as usize;
    let (mut n_int, n_byte) = match super::expr::read_int(z, start) {
        Some((v, k)) => (v, k as isize),
        // sqlite3Fts3ReadInt returns -1 on overflow.
        None => (0, -1),
    };
    if n_int > MAX_NPREFIX {
        n_int = 0;
    }
    if n_byte == 0 {
        return None;
    }
    *i += n_byte;
    Some(n_int)
}

/// `fts3PrefixParameter`.
fn prefix_parameter(z_param: Option<&str>) -> core::result::Result<Vec<i32>, ()> {
    let mut n_index = 1;
    if let Some(z) = z_param
        && !z.is_empty()
    {
        n_index += 1;
        n_index += z.bytes().filter(|&c| c == b',').count();
    }
    let mut a = vec![0i32; n_index];
    if let Some(z) = z_param {
        let b = z.as_bytes();
        let mut p: isize = 0;
        let mut i = 1;
        while i < n_index {
            let Some(n_prefix) = gobble_int(b, &mut p) else {
                return Err(());
            };
            if n_prefix == 0 {
                n_index -= 1;
                a.pop();
                i -= 1;
            } else {
                a[i] = n_prefix;
            }
            p += 1;
            i += 1;
        }
    }
    a.truncate(n_index);
    Ok(a)
}

/// `fts3InitVtab`: parse the arguments and build the table.
pub(crate) fn fts3_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    let z_db = match a.i_db {
        1 => String::from("temp"),
        _ => String::from("main"),
    };
    let (tab, decl) = init_vtab(a, &z_db)?;
    let sh = Rc::new(TabShared {
        tab: RefCell::new(tab),
        csrs: RefCell::new(Vec::new()),
        next_id: Cell::new(0),
    });
    let mut key = format!(
        "fts3\0{}\0{}",
        a.z_module.to_ascii_lowercase(),
        a.z_tab.to_ascii_lowercase()
    );
    for x in a.args {
        key.push('\0');
        key.push_str(x);
    }
    let cell = Rc::new(ModCell {
        sh: RefCell::new(sh),
        key,
        i_db: a.i_db,
    });
    Ok(VtabConnect::new(decl, Box::new(Fts3Module { cell })))
}

fn init_vtab(a: &VtabArgs<'_>, z_db: &str) -> Result<(Fts3Tab, String)> {
    let is_fts4 = a.z_module.as_bytes().get(3) == Some(&b'4');
    let mut a_col: Vec<String> = Vec::new();
    let mut tokenizer: Option<Rc<dyn Fts3Tokenizer>> = None;
    let mut b_no_docsize = false;
    let mut b_desc_idx = false;
    let mut z_prefix: Option<String> = None;
    let mut z_compress: Option<String> = None;
    let mut z_uncompress: Option<String> = None;
    let mut z_content: Option<String> = None;
    let mut z_languageid: Option<String> = None;
    let mut az_notindexed: Vec<Option<String>> = Vec::new();
    for z in a.args {
        let zb = z.as_bytes();
        if tokenizer.is_none()
            && zb.len() > 8
            && strnicmp_eq(zb, b"tokenize", 8)
            && !super::tokenizer::is_id_char(zb[8])
        {
            tokenizer = Some(super::tokenizer::init_tokenizer(&z[9..])?);
        } else if is_fts4 && let Some((n_key, z_val)) = is_special_column(z) {
            const OPTS: [&str; 8] = [
                "matchinfo",
                "prefix",
                "compress",
                "uncompress",
                "order",
                "content",
                "languageid",
                "notindexed",
            ];
            let i_opt = OPTS
                .iter()
                .position(|o| n_key == o.len() && strnicmp_eq(zb, o.as_bytes(), o.len()));
            match i_opt {
                Some(0) => {
                    if z_val.len() != 4 || !strnicmp_eq(z_val.as_bytes(), b"fts3", 4) {
                        return Err(Error::Error(format!("unrecognized matchinfo: {z_val}")));
                    }
                    b_no_docsize = true;
                }
                Some(1) => z_prefix = Some(z_val),
                Some(2) => z_compress = Some(z_val),
                Some(3) => z_uncompress = Some(z_val),
                Some(4) => {
                    if (z_val.len() != 3 || !strnicmp_eq(z_val.as_bytes(), b"asc", 3))
                        && (z_val.len() != 4 || !strnicmp_eq(z_val.as_bytes(), b"desc", 4))
                    {
                        return Err(Error::Error(format!("unrecognized order: {z_val}")));
                    }
                    b_desc_idx = matches!(z_val.as_bytes().first(), Some(b'd' | b'D'));
                }
                Some(5) => z_content = Some(z_val),
                Some(6) => z_languageid = Some(z_val),
                Some(7) => az_notindexed.push(Some(z_val)),
                _ => {
                    return Err(Error::Error(format!("unrecognized parameter: {z}")));
                }
            }
        } else {
            a_col.push(z.clone());
        }
    }
    let mut content_cols_read = false;
    if z_content.is_some() {
        z_compress = None;
        z_uncompress = None;
        if a_col.is_empty() {
            content_cols_read = true;
            let cols = content_columns(a, z_db, z_content.as_deref().unwrap_or(""))?;
            a_col = cols;
            if let Some(l) = &z_languageid
                && let Some(j) = a_col.iter().position(|c| c.eq_ignore_ascii_case(l))
            {
                a_col.remove(j);
            }
        }
    }
    if a_col.is_empty() {
        a_col.push(String::from("content"));
    }
    let tokenizer = match tokenizer {
        Some(t) => t,
        None => super::tokenizer::init_tokenizer("simple")?,
    };
    let a_prefix = prefix_parameter(z_prefix.as_deref()).map_err(|_| {
        Error::Error(format!(
            "error parsing prefix parameter: {}",
            z_prefix.as_deref().unwrap_or("")
        ))
    })?;
    // azColumn: the first token of each column definition, dequoted.
    let az_column: Vec<String> = a_col
        .iter()
        .map(|c| {
            let b = c.as_bytes();
            match super::tokenizer::next_token(b) {
                Some((s, n)) => {
                    String::from_utf8_lossy(&super::tokenizer::dequote(&b[s..s + n])).into_owned()
                }
                None => String::new(),
            }
        })
        .collect();
    let n_col = az_column.len();
    let mut ab_notindexed = vec![false; n_col];
    for (i_col, c) in az_column.iter().enumerate() {
        let n = c.len();
        for z_not in az_notindexed.iter_mut() {
            if let Some(zn) = z_not
                && n == zn.len()
                && strnicmp_eq(c.as_bytes(), zn.as_bytes(), n)
            {
                ab_notindexed[i_col] = true;
                *z_not = None;
            }
        }
    }
    if let Some(Some(z)) = az_notindexed.iter().rev().find(|z| z.is_some()) {
        return Err(Error::Error(format!("no such column: {z}")));
    }
    if z_compress.is_none() != z_uncompress.is_none() {
        let miss = if z_compress.is_none() {
            "compress"
        } else {
            "uncompress"
        };
        return Err(Error::Error(format!(
            "missing {miss} parameter in fts4 constructor"
        )));
    }
    let a_index: Vec<Fts3Index> = a_prefix
        .iter()
        .map(|&n| Fts3Index {
            n_prefix: n,
            h_pending: BTreeMap::new(),
        })
        .collect();
    let mut p = Fts3Tab {
        z_db: String::from(z_db),
        z_name: String::from(a.z_tab),
        n_column: n_col as i32,
        az_column,
        ab_notindexed,
        tokenizer,
        z_content_tbl: z_content,
        z_languageid,
        n_autoincrmerge: 0xff,
        n_leaf_add: 0,
        b_lock: 0,
        n_write: 0,
        z_read_exprlist: String::new(),
        z_write_exprlist: String::new(),
        n_node_size: 0,
        b_fts4: is_fts4,
        b_has_stat: u8::from(is_fts4),
        b_has_docsize: is_fts4 && !b_no_docsize,
        b_desc_idx,
        b_ignore_savepoint: false,
        n_pgsz: 0,
        i_savepoint: 0,
        n_index: a_index.len() as i32,
        a_index,
        n_max_pending_data: FTS3_MAX_PENDING_DATA,
        n_pending_data: 0,
        i_prev_docid: 0,
        i_prev_langid: 0,
        b_prev_delete: false,
        i_db: a.i_db,
        stmts: StmtCache::default(),
        n_shadow_changes: 0,
        b_in_txn: false,
        seg_root: Cell::new(None),
        auth: Default::default(),
    };
    p.z_read_exprlist = read_exprlist(&p, z_uncompress.as_deref());
    p.auth.read_cols = super::authstmt::read_cols(&p, z_uncompress.as_deref());
    p.auth.content_cols = content_cols_read;
    p.z_write_exprlist = write_exprlist(&p, z_compress.as_deref());
    // A legacy fts3 table may have been given a %_stat table: unknown
    // until checked (fts3SetHasStat). The xCreate of an fts3 table knows
    // it has none (`create` sets it back to 0).
    if !is_fts4 {
        p.b_has_stat = 2;
    }
    let decl = declare_vtab_sql(&p);
    Ok((p, decl))
}

/// `fts3ContentColumns`: the columns of the content table (`SELECT * FROM
/// %Q.%Q`).
fn content_columns(a: &VtabArgs<'_>, z_db: &str, z_tbl: &str) -> Result<Vec<String>> {
    let missing = || Error::Error(format!("no such table: {z_db}.{z_tbl}"));
    let Some(schema) = a.schema else {
        return Err(missing());
    };
    let obj = schema
        .objects()
        .iter()
        .find(|o| {
            o.name.eq_ignore_ascii_case(z_tbl) && o.obj_type != crate::schema::ObjectType::Index
        })
        .ok_or_else(missing)?;
    let sql = obj.sql.as_deref().ok_or_else(missing)?;
    match crate::sql::parse_one(sql) {
        Ok(crate::sql::ast::Statement::CreateTable(ct)) => {
            Ok(ct.columns.iter().map(|c| c.name.clone()).collect())
        }
        // The table itself: preparing the SELECT would call this
        // constructor again (vtab.c's VtabCtx chain check).
        Ok(crate::sql::ast::Statement::CreateVirtualTable(vt))
            if vt.name.eq_ignore_ascii_case(a.z_tab) =>
        {
            Err(Error::Error(format!(
                "vtable constructor called recursively: {}",
                a.z_tab
            )))
        }
        // A view or a virtual table: the result columns of the prepared
        // `SELECT * FROM %Q.%Q`.
        _ => {
            let z_sql = format!(
                "SELECT * FROM \"{}\"",
                super::super::vm_shadow::quote_w(z_tbl)
            );
            let stmt = crate::sql::parse_one(&z_sql)?;
            let vs = crate::vm::schema::VmSchema::of(schema, 0)?;
            let v = crate::vm::codegen::sqlite3_prepare(&stmt, vs)?;
            Ok(v.a_col_name.clone())
        }
    }
}

/// `fts3DeclareVtab`: the `CREATE TABLE` statement given to
/// `sqlite3_declare_vtab`.
fn declare_vtab_sql(p: &Fts3Tab) -> String {
    let z_langid = p.z_languageid.as_deref().unwrap_or("__langid");
    let mut cols = String::new();
    // (%Q in the C code: the parser here takes the names double-quoted.)
    for c in &p.az_column {
        cols.push_str(&quote_id(c));
        cols.push_str(", ");
    }
    format!(
        "CREATE TABLE x({cols}{} HIDDEN, docid HIDDEN, {} HIDDEN)",
        quote_id(&p.z_name),
        quote_id(z_langid)
    )
}

/// `fts3CreateTables`.
fn create_tables(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<()> {
    let name = p.z_name.clone();
    let t = |s: &str| quote_q(&format!("{name}_{s}"));
    let mut stmts = Vec::new();
    // The texts fts3CreateTables gives sqlite3_exec (for the authorizer).
    let mut c_stmts = Vec::new();
    let c_t = {
        let db = super::authstmt::qq(&p.auth_db(db));
        let name = super::authstmt::q(&p.z_name);
        move |s: &str| format!("{db}.'{name}_{s}'")
    };
    if p.z_content_tbl.is_none() {
        let mut c_cols = String::from("docid INTEGER PRIMARY KEY");
        for (i, c) in p.az_column.iter().enumerate() {
            c_cols.push_str(&format!(", 'c{i}{}'", super::authstmt::q(c)));
        }
        if p.z_languageid.is_some() {
            c_cols.push_str(", langid");
        }
        c_stmts.push(format!("CREATE TABLE {}({c_cols})", c_t("content")));
        let mut cols = String::from("docid INTEGER PRIMARY KEY");
        for (i, c) in p.az_column.iter().enumerate() {
            cols.push_str(&format!(", {}", quote_q(&format!("c{i}{c}"))));
        }
        if p.z_languageid.is_some() {
            cols.push_str(", langid");
        }
        stmts.push(format!("CREATE TABLE {}({cols})", t("content")));
    }
    stmts.push(format!(
        "CREATE TABLE {}(blockid INTEGER PRIMARY KEY, block BLOB);",
        t("segments")
    ));
    c_stmts.push(format!(
        "CREATE TABLE {}(blockid INTEGER PRIMARY KEY, block BLOB);",
        c_t("segments")
    ));
    c_stmts.push(format!(
        "CREATE TABLE {}(level INTEGER,idx INTEGER,start_block INTEGER,leaves_end_block INTEGER,end_block INTEGER,root BLOB,PRIMARY KEY(level, idx));",
        c_t("segdir")
    ));
    if p.b_has_docsize {
        c_stmts.push(format!(
            "CREATE TABLE {}(docid INTEGER PRIMARY KEY, size BLOB);",
            c_t("docsize")
        ));
    }
    stmts.push(format!(
        "CREATE TABLE {}(level INTEGER,idx INTEGER,start_block INTEGER,leaves_end_block INTEGER,end_block INTEGER,root BLOB,PRIMARY KEY(level, idx));",
        t("segdir")
    ));
    if p.b_has_docsize {
        stmts.push(format!(
            "CREATE TABLE {}(docid INTEGER PRIMARY KEY, size BLOB);",
            t("docsize")
        ));
    }
    for (s, c) in stmts.iter().zip(&c_stmts) {
        p.auth_exec(db, c)?;
        p.ddl(db, s)?;
    }
    if p.b_has_stat != 0 {
        create_stat_table(p, db)?;
    }
    Ok(())
}

/// `fts3SetHasStat`.
fn set_has_stat(p: &mut Fts3Tab, db: &VtabCtx<'_, '_>) {
    if p.b_has_stat == 2 {
        let z = format!("{}_stat", p.z_name);
        let found = db.src(p.i_db).is_some_and(|src| {
            crate::vtab::vm_shadow::master_rows(src)
                .map(|rows| crate::vtab::vm_shadow::table_root(&rows, &z).is_some())
                .unwrap_or(false)
        });
        p.b_has_stat = u8::from(found);
    }
}

/// The module error of a method: `zErrMsg` errors pass, others become
/// their result code's message.
fn method_err(e: Error) -> Error {
    e
}

/// `fts3DocidRange`.
fn docid_range(v: Option<&Mem>, dflt: i64) -> i64 {
    if let Some(m) = v {
        let mut c = m.clone();
        if c.value_type() == 3 {
            c.apply_numeric_affinity(false);
        }
        if c.value_type() == 1 {
            return c.int_value();
        }
    }
    dflt
}

impl VtabModule for Fts3Module {
    /// `fts3BestIndexMethod`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let sh = self.cell.current();
        let p = sh.tab.borrow();
        if p.b_lock != 0 {
            return Err(rc_err(SQLITE_ERROR));
        }
        let n_column = p.n_column;
        let mut i_cons: i32 = -1;
        let mut i_langid_cons: i32 = -1;
        let mut i_docid_ge: i32 = -1;
        let mut i_docid_le: i32 = -1;
        let n = info.a_constraint.len();
        if info.a_constraint_usage.len() < n {
            info.a_constraint_usage
                .resize(n, IndexConstraintUsage::default());
        }
        info.idx_num = FTS3_FULLSCAN_SEARCH;
        info.estimated_cost = 5_000_000.0;
        for i in 0..n {
            let c = info.a_constraint[i];
            if !c.usable {
                if c.op == SQLITE_INDEX_CONSTRAINT_MATCH {
                    info.idx_num = FTS3_FULLSCAN_SEARCH;
                    info.estimated_cost = 1e50;
                    info.estimated_rows = 1i64 << 50;
                    return Ok(BEST_INDEX_OK);
                }
                continue;
            }
            let b_docid = c.i_column < 0 || c.i_column == n_column + 1;
            if i_cons < 0 && c.op == SQLITE_INDEX_CONSTRAINT_EQ && b_docid {
                info.idx_num = FTS3_DOCID_SEARCH;
                info.estimated_cost = 1.0;
                i_cons = i as i32;
            }
            if c.op == SQLITE_INDEX_CONSTRAINT_MATCH && c.i_column >= 0 && c.i_column <= n_column {
                info.idx_num = FTS3_FULLTEXT_SEARCH + c.i_column;
                info.estimated_cost = 2.0;
                i_cons = i as i32;
            }
            if c.op == SQLITE_INDEX_CONSTRAINT_EQ && c.i_column == n_column + 2 {
                i_langid_cons = i as i32;
            }
            if b_docid {
                match c.op {
                    SQLITE_INDEX_CONSTRAINT_GE | SQLITE_INDEX_CONSTRAINT_GT => {
                        i_docid_ge = i as i32
                    }
                    SQLITE_INDEX_CONSTRAINT_LE | SQLITE_INDEX_CONSTRAINT_LT => {
                        i_docid_le = i as i32
                    }
                    _ => {}
                }
            }
        }
        if info.idx_num == FTS3_DOCID_SEARCH {
            info.idx_flags |= SQLITE_INDEX_SCAN_UNIQUE;
        }
        let mut i_idx = 1;
        if i_cons >= 0 {
            info.a_constraint_usage[i_cons as usize].argv_index = i_idx;
            info.a_constraint_usage[i_cons as usize].omit = true;
            i_idx += 1;
        }
        if i_langid_cons >= 0 {
            info.idx_num |= FTS3_HAVE_LANGID;
            info.a_constraint_usage[i_langid_cons as usize].argv_index = i_idx;
            i_idx += 1;
        }
        if i_docid_ge >= 0 {
            info.idx_num |= FTS3_HAVE_DOCID_GE;
            info.a_constraint_usage[i_docid_ge as usize].argv_index = i_idx;
            i_idx += 1;
        }
        if i_docid_le >= 0 {
            info.idx_num |= FTS3_HAVE_DOCID_LE;
            info.a_constraint_usage[i_docid_le as usize].argv_index = i_idx;
        }
        if info.a_order_by.len() == 1 {
            let o = info.a_order_by[0];
            if o.i_column < 0 || o.i_column == n_column + 1 {
                info.idx_str = Some(String::from(if o.desc { "DESC" } else { "ASC" }));
                info.order_by_consumed = true;
            }
        }
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        let c = Rc::new(RefCell::new(Fts3Cursor::default()));
        let sh = self.cell.current();
        let id = sh.register(&c);
        Ok(Box::new(Fts3VtabCursor {
            cell: Rc::clone(&self.cell),
            sh,
            c,
            id,
        }))
    }

    /// The xCreate half of `fts3InitVtab`: the shadow tables.
    fn create(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.cell.forget(ctx);
        let sh = self.cell.shared(ctx);
        let mut p = sh.tab.borrow_mut();
        let p = &mut *p;
        p.auth_content_cols(ctx)?;
        p.set_pgsz(ctx);
        if !p.b_fts4 {
            p.b_has_stat = 0;
        }
        create_tables(p, ctx)?;
        if let Some(ext) = ctx.env.func_host.and_then(|h| h.vtab_conn_ext()) {
            ext.created_set(p.i_db, &p.z_name);
        }
        // fts3DatabasePageSize's `PRAGMA %Q.page_size`.
        let c_sql = format!("PRAGMA {}.page_size", super::authstmt::qq(&p.auth_db(ctx)));
        p.auth_exec(ctx, &c_sql)?;
        p.b_in_txn = true;
        Ok(())
    }

    /// The statements xConnect prepares (`fts3ContentColumns`'s `SELECT *
    /// FROM %Q.%Q`, `fts3DatabasePageSize`'s `PRAGMA %Q.page_size`), when a
    /// statement being compiled first reaches the table. Not for the
    /// object `xCreate` made, which stays connected in SQLite.
    fn connect_prepare(&self, env: &ConnectEnv<'_>) -> Result<()> {
        let sh = self.cell.current();
        let mut p = sh.tab.borrow_mut();
        if p.n_pgsz != 0 || p.auth.connect_prepared {
            return Ok(());
        }
        p.auth.connect_prepared = true;
        if env
            .conn_ext()
            .is_some_and(|e| e.created_take(p.i_db, &p.z_name))
        {
            return Ok(());
        }
        let db = super::authstmt::qq(&env.db_name());
        let content = match (p.auth.content_cols, &p.z_content_tbl) {
            (true, Some(c)) => Some(format!("SELECT * FROM {db}.{}", super::authstmt::qq(c))),
            _ => None,
        };
        drop(p);
        // fts3ContentColumns: a failed prepare fails the constructor with
        // its message.
        if let Some(sql) = content
            && let Err(e) = env.prepare(&sql, false)
        {
            sh.tab.borrow_mut().auth.connect_prepared = false;
            return Err(e);
        }
        // fts3DatabasePageSize: a denied prepare makes the page size 1024;
        // an ignored one reads 0.
        match env.prepare(&format!("PRAGMA {db}.page_size"), false) {
            Err(_) => {
                let mut p = sh.tab.borrow_mut();
                p.n_pgsz = 1024;
                p.n_node_size = p.n_pgsz - 35;
            }
            Ok(answers) => {
                sh.tab.borrow_mut().auth.pgsz_ignored =
                    crate::vtab::vm_internal::any_ignored(&answers);
            }
        }
        Ok(())
    }

    /// `fts3DestroyMethod`.
    fn destroy(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let sh = self.cell.shared(ctx);
        self.cell.forget(ctx);
        if let Some(ext) = ctx.env.func_host.and_then(|h| h.vtab_conn_ext()) {
            ext.created_take(sh.tab.borrow().i_db, &sh.tab.borrow().z_name);
        }
        let mut p = sh.tab.borrow_mut();
        let p = &mut *p;
        let name = p.z_name.clone();
        let t = |s: &str| quote_q(&format!("{name}_{s}"));
        let mut stmts = vec![
            format!("DROP TABLE IF EXISTS {}", t("segments")),
            format!("DROP TABLE IF EXISTS {}", t("segdir")),
            format!("DROP TABLE IF EXISTS {}", t("docsize")),
            format!("DROP TABLE IF EXISTS {}", t("stat")),
        ];
        if p.z_content_tbl.is_none() {
            stmts.push(format!("DROP TABLE IF EXISTS {}", t("content")));
        }
        let c_t = {
            let db = super::authstmt::qq(&p.auth_db(ctx));
            let name = super::authstmt::q(&p.z_name);
            move |s: &str| format!("DROP TABLE IF EXISTS {db}.'{name}_{s}'")
        };
        let c_stmts = ["segments", "segdir", "docsize", "stat", "content"].map(c_t);
        for (s, c) in stmts.iter().zip(&c_stmts) {
            p.auth_exec(ctx, c)?;
            p.ddl(ctx, s)?;
        }
        Ok(())
    }

    fn has_update(&self) -> bool {
        true
    }

    /// `fts3UpdateMethod`.
    fn update(&self, ctx: &mut VtabCtx<'_, '_>, argv: &mut [Mem]) -> Result<i64> {
        let sh = self.cell.shared(ctx);
        let mut p = sh.tab.borrow_mut();
        let p = &mut *p;
        p.ensure_pgsz(ctx)?;
        set_has_stat(p, ctx);
        p.b_in_txn = true;
        super::update::update_method(p, ctx, argv).map_err(method_err)
    }

    /// `fts3BeginMethod`.
    fn begin(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let sh = self.cell.shared(ctx);
        let mut p = sh.tab.borrow_mut();
        // xBegin runs once per transaction (the VM's OP_VBegin calls it
        // for every statement).
        if !p.b_in_txn {
            p.n_leaf_add = 0;
        }
        set_has_stat(&mut p, ctx);
        p.b_in_txn = true;
        Ok(())
    }

    /// `fts3SyncMethod`.
    fn sync(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let sh = self.cell.shared(ctx);
        let mut p = sh.tab.borrow_mut();
        let p = &mut *p;
        if !p.b_in_txn {
            return Ok(());
        }
        const N_MIN_MERGE: u32 = 64;
        p.ensure_pgsz(ctx)?;
        let i_last_rowid = ctx.env.last_insert_rowid.get();
        let mut r = pending_terms_flush(p, ctx);
        if r.is_ok()
            && p.n_leaf_add > N_MIN_MERGE / 16
            && p.n_autoincrmerge != 0
            && p.n_autoincrmerge != 0xff
        {
            r = (|| {
                let mx_level = max_level(p, ctx)?;
                let mut a = (p.n_leaf_add as i32).wrapping_mul(mx_level);
                a += a / 2;
                if a > N_MIN_MERGE as i32 {
                    let nm = p.n_autoincrmerge;
                    super::incrmerge::incrmerge(p, ctx, a, nm)?;
                }
                Ok(())
            })();
        }
        ctx.env.last_insert_rowid.set(i_last_rowid);
        if r.is_err() {
            // The commit fails and the transaction rolls back
            // (fts3RollbackMethod): the VM, having taken the statement's
            // tables, does not call it after a failed xSync.
            pending_terms_clear(p);
            p.b_in_txn = false;
        }
        r
    }

    /// `fts3CommitMethod`.
    fn commit(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.cell.shared(ctx).tab.borrow_mut().b_in_txn = false;
        Ok(())
    }

    fn in_transaction(&self) -> bool {
        self.cell.current().tab.borrow().b_in_txn
    }

    /// `fts3RollbackMethod`.
    fn rollback(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let sh = self.cell.shared(ctx);
        let mut p = sh.tab.borrow_mut();
        pending_terms_clear(&mut p);
        p.b_in_txn = false;
        Ok(())
    }

    /// `fts3SavepointMethod`: flush the pending terms (through `INSERT
    /// INTO tbl(tbl) VALUES('flush')`).
    fn savepoint(&self, ctx: &mut VtabCtx<'_, '_>, i_savepoint: i32) -> Result<()> {
        let sh = self.cell.shared(ctx);
        let mut p = sh.tab.borrow_mut();
        let p = &mut *p;
        if !p.b_in_txn {
            return Ok(());
        }
        if !p.b_ignore_savepoint {
            savepoint_flush(p, ctx)?;
            p.i_savepoint = i_savepoint + 1;
        }
        Ok(())
    }

    /// `fts3ReleaseMethod`.
    fn release(&self, ctx: &mut VtabCtx<'_, '_>, i_savepoint: i32) -> Result<()> {
        self.cell.shared(ctx).tab.borrow_mut().i_savepoint = i_savepoint;
        Ok(())
    }

    /// `fts3RollbackToMethod`.
    fn rollback_to(&self, ctx: &mut VtabCtx<'_, '_>, i_savepoint: i32) -> Result<()> {
        let sh = self.cell.shared(ctx);
        let mut p = sh.tab.borrow_mut();
        if i_savepoint < p.i_savepoint {
            pending_terms_clear(&mut p);
        }
        Ok(())
    }

    fn has_rename(&self) -> bool {
        true
    }

    /// `fts3RenameMethod`.
    fn rename(&self, ctx: &mut VtabCtx<'_, '_>, z_new: &str) -> Result<()> {
        let sh = self.cell.shared(ctx);
        self.cell.forget(ctx);
        let mut p = sh.tab.borrow_mut();
        let p = &mut *p;
        set_has_stat(p, ctx);
        p.ensure_pgsz(ctx)?;
        pending_terms_flush(p, ctx)?;
        p.b_ignore_savepoint = true;
        let old = p.z_name.clone();
        let mut names = Vec::new();
        if p.z_content_tbl.is_none() {
            names.push("content");
        }
        if p.b_has_docsize {
            names.push("docsize");
        }
        if p.b_has_stat != 0 {
            names.push("stat");
        }
        names.push("segments");
        names.push("segdir");
        let mut r = Ok(());
        let c_db = super::authstmt::qq(&p.auth_db(ctx));
        for s in names {
            // fts3RenameMethod's text (the spacing varies by table).
            let gap = match s {
                "segments" => " ",
                "segdir" => "   ",
                _ => "  ",
            };
            let c_sql = format!(
                "ALTER TABLE {c_db}.'{}_{s}'{gap}RENAME TO '{}_{s}';",
                super::authstmt::q(&old),
                super::authstmt::q(z_new)
            );
            // An ignored ALTER TABLE renames nothing.
            if p.auth_exec_ignored(ctx, &c_sql)? {
                continue;
            }
            // (the C code quotes the names with %q; the new name is
            // written into the schema as "%w" either way)
            let sql = format!(
                "ALTER TABLE {}  RENAME TO {};",
                quote_q(&format!("{old}_{s}")),
                quote_id(&format!("{z_new}_{s}"))
            );
            if let Err(e) = p.ddl(ctx, &sql) {
                r = Err(e);
                break;
            }
        }
        p.b_ignore_savepoint = false;
        p.stmts.clear();
        r
    }

    fn has_integrity(&self) -> bool {
        true
    }

    /// `fts3IntegrityMethod`.
    fn integrity(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        z_schema: &str,
        z_tab: &str,
        _is_quick: bool,
    ) -> Result<Option<String>> {
        let sh = self.cell.shared(ctx);
        let mut p = sh.tab.borrow_mut();
        let p = &mut *p;
        p.ensure_pgsz(ctx)?;
        let n = if p.b_fts4 { 4 } else { 3 };
        match super::update::integrity_check(p, ctx) {
            Ok(true) => Ok(None),
            Ok(false) => Ok(Some(format!(
                "malformed inverted index for FTS{n} table {z_schema}.{z_tab}"
            ))),
            Err(e) => {
                let rc = err_rc(&e);
                if rc == SQLITE_ERROR || rc & 0xff == 11 {
                    let es = match rc {
                        SQLITE_ERROR => "SQL logic error",
                        _ => "database disk image is malformed",
                    };
                    Ok(Some(format!(
                        "unable to validate the inverted index for FTS{n} table {z_schema}.{z_tab}: {es}"
                    )))
                } else {
                    Err(e)
                }
            }
        }
    }

    fn take_shadow_changes(&self) -> i64 {
        core::mem::take(&mut self.cell.current().tab.borrow_mut().n_shadow_changes)
    }

    /// `fts3FindFunctionMethod`.
    fn find_function(&self, _n_arg: i32, z_name: &str) -> Option<VtabFunction> {
        let name = match z_name {
            "snippet" | "offsets" | "optimize" | "matchinfo" => z_name,
            _ => return None,
        };
        let cell = Rc::clone(&self.cell);
        let name: &'static str = match name {
            "snippet" => "snippet",
            "offsets" => "offsets",
            "optimize" => "optimize",
            _ => "matchinfo",
        };
        Some(VtabFunction {
            x_func: Rc::new(move |ctx, args, out| {
                let sh = cell.shared(ctx);
                aux_function(&sh, ctx, name, args, out)
            }),
            rc: 1,
        })
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }
}

/// `fts3FunctionArg`: the cursor of the pointer value `v`.
fn function_arg(sh: &TabShared, z_func: &str, v: &Mem) -> Result<Rc<RefCell<Fts3Cursor>>> {
    if v.flags & MEM_NULL != 0
        && v.flags & MEM_SUBTYPE != 0
        && v.e_subtype == POINTER_SUBTYPE
        && let Some(c) = sh.find(v.i)
    {
        return Ok(c);
    }
    Err(Error::Error(format!("illegal first argument to {z_func}")))
}

/// The pending-terms flush of `fts3SavepointMethod`: an `INSERT INTO
/// t(t) VALUES('flush')` when the table has pending terms.
fn savepoint_flush(p: &mut Fts3Tab, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
    if p.a_index.first().is_some_and(|ix| !ix.h_pending.is_empty()) {
        p.b_ignore_savepoint = true;
        p.ensure_pgsz(ctx)?;
        // The nested INSERT: xUpdate (nWrite++) runs the 'flush'
        // command; OP_VUpdate sets the last rowid to 0 and counts
        // one change.
        p.n_write = p.n_write.wrapping_add(1);
        let r = pending_terms_flush(p, ctx);
        p.b_ignore_savepoint = false;
        r?;
        ctx.env.last_insert_rowid.set(0);
        p.n_shadow_changes += 1;
    }
    Ok(())
}

/// The overloaded `snippet()`, `offsets()`, `matchinfo()` and
/// `optimize()` of an fts3 table.
fn aux_function(
    sh: &TabShared,
    ctx: &mut VtabCtx<'_, '_>,
    name: &str,
    args: &[Mem],
    out: &mut Mem,
) -> Result<()> {
    match name {
        "snippet" => {
            if args.len() > 6 {
                return Err(Error::Error(String::from(
                    "wrong number of arguments to function snippet()",
                )));
            }
            let c = function_arg(sh, "snippet", &args[0])?;
            let mut z_start = Some(b"<b>".to_vec());
            let mut z_end = Some(b"</b>".to_vec());
            let mut z_ellipsis = Some(b"<b>...</b>".to_vec());
            let mut i_col: i64 = -1;
            let mut n_token: i64 = 15;
            let n = args.len();
            if n >= 6 {
                n_token = args[5].int_value();
            }
            if n >= 5 {
                i_col = args[4].int_value();
            }
            if n >= 4 {
                z_ellipsis = mem_text(&args[3]);
            }
            if n >= 3 {
                z_end = mem_text(&args[2]);
            }
            if n >= 2 {
                z_start = mem_text(&args[1]);
            }
            let (Some(zs), Some(ze), Some(zel)) = (z_start, z_end, z_ellipsis) else {
                return Err(rc_err(SQLITE_NOMEM));
            };
            let mut p = sh.tab.borrow_mut();
            let p = &mut *p;
            if n_token == 0 || i_col >= i64::from(p.n_column) {
                out.set_str(b"");
                return Ok(());
            }
            let mut csr = c.borrow_mut();
            cursor_seek(p, ctx, &mut csr)?;
            let i_col = if i_col < 0 { -1 } else { i_col };
            let n_token = n_token.clamp(-64, 64);
            super::snippet::snippet(
                p,
                ctx,
                &mut csr,
                &zs,
                &ze,
                &zel,
                i_col as i32,
                n_token as i32,
                out,
            )
        }
        "offsets" => {
            let c = function_arg(sh, "offsets", &args[0])?;
            let mut p = sh.tab.borrow_mut();
            let p = &mut *p;
            let mut csr = c.borrow_mut();
            cursor_seek(p, ctx, &mut csr)?;
            super::snippet::offsets(p, ctx, &mut csr, out)
        }
        "optimize" => {
            let _c = function_arg(sh, "optimize", &args[0])?;
            let mut p = sh.tab.borrow_mut();
            let p = &mut *p;
            // Its nested statements write: a SELECT run on the read path
            // moves to the write path before anything changes.
            ctx.require_writer(p.i_db)?;
            // sqlite3Fts3Optimize's `SAVEPOINT fts3` while a statement that
            // writes is running: "cannot open savepoint", SQLITE_BUSY.
            if ctx.env.func_host.is_some_and(|h| h.vm_write_stmt_active()) {
                return Err(Error::Busy);
            }
            p.ensure_pgsz(ctx)?;
            // (The function reports the code of a failure alone:
            // sqlite3_result_error_code.)
            let denied = super::authstmt::auth_denied;
            p.auth_exec(ctx, "SAVEPOINT fts3").map_err(denied)?;
            // sqlite3Fts3Optimize: SAVEPOINT fts3 … RELEASE fts3. The
            // savepoint reaches the table when it is part of the open
            // transaction: its xSavepoint flushes the pending terms.
            if p.b_in_txn && !p.b_ignore_savepoint {
                savepoint_flush(p, ctx)?;
            }
            let mut r = do_optimize(p, ctx, true);
            if r.is_ok() {
                if let Err(e) = p.auth_exec(ctx, "RELEASE fts3") {
                    r = Err(denied(e));
                }
            } else {
                let _ = p.auth_exec(ctx, "ROLLBACK TO fts3");
                let _ = p.auth_exec(ctx, "RELEASE fts3");
            }
            match r {
                Ok(true) => out.set_str(b"Index optimized"),
                Ok(false) => out.set_str(b"Index already optimal"),
                Err(e) => return Err(e),
            }
            Ok(())
        }
        _ => {
            let c = function_arg(sh, "matchinfo", &args[0])?;
            let z_arg = if args.len() > 1 {
                mem_text(&args[1])
            } else {
                None
            };
            let mut p = sh.tab.borrow_mut();
            let p = &mut *p;
            let mut csr = c.borrow_mut();
            super::snippet::matchinfo(p, ctx, &mut csr, z_arg.as_deref(), args.len() > 1, out)
        }
    }
}

/// An open cursor.
struct Fts3VtabCursor {
    cell: Rc<ModCell>,
    sh: Rc<TabShared>,
    c: Rc<RefCell<Fts3Cursor>>,
    id: i64,
}

impl Fts3VtabCursor {
    /// `fts3NextMethod`.
    fn next_inner(
        &self,
        p: &mut Fts3Tab,
        ctx: &mut VtabCtx<'_, '_>,
        csr: &mut Fts3Cursor,
    ) -> Result<()> {
        if csr.e_search == FTS3_DOCID_SEARCH || csr.e_search == FTS3_FULLSCAN_SEARCH {
            if csr.scan_next < csr.scan.len() {
                let row = csr.scan[csr.scan_next].clone();
                csr.scan_next += 1;
                csr.i_prev_id = io::v_int(row.first());
                csr.row = Some(row);
            } else {
                csr.is_eof = true;
                csr.row = None;
            }
            Ok(())
        } else {
            eval_next(p, ctx, csr)
        }
    }
}

/// `fts3ClearCursor` (`p`: the table, to take back the content-row
/// lookup statement the cursor holds).
fn clear_cursor(p: Option<&mut Fts3Tab>, csr: &mut Fts3Cursor) {
    if let Some(p) = p {
        p.auth_seek_release(&mut csr.seek_stmt);
    }
    *csr = Fts3Cursor::default();
}

impl Drop for Fts3VtabCursor {
    /// `fts3CloseMethod`.
    fn drop(&mut self) {
        if let (Ok(mut p), Ok(mut c)) = (self.sh.tab.try_borrow_mut(), self.c.try_borrow_mut()) {
            p.auth_seek_release(&mut c.seek_stmt);
        }
    }
}

impl VtabCursor for Fts3VtabCursor {
    /// `fts3FilterMethod`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        let sh = self.cell.shared(ctx);
        if !Rc::ptr_eq(&sh, &self.sh) {
            self.id = sh.register(&self.c);
            self.sh = sh;
        }
        let sh = Rc::clone(&self.sh);
        // A reentrant query of the table (its own content table) finds it
        // borrowed by the outer one: that is C's `bLock`.
        let Ok(mut pb) = sh.tab.try_borrow_mut() else {
            return Err(rc_err(SQLITE_ERROR));
        };
        let p = &mut *pb;
        if p.b_lock != 0 {
            return Err(rc_err(SQLITE_ERROR));
        }
        p.ensure_pgsz(ctx)?;
        let mut cb = self.c.borrow_mut();
        let csr = &mut *cb;
        let e_search = idx_num & 0xFFFF;
        let mut i_idx = 0;
        let mut p_cons = None;
        let mut p_langid = None;
        let mut p_docid_ge = None;
        let mut p_docid_le = None;
        if e_search != FTS3_FULLSCAN_SEARCH {
            p_cons = argv.get(i_idx).cloned();
            i_idx += 1;
        }
        if idx_num & FTS3_HAVE_LANGID != 0 {
            p_langid = argv.get(i_idx).cloned();
            i_idx += 1;
        }
        if idx_num & FTS3_HAVE_DOCID_GE != 0 {
            p_docid_ge = argv.get(i_idx).cloned();
            i_idx += 1;
        }
        if idx_num & FTS3_HAVE_DOCID_LE != 0 {
            p_docid_le = argv.get(i_idx).cloned();
        }
        clear_cursor(Some(&mut *p), csr);
        csr.n_write = p.n_write;
        csr.i_min_docid = docid_range(p_docid_ge.as_ref(), SMALLEST_INT64);
        csr.i_max_docid = docid_range(p_docid_le.as_ref(), LARGEST_INT64);
        csr.b_desc = match idx_str {
            Some(s) => s.as_bytes().first() == Some(&b'D'),
            None => p.b_desc_idx,
        };
        csr.e_search = e_search;
        if e_search != FTS3_DOCID_SEARCH && e_search != FTS3_FULLSCAN_SEARCH {
            let i_col = e_search - FTS3_FULLTEXT_SEARCH;
            let z_query = p_cons.as_ref().and_then(mem_text);
            csr.i_langid = p_langid.as_ref().map_or(0, |l| l.int_value() as i32);
            let tokenizer = Rc::clone(&p.tokenizer);
            csr.expr = super::expr::expr_parse_top(
                &*tokenizer,
                csr.i_langid,
                &p.az_column,
                p.b_fts4,
                i_col,
                z_query.as_deref(),
            )?;
            p.b_lock += 1;
            let r = eval_start(p, ctx, csr);
            p.b_lock -= 1;
            r?;
            csr.i_prev_id = 0;
        }
        if e_search == FTS3_FULLSCAN_SEARCH {
            let c_sql = if p_docid_ge.is_some() || p_docid_le.is_some() {
                format!(
                    "SELECT {} WHERE rowid BETWEEN {} AND {} ORDER BY rowid {}",
                    p.auth_read_exprlist(ctx),
                    csr.i_min_docid,
                    csr.i_max_docid,
                    if csr.b_desc { "DESC" } else { "ASC" }
                )
            } else {
                format!(
                    "SELECT {} ORDER BY rowid {}",
                    p.auth_read_exprlist(ctx),
                    if csr.b_desc { "DESC" } else { "ASC" }
                )
            };
            p.auth_once(ctx, &c_sql)?;
            let sql = if p_docid_ge.is_some() || p_docid_le.is_some() {
                format!(
                    "SELECT {} WHERE rowid BETWEEN {} AND {} ORDER BY rowid {}",
                    p.z_read_exprlist,
                    csr.i_min_docid,
                    csr.i_max_docid,
                    if csr.b_desc { "DESC" } else { "ASC" }
                )
            } else {
                format!(
                    "SELECT {} ORDER BY rowid {}",
                    p.z_read_exprlist,
                    if csr.b_desc { "DESC" } else { "ASC" }
                )
            };
            p.b_lock += 1;
            let ign = core::mem::take(&mut p.auth.once_ign);
            let r = p.sql_raw_ignoring(ctx, &sql, &[], &ign);
            p.b_lock -= 1;
            csr.scan = r?.rows;
        } else if e_search == FTS3_DOCID_SEARCH {
            p.auth_seek_take(ctx, &mut csr.seek_stmt)?;
            let sql = format!("SELECT {} WHERE rowid = ?", p.z_read_exprlist);
            let v = p_cons.as_ref().map_or(Value::Null, Mem::to_value);
            p.b_lock += 1;
            let ign = core::mem::take(&mut p.auth.seek_ign);
            let r = p.sql_raw_ignoring(ctx, &sql, &[v], &ign);
            p.auth.seek_ign = ign;
            p.b_lock -= 1;
            csr.scan = r?.rows.into_iter().take(1).collect();
        }
        self.next_inner(p, ctx, csr)
    }

    fn next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let sh = Rc::clone(&self.sh);
        let mut pb = sh.tab.borrow_mut();
        let p = &mut *pb;
        let mut cb = self.c.borrow_mut();
        let csr = &mut *cb;
        if csr.e_search == FTS3_DOCID_SEARCH || csr.e_search == FTS3_FULLSCAN_SEARCH {
            p.b_lock += 1;
            let r = self.next_inner(p, ctx, csr);
            p.b_lock -= 1;
            r
        } else {
            self.next_inner(p, ctx, csr)
        }
    }

    /// `fts3EofMethod`.
    fn eof(&self) -> bool {
        let mut c = self.c.borrow_mut();
        if c.is_eof {
            let mut p = self.sh.tab.try_borrow_mut().ok();
            clear_cursor(p.as_deref_mut(), &mut c);
            c.is_eof = true;
        }
        c.is_eof
    }

    /// `fts3ColumnMethod`.
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let sh = Rc::clone(&self.sh);
        let mut pb = sh.tab.borrow_mut();
        let p = &mut *pb;
        let mut cb = self.c.borrow_mut();
        let csr = &mut *cb;
        let mut i_col = i;
        match i - p.n_column {
            0 => {
                // sqlite3_result_pointer(pCtx, pCsr, "fts3cursor", 0).
                out.set_null();
                out.flags |= MEM_SUBTYPE;
                out.e_subtype = POINTER_SUBTYPE;
                out.i = self.id;
                return Ok(());
            }
            1 => {
                out.set_int(csr.i_prev_id);
                return Ok(());
            }
            2 => {
                if csr.expr.is_some() {
                    out.set_int(i64::from(csr.i_langid));
                    return Ok(());
                } else if p.z_languageid.is_none() {
                    out.set_int(0);
                    return Ok(());
                }
                i_col = p.n_column;
            }
            _ => {}
        }
        if csr.e_search >= FTS3_FULLTEXT_SEARCH {
            cursor_seek(p, ctx, csr)?;
        }
        if let Some(row) = &csr.row
            && (row.len() as i32 - 1) > i_col
        {
            out.set_value(&row[(i_col + 1) as usize]);
        }
        Ok(())
    }

    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.c.borrow().i_prev_id)
    }
}
