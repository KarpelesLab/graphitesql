//! fts5_main.c: the `fts5` virtual-table module — xBestIndex, the cursors
//! (xFilter / xNext / xColumn / xRowid with the MATCH, sorted-by-rank,
//! rowid-lookup and full-scan plans), xUpdate with the special
//! `INSERT INTO t(t) VALUES(<command>)` directives, the transaction
//! methods, xFindFunction (auxiliary functions) and the
//! `Fts5ExtensionApi` given to the auxiliary functions.
//!
//! A connected table ([`Fts5Table`]) keeps its state — configuration,
//! index (with the pending-terms hash), storage totals — in a shared
//! [`TabState`], so that the state survives between the statements of a
//! transaction and is reachable from the overloaded auxiliary functions,
//! which find their cursor by id (`fts5CursorFromCsrid`) through the
//! table's [`Fts5Global`].

use super::aux::{AuxFn, Fts5ExtApi, Fts5PhraseIter, builtin_aux_functions};
use super::buffer::{
    Fts5PoslistReader, append_blob, append_varint, get_varint32, pos2column, pos2offset,
};
use super::config::{
    FTS5_CONTENT_EXTERNAL, FTS5_CONTENT_NONE, FTS5_CONTENT_NORMAL, FTS5_CONTENT_UNINDEXED,
    FTS5_DEFAULT_RANK, FTS5_DETAIL_COLUMNS, FTS5_DETAIL_FULL, FTS5_PATTERN_GLOB, FTS5_PATTERN_LIKE,
    Fts5Config, decode_locale_value, parse_rank, value_text,
};
use super::expr::Fts5Expr;
use super::index::Fts5Index;
use super::storage::{Args, Fts5Storage};
use super::tokenize::{FTS5_TOKEN_COLOCATED, FTS5_TOKENIZE_AUX};
use super::vtabio::{ShadowCache, VtabIo};
use super::{fts5_corrupt, sqlite_range};
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::schema::OE_REPLACE;
use crate::vm::vdbe::mem::{MEM_NULL, MEM_SUBTYPE, MEM_ZERO, Mem};
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::{Rc, Weak};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// The module definition.
pub(crate) const FTS5_MODULE: VtabModuleDef = VtabModuleDef {
    name: "fts5",
    x_connect: fts5_connect,
    b_constraint: false,
    e_vtab_risk: SQLITE_VTABRISK_LOW,
};

// fts5_main.c constants.
const FTS5_PLAN_MATCH: i32 = 1;
const FTS5_PLAN_SOURCE: i32 = 2;
const FTS5_PLAN_SPECIAL: i32 = 3;
const FTS5_PLAN_SORTED_MATCH: i32 = 4;
const FTS5_PLAN_SCAN: i32 = 5;
const FTS5_PLAN_ROWID: i32 = 6;

const FTS5_BI_ORDER_RANK: i32 = 0x0020;
const FTS5_BI_ORDER_ROWID: i32 = 0x0040;
const FTS5_BI_ORDER_DESC: i32 = 0x0080;

const FTS5CSR_EOF: i32 = 0x01;
const FTS5CSR_REQUIRE_CONTENT: i32 = 0x02;
const FTS5CSR_REQUIRE_DOCSIZE: i32 = 0x04;
const FTS5CSR_REQUIRE_INST: i32 = 0x08;
const FTS5CSR_REQUIRE_RESEEK: i32 = 0x20;
const FTS5CSR_REQUIRE_POSLIST: i32 = 0x40;

/// `FTS5_INSTTOKEN_SUBTYPE`.
const FTS5_INSTTOKEN_SUBTYPE: u8 = 73;

const LARGEST_INT64: i64 = i64::MAX;
const SMALLEST_INT64: i64 = i64::MIN;

fn err(z: String) -> Error {
    Error::Error(z)
}

/// `struct Fts5Global` (the part a table needs): cursor ids and the open
/// cursors (`pCsr` list), for `fts5CursorFromCsrid`.
#[derive(Debug, Default)]
pub(crate) struct Fts5Global {
    /// `iNextId`.
    next_id: Cell<i64>,
    /// The open cursors.
    csrs: RefCell<Vec<(i64, Weak<RefCell<CsrState>>)>>,
}

impl Fts5Global {
    fn register(&self, c: &Rc<RefCell<CsrState>>) -> i64 {
        let id = self.next_id.get() + 1;
        self.next_id.set(id);
        let mut l = self.csrs.borrow_mut();
        l.retain(|(_, w)| w.strong_count() > 0);
        l.push((id, Rc::downgrade(c)));
        id
    }
    fn find(&self, id: i64) -> Option<Rc<RefCell<CsrState>>> {
        self.csrs
            .borrow()
            .iter()
            .find(|(i, _)| *i == id)
            .and_then(|(_, w)| w.upgrade())
    }
    fn any_open(&self) -> bool {
        self.csrs.borrow().iter().any(|(_, w)| w.strong_count() > 0)
    }
}

/// `Fts5FullTable` (+ `Fts5Table`): the state of a connected table.
#[derive(Debug)]
pub(crate) struct TabState {
    /// `pConfig`.
    pub cfg: Fts5Config,
    /// `pIndex`.
    pub idx: Fts5Index,
    /// `pStorage`.
    pub storage: Fts5Storage,
    /// The shadow-table roots.
    pub cache: ShadowCache,
    /// The database of the table.
    pub i_db: i32,
    /// `iSavepoint`.
    pub i_savepoint: i32,
    /// `bTokenizeError`.
    pub b_tokenize_error: bool,
    /// Whether `sqlite3Fts5ConfigLoad` has run (the C xConnect does it).
    pub b_loaded: bool,
    /// The statement xConnect's `sqlite3Fts5ConfigLoad` prepares was
    /// prepared when a statement being compiled reached the table
    /// ([`VtabModule::connect_prepare`]).
    pub b_connect_prepared: bool,
    /// The table is part of the open transaction (`db->aVTrans`).
    pub b_in_txn: bool,
    /// `fts5NewTransaction`'s `sqlite3Fts5StorageReset`, deferred to the
    /// next method that has the connection.
    pub b_reset: bool,
}

/// The entry of an instance in its database handle's store (see
/// [`Fts5Table::publish`]).
#[derive(Debug)]
struct Fts5Live {
    st: Weak<RefCell<TabState>>,
    global: Rc<Fts5Global>,
}

/// A connected `fts5` table.
#[derive(Debug, Clone)]
pub(crate) struct Fts5Table {
    st: Rc<RefCell<TabState>>,
    global: Rc<Fts5Global>,
}

/// Split-borrow the state and build the shadow-table access.
macro_rules! with_io {
    ($st:expr, $ctx:expr, |$cfg:ident, $idx:ident, $storage:ident, $io:ident| $body:expr) => {{
        let st: &mut TabState = $st;
        let TabState {
            cfg: $cfg,
            idx: $idx,
            storage: $storage,
            cache,
            i_db,
            ..
        } = st;
        let name = $cfg.z_name.clone();
        let mut $io = VtabIo {
            ctx: $ctx,
            i_db: *i_db,
            z_name: &name,
            cache,
        };
        #[allow(unused_variables)]
        let _ = (&$storage, &$idx);
        $body
    }};
}

/// `fts5InitVtab` (the part without I/O): parse the arguments, load the
/// tokenizer, open the index and storage objects.
pub(crate) fn fts5_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    let z_db = match a.i_db {
        0 => String::from("main"),
        1 => String::from("temp"),
        _ => String::from("main"),
    };
    fts5_connect_db(a, &z_db)
}

fn fts5_connect_db(a: &VtabArgs<'_>, z_db: &str) -> Result<VtabConnect> {
    let mut az: Vec<&str> = vec![a.z_module, z_db, a.z_tab];
    az.extend(a.args.iter().map(|s| s.as_str()));
    let mut cfg = Fts5Config::parse(&az).map_err(err)?;
    cfg.locale_hdr = locale_header();
    cfg.load_tokenizer()?;
    let decl = cfg.declare_vtab();
    let idx = Fts5Index::new(&cfg);
    let storage = Fts5Storage::new(&cfg);
    let st = TabState {
        cfg,
        idx,
        storage,
        cache: ShadowCache::default(),
        i_db: a.i_db,
        i_savepoint: 0,
        b_tokenize_error: false,
        b_loaded: false,
        b_connect_prepared: false,
        b_in_txn: false,
        b_reset: false,
    };
    Ok(VtabConnect::new(
        decl,
        Box::new(Fts5Table {
            st: Rc::new(RefCell::new(st)),
            global: Rc::new(Fts5Global::default()),
        }),
    ))
}

/// `pGlobal->aLocaleHdr`: a 128-bit header of `fts5_locale()` blobs (the C
/// module randomizes it per connection; a fixed value is just as unlikely
/// to start a user blob).
fn locale_header() -> [u8; 16] {
    let w: [u32; 4] = [
        0xF924_976D ^ 0x5A17_3C21,
        0x1659_6E13 ^ 0x0E4D_9B72,
        0x7C80_BEAA ^ 0x31C2_5E06,
        0x9B03_A67F ^ 0x6A9F_0D58,
    ];
    let mut out = [0u8; 16];
    for (i, x) in w.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&x.to_ne_bytes());
    }
    out
}

impl TabState {
    /// The end of a method that read the structure: a configuration load
    /// that failed preparing its statement still set the default values
    /// (`sqlite3Fts5ConfigLoad`), `pgsz` among them, so the next method
    /// does not load it again unless the cookie changed.
    fn config_load_settle(&mut self) {
        if self.idx.take_config_load_failed() {
            self.cfg.load_defaults();
        }
    }

    /// The `sqlite3Fts5ConfigLoad` of xConnect, done on first use.
    fn ensure_loaded(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        // The object xCreate made (see `Fts5Table::create`): its
        // statements, and its configuration already loaded.
        let created = if self.b_loaded {
            None
        } else {
            ctx.src(self.i_db)
                .and_then(|s| s.vtab_store())
                .and_then(|store| store.borrow_mut().remove(&created_key(&self.cfg.z_name)))
                .and_then(|v| v.downcast::<CreatedState>().ok())
        };
        if let Some(c) = &created {
            *self.cache.stmts.borrow_mut() = c.0;
        }
        if self.b_reset {
            self.b_reset = false;
            with_io!(self, ctx, |cfg, idx, storage, io| storage
                .reset(idx, &mut io))?;
        }
        if self.b_loaded {
            return Ok(());
        }
        let cookie = self.cfg.i_cookie - 1;
        let prepared = created.is_some() || self.b_connect_prepared;
        with_io!(self, ctx, |cfg, idx, storage, io| {
            if !prepared {
                super::io::Fts5Io::config_load_auth(&mut io)?;
            }
            let rows = super::io::Fts5Io::config_rows(&mut io)?;
            cfg.load_rows(&rows, cookie)
        })?;
        self.b_loaded = true;
        Ok(())
    }
}

/// `sqlite3Fts5ConfigLoad` of a `SELECT k, v FROM %_config` prepared with
/// `answers` from the authorizer: an `SQLITE_IGNORE` (of the SELECT, or of
/// the read of `k` or `v`) reads no `version` row, or one whose value is
/// NULL, and the load fails.
pub(crate) fn config_load_ignored(
    answers: &[crate::vm::codegen::auth::AuthAnswer],
    z_name: &str,
) -> Result<()> {
    use crate::vm::codegen::auth::{SQLITE_IGNORE, action};
    let config = format!("{z_name}_config");
    let ignored = answers.iter().any(|(code, a1, _, _, rc)| {
        *rc == SQLITE_IGNORE
            && (*code == action::SELECT
                || (*code == action::READ
                    && a1
                        .as_deref()
                        .is_some_and(|t| t.eq_ignore_ascii_case(&config))))
    });
    if ignored {
        return Err(Error::Error(format!(
            "invalid fts5 file format (found 0, expected {} or {}) - run 'rebuild'",
            super::config::FTS5_CURRENT_VERSION,
            super::config::FTS5_CURRENT_VERSION_SECUREDELETE
        )));
    }
    Ok(())
}

/// What the object `xCreate` made hands to the next one connected (see
/// `Fts5Table::create`).
struct CreatedState(super::vtabio::Fts5Stmts);

/// The [`VtabStore`](crate::pager::write::VtabStore) key of a table's
/// [`CreatedState`].
fn created_key(z_name: &str) -> String {
    format!("fts5-created:{}", z_name.to_ascii_lowercase())
}

/// `pConfig->zDb`: the name of database `i_db` of the module call.
fn db_name(ctx: &VtabCtx<'_, '_>, i_db: i32) -> String {
    match ctx.db_names.get(i_db as usize) {
        Some(n) if !n.is_empty() => n.clone(),
        _ if i_db == 1 => String::from("temp"),
        _ => String::from("main"),
    }
}

/// `fts5IsContentless`.
fn is_contentless(cfg: &Fts5Config, b_include_unindexed: bool) -> bool {
    cfg.e_content == FTS5_CONTENT_NONE
        || (b_include_unindexed && cfg.e_content == FTS5_CONTENT_UNINDEXED)
}

/// `fts5UsePatternMatch`.
fn use_pattern_match(cfg: &Fts5Config, op: u8) -> bool {
    let e = cfg.t.e_pattern.get();
    let op = i32::from(op);
    (e == FTS5_PATTERN_GLOB && op == FTS5_PATTERN_GLOB)
        || (e == FTS5_PATTERN_LIKE && (op == FTS5_PATTERN_LIKE || op == FTS5_PATTERN_GLOB))
}

/// `sqlite3_value_text` of a register (`None` for NULL).
pub(crate) fn mem_text(m: &Mem) -> Option<Vec<u8>> {
    value_text(&m.to_value())
}

/// `sqlite3_value_nochange`.
fn mem_nochange(m: &Mem) -> bool {
    m.flags & (MEM_NULL | MEM_ZERO) == (MEM_NULL | MEM_ZERO)
}

/// `fts5GetRowidLimit`.
fn rowid_limit(v: Option<&Mem>, dflt: i64) -> i64 {
    if let Some(m) = v {
        let mut c = m.clone();
        if super::config::numeric_type_is_int(&mut c) {
            return c.int_value();
        }
    }
    dflt
}

impl VtabModule for Fts5Table {
    /// `fts5BestIndexMethod`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let st = self.st.borrow();
        let cfg = &st.cfg;
        let n_col = cfg.n_col;
        let mut idx_flags = 0;
        let mut idx_str = String::new();
        let mut i_cons = 0;
        let mut b_seen_eq = false;
        let mut b_seen_gt = false;
        let mut b_seen_lt = false;
        let mut n_seen_match = 0;
        let mut b_seen_rank = false;
        if cfg.b_lock.get() != 0 {
            return Err(err(String::from("recursively defined fts5 content table")));
        }
        let n = info.a_constraint.len();
        if info.a_constraint_usage.len() < n {
            info.a_constraint_usage
                .resize(n, IndexConstraintUsage::default());
        }
        for i in 0..n {
            let p = info.a_constraint[i];
            let i_col = p.i_column;
            if p.op == SQLITE_INDEX_CONSTRAINT_MATCH
                || (p.op == SQLITE_INDEX_CONSTRAINT_EQ && i_col >= n_col)
            {
                if !p.usable || i_col < 0 {
                    info.idx_str = Some(idx_str);
                    return Ok(BEST_INDEX_CONSTRAINT);
                }
                if i_col == n_col + 1 {
                    if b_seen_rank {
                        continue;
                    }
                    idx_str.push('r');
                    b_seen_rank = true;
                } else {
                    n_seen_match += 1;
                    idx_str.push('M');
                    idx_str.push_str(&format!("{i_col}"));
                }
                i_cons += 1;
                info.a_constraint_usage[i].argv_index = i_cons;
                info.a_constraint_usage[i].omit = true;
            } else if p.usable {
                if i_col >= 0
                    && i_col < n_col
                    && use_pattern_match(cfg, p.op)
                    && cfg.ab_unindexed[i_col as usize] == 0
                {
                    idx_str.push(if i32::from(p.op) == FTS5_PATTERN_LIKE {
                        'L'
                    } else {
                        'G'
                    });
                    idx_str.push_str(&format!("{i_col}"));
                    i_cons += 1;
                    info.a_constraint_usage[i].argv_index = i_cons;
                    n_seen_match += 1;
                } else if !b_seen_eq && p.op == SQLITE_INDEX_CONSTRAINT_EQ && i_col < 0 {
                    idx_str.push('=');
                    b_seen_eq = true;
                    i_cons += 1;
                    info.a_constraint_usage[i].argv_index = i_cons;
                }
            }
        }
        if !b_seen_eq {
            for i in 0..n {
                let p = info.a_constraint[i];
                if p.i_column < 0 && p.usable {
                    let op = p.op;
                    if op == SQLITE_INDEX_CONSTRAINT_LT || op == SQLITE_INDEX_CONSTRAINT_LE {
                        if b_seen_lt {
                            continue;
                        }
                        idx_str.push('<');
                        i_cons += 1;
                        info.a_constraint_usage[i].argv_index = i_cons;
                        b_seen_lt = true;
                    } else if op == SQLITE_INDEX_CONSTRAINT_GT || op == SQLITE_INDEX_CONSTRAINT_GE {
                        if b_seen_gt {
                            continue;
                        }
                        idx_str.push('>');
                        i_cons += 1;
                        info.a_constraint_usage[i].argv_index = i_cons;
                        b_seen_gt = true;
                    }
                }
            }
        }
        if info.a_order_by.len() == 1 {
            let i_sort = info.a_order_by[0].i_column;
            if i_sort == cfg.n_col + 1 && n_seen_match > 0 {
                idx_flags |= FTS5_BI_ORDER_RANK;
            } else if i_sort == -1 && (!info.a_order_by[0].desc || !cfg.b_tokendata) {
                idx_flags |= FTS5_BI_ORDER_ROWID;
            }
            if idx_flags & (FTS5_BI_ORDER_RANK | FTS5_BI_ORDER_ROWID) != 0 {
                info.order_by_consumed = true;
                if info.a_order_by[0].desc {
                    idx_flags |= FTS5_BI_ORDER_DESC;
                }
            }
        }
        if b_seen_eq {
            info.estimated_cost = if n_seen_match > 0 { 25000.0 } else { 25.0 };
            info.estimated_rows = 1;
            info.idx_flags |= SQLITE_INDEX_SCAN_UNIQUE;
        } else {
            let mut n_est_rows: i64;
            if n_seen_match > 0 {
                info.estimated_cost = if b_seen_lt && b_seen_gt {
                    50000.0
                } else if b_seen_lt || b_seen_gt {
                    37500.0
                } else {
                    50000.0
                };
                n_est_rows = (info.estimated_cost / 40.0) as i64;
                for _ in 1..n_seen_match {
                    info.estimated_cost *= 2.5;
                    n_est_rows /= 2;
                }
            } else {
                info.estimated_cost = if b_seen_lt && b_seen_gt {
                    750000.0
                } else if b_seen_lt || b_seen_gt {
                    2250000.0
                } else {
                    3000000.0
                };
                n_est_rows = (info.estimated_cost / 4.0) as i64;
            }
            info.estimated_rows = n_est_rows.max(1);
        }
        info.idx_num = idx_flags;
        info.idx_str = Some(idx_str);
        Ok(BEST_INDEX_OK)
    }

    /// `fts5OpenMethod`.
    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        let n_col = self.st.borrow().cfg.n_col as usize;
        let csr = Rc::new(RefCell::new(CsrState::new(n_col)));
        // fts5NewTransaction: no other cursor open on the table.
        if !self.global.any_open() {
            self.st.borrow_mut().b_reset = true;
        }
        let id = self.global.register(&csr);
        csr.borrow_mut().i_csr_id = id;
        Ok(Box::new(Fts5Cursor {
            tab: self.clone(),
            csr,
        }))
    }

    /// xConnect's `sqlite3Fts5ConfigLoad`, prepared when a statement being
    /// compiled first reaches the table (its rows are read on first use).
    /// Not for the object `xCreate` made, which stays connected in SQLite.
    fn connect_prepare(&self, env: &ConnectEnv<'_>) -> Result<()> {
        let mut st = self.st.borrow_mut();
        if st.b_connect_prepared || st.b_loaded {
            return Ok(());
        }
        st.b_connect_prepared = true;
        if env
            .conn_ext()
            .is_some_and(|e| e.created_take(st.i_db, &st.cfg.z_name))
        {
            return Ok(());
        }
        let sql = format!(
            "SELECT k, v FROM {}.'{}_config'",
            super::vtabio::qq(&env.db_name()),
            super::vtabio::q(&st.cfg.z_name)
        );
        let name = st.cfg.z_name.clone();
        drop(st);
        let r = match env.prepare(&sql, true) {
            // No message of the module's own: the code is the prepare's.
            Err(_) => Err(Error::Auth(format!("vtable constructor failed: {name}"))),
            Ok(answers) => config_load_ignored(&answers, &name),
        };
        if r.is_err() {
            // The constructor failed: the table is not connected, the next
            // statement tries again.
            self.st.borrow_mut().b_connect_prepared = false;
        }
        r
    }

    /// The `bCreate` half of `fts5InitVtab`: the shadow tables.
    fn create(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        with_io!(st, ctx, |cfg, idx, storage, io| {
            idx.create(cfg, &mut io)?;
            storage.create(cfg, idx, &mut io)?;
            Ok::<(), Error>(())
        })?;
        st.b_loaded = false;
        st.ensure_loaded(ctx)?;
        st.b_in_txn = true;
        // In SQLite the object xCreate made stays connected, with the
        // statements it prepared and the configuration it loaded; here the
        // next statement connects a new one, which takes them over.
        if let Some(ext) = ctx.env.func_host.and_then(|h| h.vtab_conn_ext()) {
            ext.created_set(st.i_db, &st.cfg.z_name);
        }
        if let Some(store) = ctx.src(st.i_db).and_then(|s| s.vtab_store()) {
            let hand = CreatedState(*st.cache.stmts.borrow());
            store.borrow_mut().insert(
                created_key(&st.cfg.z_name),
                Rc::new(hand) as Rc<dyn core::any::Any>,
            );
        }
        Ok(())
    }

    /// `fts5DestroyMethod` (`sqlite3Fts5DropAll`).
    fn destroy(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let st = self.st.borrow();
        let cfg = &st.cfg;
        if let Some(store) = ctx.src(st.i_db).and_then(|s| s.vtab_store()) {
            store.borrow_mut().remove(&created_key(&cfg.z_name));
        }
        if let Some(ext) = ctx.env.func_host.and_then(|h| h.vtab_conn_ext()) {
            ext.created_take(st.i_db, &cfg.z_name);
        }
        let mut names = vec!["data", "idx", "config"];
        if cfg.b_columnsize {
            names.push("docsize");
        }
        if cfg.e_content == FTS5_CONTENT_NORMAL || cfg.b_contentless_unindexed {
            names.push("content");
        }
        for n in names {
            // sqlite3Fts5DropAll's sqlite3_exec.
            crate::vtab::vm_internal::auth_prepare_exec(
                ctx,
                st.i_db,
                &format!(
                    "DROP TABLE IF EXISTS '{}'.'{}_{n}';",
                    db_name(ctx, st.i_db).replace('\'', "''"),
                    cfg.z_name.replace('\'', "''")
                ),
            )
            .map_err(super::vtabio::prepare_error_code)?;
            let wp = ctx.writer(st.i_db)?;
            let z = format!("{}_{}", cfg.z_name, n);
            let rows = crate::vtab::vm_shadow::master_rows(&*wp)?;
            if crate::vtab::vm_shadow::table_root(&rows, &z).is_some() {
                crate::vtab::vm_shadow::drop_table(wp, &z)?;
            }
        }
        Ok(())
    }

    fn has_update(&self) -> bool {
        true
    }

    /// `fts5UpdateMethod`.
    fn update(&self, ctx: &mut VtabCtx<'_, '_>, argv: &mut [Mem]) -> Result<i64> {
        let mut stb = self.st.borrow_mut();
        let st = &mut *stb;
        if st.b_tokenize_error {
            return Err(err(String::from("fts5 tokenizer error")));
        }
        st.ensure_loaded(ctx)?;
        // A configuration a rollback discarded (`pgsz == 0`) is loaded
        // first (sqlite3Fts5ConfigLoad, its statement prepared now), before
        // `pzErrmsg` is set: its failure reaches the statement as its code
        // alone.
        if st.cfg.pgsz == 0 {
            let r = with_io!(&mut *st, ctx, |cfg, idx, storage, io| (|| {
                cfg.load_defaults();
                super::io::Fts5Io::config_load_auth(&mut io)?;
                let rows = super::io::Fts5Io::config_rows(&mut io)?;
                let i_cookie = cfg.i_cookie;
                cfg.load_rows(&rows, i_cookie)
            })());
            r.map_err(|e| code_only(&e))?;
        }
        // The structure read of the write reloads the configuration if
        // its cookie changed.
        with_io!(&mut *st, ctx, |cfg, idx, storage, io| idx
            .load_config_early(cfg, &mut io))?;
        let errmsg = super::config::ErrmsgScope::new(&st.cfg);
        st.b_in_txn = true;
        // fts5TripCursors
        self.trip_cursors();
        let on_conflict = ctx.on_conflict;
        let vals: Vec<Value> = argv.iter().map(Mem::to_value).collect();
        let nochange: Vec<bool> = argv.iter().map(mem_nochange).collect();
        let n_arg = argv.len();
        let mut row_out = 0i64;
        let r = with_io!(st, ctx, |cfg, idx, storage, io| {
            update_inner(
                cfg,
                idx,
                storage,
                &mut io,
                &vals,
                &nochange,
                n_arg,
                on_conflict,
                &mut row_out,
            )
        });
        let r = st.cfg.errmsg_result(r);
        st.config_load_settle();
        drop(errmsg);
        let tok_err = st.storage.tokenize_error();
        if tok_err && r.is_err() {
            st.b_tokenize_error = true;
        }
        st.idx.close_reader();
        drop(stb);
        self.publish(ctx);
        r.map(|()| row_out)
    }

    /// `fts5BeginMethod`.
    fn begin(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if !self.global.any_open() {
            self.st.borrow_mut().b_reset = true;
        }
        self.st.borrow_mut().b_in_txn = true;
        Ok(())
    }

    /// `fts5SyncMethod` (+ `fts5CommitMethod`).
    fn sync(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let st = self.st.borrow_mut();
        if !st.b_in_txn {
            return Ok(());
        }
        if st.b_tokenize_error {
            return Err(err(String::from("fts5 tokenizer error")));
        }
        drop(st);
        self.trip_cursors();
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let _errmsg = super::config::ErrmsgScope::new(&st.cfg);
        st.ensure_loaded(ctx)?;
        let r = with_io!(st, ctx, |cfg, idx, storage, io| storage
            .sync(cfg, idx, &mut io));
        st.config_load_settle();
        st.cfg.errmsg_result(r)?;
        st.b_in_txn = false;
        Ok(())
    }

    fn has_rename(&self) -> bool {
        true
    }

    /// `fts5RenameMethod` (`sqlite3Fts5StorageRename`).
    fn rename(&self, ctx: &mut VtabCtx<'_, '_>, z_new: &str) -> Result<()> {
        self.sync(ctx)?;
        let st = self.st.borrow();
        let cfg = &st.cfg;
        let mut tails = vec!["data", "idx", "config"];
        if cfg.b_columnsize {
            tails.push("docsize");
        }
        if cfg.e_content == FTS5_CONTENT_NORMAL || cfg.b_contentless_unindexed {
            tails.push("content");
        }
        for t in tails {
            // fts5StorageRenameOne's sqlite3_exec (an ignored ALTER TABLE
            // renames nothing).
            let answers = crate::vtab::vm_internal::auth_prepare_answers(
                ctx,
                &format!(
                    "ALTER TABLE '{}'.'{}_{t}' RENAME TO '{}_{t}';",
                    db_name(ctx, st.i_db).replace('\'', "''"),
                    cfg.z_name.replace('\'', "''"),
                    z_new.replace('\'', "''")
                ),
                false,
            )
            .map_err(super::vtabio::prepare_error_code)?;
            if crate::vtab::vm_internal::ign_flags(&answers) & crate::vtab::vm_internal::IGN_OTHER
                != 0
            {
                continue;
            }
            let wp = ctx.writer(st.i_db)?;
            crate::vtab::vm_shadow::rename_table(
                wp,
                &format!("{}_{}", cfg.z_name, t),
                &format!("{z_new}_{t}"),
            )?;
        }
        st.cache.reset();
        Ok(())
    }

    fn has_integrity(&self) -> bool {
        true
    }

    /// `fts5IntegrityMethod`.
    fn integrity(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        z_schema: &str,
        z_tab: &str,
        _is_quick: bool,
    ) -> Result<Option<String>> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        st.ensure_loaded(ctx)?;
        // `pConfig->pzErrmsg = pzErr`: a message the check records is
        // the result (a corruption it found is no error then).
        let errmsg = super::config::ErrmsgScope::new(&st.cfg);
        let r = with_io!(st, ctx, |cfg, idx, storage, io| storage
            .integrity(cfg, idx, &mut io, 0));
        let msg = st.cfg.err_msg.borrow_mut().take();
        st.config_load_settle();
        drop(errmsg);
        st.idx.close_reader();
        // fts5IntegrityMethod: a corruption is reported as the check's
        // result; any other error fails the statement (OP_VCheck), with
        // its code alone.
        match (r, msg) {
            (Ok(()), Some(m)) => Ok(Some(m)),
            (Err(e), Some(m)) if e.is_corrupt() => Ok(Some(m)),
            (Ok(()), None) => Ok(None),
            (Err(e), None) if e.is_corrupt() => Ok(Some(format!(
                "malformed inverted index for FTS5 table {z_schema}.{z_tab}"
            ))),
            (Err(e), _) => Err(code_only(&e)),
        }
    }

    /// `fts5CommitMethod` (a no-op: xSync flushed).
    fn commit(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.st.borrow_mut().b_in_txn = false;
        Ok(())
    }

    /// `fts5RollbackMethod`.
    fn in_transaction(&self) -> bool {
        self.st.borrow().b_in_txn
    }

    fn rollback(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if !self.st.borrow().b_in_txn {
            return Ok(());
        }
        self.trip_cursors();
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        let r = with_io!(st, ctx, |cfg, idx, storage, io| storage
            .rollback(cfg, idx, &mut io));
        st.cfg.pgsz = 0;
        st.b_tokenize_error = false;
        st.b_in_txn = false;
        r
    }

    /// `fts5SavepointMethod`.
    fn savepoint(&self, ctx: &mut VtabCtx<'_, '_>, i_savepoint: i32) -> Result<()> {
        if !self.st.borrow().b_in_txn {
            return Ok(());
        }
        self.flush(ctx)?;
        self.st.borrow_mut().i_savepoint = i_savepoint + 1;
        Ok(())
    }

    /// `fts5ReleaseMethod`.
    fn release(&self, ctx: &mut VtabCtx<'_, '_>, i_savepoint: i32) -> Result<()> {
        if !self.st.borrow().b_in_txn {
            return Ok(());
        }
        if i_savepoint + 1 < self.st.borrow().i_savepoint {
            self.flush(ctx)?;
            self.st.borrow_mut().i_savepoint = i_savepoint;
        }
        Ok(())
    }

    /// `fts5RollbackToMethod`.
    fn rollback_to(&self, ctx: &mut VtabCtx<'_, '_>, i_savepoint: i32) -> Result<()> {
        if !self.st.borrow().b_in_txn {
            return Ok(());
        }
        self.trip_cursors();
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        if i_savepoint < st.i_savepoint {
            st.cfg.pgsz = 0;
            with_io!(st, ctx, |cfg, idx, storage, io| storage
                .rollback(cfg, idx, &mut io))?;
        }
        Ok(())
    }

    fn constraint_support(&self) -> Option<bool> {
        Some(self.st.borrow().cfg.e_content == FTS5_CONTENT_NORMAL)
    }

    fn as_any(&self) -> Option<&dyn core::any::Any> {
        Some(self)
    }

    /// `fts5FindFunctionMethod`.
    fn find_function(&self, _n_arg: i32, z_name: &str) -> Option<VtabFunction> {
        let (name, f) = builtin_aux_functions()
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(z_name))
            .copied()?;
        let tab = self.clone();
        Some(VtabFunction {
            x_func: Rc::new(move |ctx, args, out| tab.api_callback(ctx, name, f, args, out)),
            rc: 1,
        })
    }
}

/// The error of an auxiliary function (or of the nested statement of
/// `fts5CursorFirstSorted`) as the statement sees it: its result code
/// alone, with that code's own message rather than the table's `zErrMsg`.
fn aux_error_code(e: Error) -> Error {
    match e {
        Error::Corrupt(_) | Error::CorruptCode(..) => fts5_corrupt(),
        e => e,
    }
}

/// An error as its result code alone (`sqlite3ErrStr(rc)`), for a
/// failure no message is recorded for.
fn code_only(e: &Error) -> Error {
    match e {
        Error::Corrupt(_) | Error::CorruptCode(..) => fts5_corrupt(),
        Error::Error(_) | Error::ErrorAt(..) => Error::Error(errstr(e)),
        e => e.clone(),
    }
}

/// `sqlite3_errstr` of an error.
fn errstr(e: &Error) -> String {
    match e {
        // An internal statement the authorizer denied (`SQLITE_AUTH`).
        Error::Error(m) | Error::ErrorAt(m, _)
            if m == "authorization denied"
                || m == "not authorized"
                || (m.starts_with("access to ") && m.ends_with(" is prohibited")) =>
        {
            String::from("authorization denied")
        }
        Error::Error(_) | Error::ErrorAt(..) => String::from("SQL logic error"),
        Error::Abort(_) => String::from("query aborted"),
        _ => alloc::string::ToString::to_string(e),
    }
}

/// The body of `fts5UpdateMethod` (after the state checks).
#[allow(clippy::too_many_arguments)]
fn update_inner(
    cfg: &mut Fts5Config,
    idx: &mut Fts5Index,
    storage: &mut Fts5Storage,
    io: &mut VtabIo,
    vals: &[Value],
    nochange: &[bool],
    n_arg: usize,
    on_conflict: u8,
    p_rowid: &mut i64,
) -> Result<()> {
    let n_col = cfg.n_col as usize;
    let ap = Args { vals, nochange };
    let v = |i: usize| vals.get(i).cloned().unwrap_or(Value::Null);
    let e_type0_null = matches!(v(0), Value::Null);
    if e_type0_null && n_arg > 2 + n_col && !matches!(v(2 + n_col), Value::Null) {
        // A "special" INSERT op.
        let z = value_text(&v(2 + n_col)).unwrap_or_default();
        let z = String::from_utf8_lossy(&z).into_owned();
        if cfg.e_content != FTS5_CONTENT_NORMAL && z.eq_ignore_ascii_case("delete") {
            if cfg.b_contentless_delete {
                return Err(err(String::from(
                    "'delete' may not be used with a contentless_delete=1 table",
                )));
            }
            // fts5SpecialDelete
            if let Value::Integer(i_del) = v(1) {
                storage.delete(cfg, idx, io, i_del, Some(&vals[2..2 + n_col]), false)?;
            }
            return Ok(());
        }
        return special_insert(cfg, idx, storage, io, &z, &v(2 + n_col + 1));
    }
    let mut e_conflict_replace = false;
    if cfg.e_content == FTS5_CONTENT_NORMAL || cfg.b_contentless_delete {
        e_conflict_replace = on_conflict == OE_REPLACE;
    }
    if n_arg == 1 {
        if is_contentless(cfg, true) && !cfg.b_contentless_delete {
            return Err(err(format!(
                "cannot DELETE from contentless fts5 table: {}",
                cfg.z_name
            )));
        }
        let i_del = int_value(&v(0));
        return storage.delete(cfg, idx, io, i_del, None, false);
    }
    let e_type1_int = {
        let mut m = Mem::null();
        m.set_value(&v(1));
        super::config::numeric_type_is_int(&mut m)
    };
    if !cfg.b_locale {
        for ii in 0..n_col {
            if cfg.is_locale_value(&v(ii + 2)) {
                return Err(err(String::from("fts5_locale() requires locale=1")));
            }
        }
    }
    if e_type0_null {
        if e_conflict_replace && e_type1_int {
            let i_new = int_value(&v(1));
            storage.delete(cfg, idx, io, i_new, None, false)?;
        }
        *p_rowid = storage.content_insert(cfg, idx, io, false, ap)?;
        return storage.index_insert(cfg, idx, io, ap, *p_rowid);
    }
    // UPDATE
    let i_old = int_value(&v(0));
    let i_new = int_value(&v(1));
    let mut b_content = false;
    if is_contentless(cfg, true) {
        contentless_update(cfg, ap, i_old != i_new, &mut b_content)?;
    }
    let r = (|| {
        if !e_type1_int {
            return Err(super::sqlite_mismatch());
        }
        if i_old != i_new {
            if e_conflict_replace {
                storage.delete(cfg, idx, io, i_old, None, true)?;
                storage.delete(cfg, idx, io, i_new, None, false)?;
                *p_rowid = storage.content_insert(cfg, idx, io, false, ap)?;
                storage.index_insert(cfg, idx, io, ap, *p_rowid)
            } else {
                storage.find_delete_row(cfg, io, i_old)?;
                *p_rowid = storage.content_insert(cfg, idx, io, false, ap)?;
                storage.delete(cfg, idx, io, i_old, None, false)?;
                storage.index_insert(cfg, idx, io, ap, *p_rowid)
            }
        } else if b_content {
            storage.find_delete_row(cfg, io, i_old)?;
            *p_rowid = storage.content_insert(cfg, idx, io, true, ap)?;
            Ok(())
        } else {
            storage.delete(cfg, idx, io, i_old, None, true)?;
            *p_rowid = storage.content_insert(cfg, idx, io, false, ap)?;
            storage.index_insert(cfg, idx, io, ap, *p_rowid)
        }
    })();
    storage.release_delete_row();
    r
}

fn int_value(v: &Value) -> i64 {
    let mut m = Mem::null();
    m.set_value(v);
    m.int_value()
}

/// `fts5ContentlessUpdate`.
fn contentless_update(
    cfg: &Fts5Config,
    ap: Args<'_>,
    b_rowid_modified: bool,
    pb_content: &mut bool,
) -> Result<()> {
    let mut b_seen_index = 0;
    let mut b_seen_index_nc = 0;
    for ii in 0..cfg.n_col as usize {
        if cfg.ab_unindexed[ii] == 0 {
            if ap.nochange.get(ii + 2).copied().unwrap_or(false) {
                b_seen_index_nc += 1;
            } else {
                b_seen_index += 1;
            }
        }
    }
    if b_seen_index == 0 && !b_rowid_modified {
        *pb_content = true;
        Ok(())
    } else if b_seen_index_nc > 0 || !cfg.b_contentless_delete {
        Err(err(if cfg.b_contentless_delete {
            format!(
                "cannot UPDATE a subset of columns on fts5 contentless-delete table: {}",
                cfg.z_name
            )
        } else {
            format!("cannot UPDATE contentless fts5 table: {}", cfg.z_name)
        }))
    } else {
        Ok(())
    }
}

/// `fts5SpecialInsert`.
fn special_insert(
    cfg: &mut Fts5Config,
    idx: &mut Fts5Index,
    storage: &mut Fts5Storage,
    io: &mut VtabIo,
    z_cmd: &str,
    p_val: &Value,
) -> Result<()> {
    let mut b_load_config = false;
    let cmd = z_cmd.to_ascii_lowercase();
    match cmd.as_str() {
        "delete-all" => {
            if cfg.e_content == FTS5_CONTENT_NORMAL {
                return Err(err(String::from(
                    "'delete-all' may only be used with a contentless or external content fts5 table",
                )));
            }
            storage.delete_all(cfg, idx, io)?;
            b_load_config = true;
        }
        "rebuild" => {
            if is_contentless(cfg, true) {
                return Err(err(String::from(
                    "'rebuild' may not be used with a contentless fts5 table",
                )));
            }
            storage.rebuild(cfg, idx, io)?;
            b_load_config = true;
        }
        "optimize" => storage.optimize(cfg, idx, io)?,
        "merge" => {
            let n = int_value(p_val) as i32;
            storage.merge(cfg, idx, io, n)?;
        }
        "integrity-check" => {
            let n = int_value(p_val) as i32;
            storage.integrity(cfg, idx, io, n)?;
        }
        "flush" => storage.sync(cfg, idx, io)?,
        _ => {
            storage.sync(cfg, idx, io)?;
            idx.load_config(cfg, io)?;
            cfg.b_errmsg.set(true);
            let r = cfg.set_value(z_cmd, p_val, true);
            cfg.b_errmsg.set(false);
            let msg = cfg.err_msg.borrow_mut().take();
            let b_error = match r {
                Ok(b) => b,
                Err(e) => return Err(msg.map(Error::Error).unwrap_or(e)),
            };
            if b_error {
                return Err(err(String::from("SQL logic error")));
            }
            storage.config_value(cfg, idx, io, z_cmd, Some(p_val), 0)?;
        }
    }
    if b_load_config {
        cfg.i_cookie -= 1;
        idx.load_config(cfg, io)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Cursors
// ---------------------------------------------------------------------

/// `Fts5Sorter`: the materialized `ORDER BY rank` result.
#[derive(Debug, Default)]
struct Sorter {
    /// `(rowid, position-list blob)` of each row, in output order.
    rows: Vec<(i64, Vec<u8>)>,
    /// The current row.
    pos: usize,
    /// `aIdx[]`: end offsets of each phrase's list in the current blob.
    a_idx: Vec<usize>,
    /// The start of the lists in the current blob (after the varints).
    i_start: usize,
}

/// `Fts5Cursor` (all but the base class).
#[derive(Debug)]
pub(crate) struct CsrState {
    i_csr_id: i64,
    a_column_size: Vec<i32>,
    e_plan: i32,
    b_desc: bool,
    i_first_rowid: i64,
    i_last_rowid: i64,
    /// The content rows of a scan (`pStmt` of FTS5_PLAN_SCAN / ROWID).
    scan: Vec<Vec<Value>>,
    scan_pos: usize,
    /// The content row of the current row of a MATCH plan.
    row: Option<Vec<Value>>,
    expr: Option<Rc<RefCell<Fts5Expr>>>,
    sorter: Option<Sorter>,
    csrflags: i32,
    i_special: i64,
    z_rank: Option<String>,
    z_rank_args: Option<String>,
    p_rank: Option<(&'static str, AuxFn)>,
    ap_rank_arg: Vec<Mem>,
    p_aux: Option<&'static str>,
    auxdata: Vec<(&'static str, Option<Rc<dyn core::any::Any>>)>,
    a_inst: Vec<i32>,
    n_inst_count: i32,
    /// `pStmt`: the storage statement the cursor took
    /// (`sqlite3Fts5StorageStmt`): its `FTS5_STMT_*` and state.
    p_stmt: Option<(usize, crate::vtab::vm_internal::StmtSlot)>,
}

impl CsrState {
    fn new(n_col: usize) -> CsrState {
        CsrState {
            i_csr_id: 0,
            a_column_size: vec![0; n_col],
            e_plan: 0,
            b_desc: false,
            i_first_rowid: 0,
            i_last_rowid: 0,
            scan: Vec::new(),
            scan_pos: 0,
            row: None,
            expr: None,
            sorter: None,
            csrflags: 0,
            i_special: 0,
            z_rank: None,
            z_rank_args: None,
            p_rank: None,
            ap_rank_arg: Vec::new(),
            p_aux: None,
            auxdata: Vec::new(),
            a_inst: Vec::new(),
            n_inst_count: 0,
            p_stmt: None,
        }
    }

    /// `fts5StmtType`.
    fn stmt_type(&self) -> usize {
        if self.e_plan == FTS5_PLAN_SCAN {
            if self.b_desc {
                super::vtabio::FTS5_STMT_SCAN_DESC
            } else {
                super::vtabio::FTS5_STMT_SCAN_ASC
            }
        } else {
            super::vtabio::FTS5_STMT_LOOKUP
        }
    }

    /// The `memset(&pCsr->ePlan, 0, …)` of `fts5FreeCursorComponents`.
    fn reset(&mut self) {
        let id = self.i_csr_id;
        let n = self.a_column_size.len();
        *self = CsrState::new(n);
        self.i_csr_id = id;
    }

    /// `fts5CsrNewrow`.
    fn newrow(&mut self) {
        self.csrflags |= FTS5CSR_REQUIRE_CONTENT
            | FTS5CSR_REQUIRE_DOCSIZE
            | FTS5CSR_REQUIRE_INST
            | FTS5CSR_REQUIRE_POSLIST;
    }

    fn eof(&self) -> bool {
        self.csrflags & FTS5CSR_EOF != 0
    }

    /// `fts5CursorRowid`.
    fn rowid(&self) -> i64 {
        if let Some(s) = &self.sorter {
            return s.rows.get(s.pos).map_or(0, |r| r.0);
        }
        if self.e_plan >= FTS5_PLAN_SCAN {
            return match self.scan.get(self.scan_pos).and_then(|r| r.first()) {
                Some(Value::Integer(i)) => *i,
                Some(v) => int_value(v),
                None => 0,
            };
        }
        self.expr.as_ref().map_or(0, |e| e.borrow().rowid())
    }

    /// The content row of the current row (`pStmt`'s columns), if loaded.
    fn content(&self) -> Option<&Vec<Value>> {
        if self.e_plan >= FTS5_PLAN_SCAN && self.sorter.is_none() {
            self.scan.get(self.scan_pos)
        } else {
            self.row.as_ref()
        }
    }
}

/// A cursor (`sqlite3_vtab_cursor`).
pub(crate) struct Fts5Cursor {
    tab: Fts5Table,
    csr: Rc<RefCell<CsrState>>,
}

impl Drop for Fts5Cursor {
    /// `fts5CloseMethod`'s `fts5FreeCursorComponents`: the storage
    /// statement goes back to the table.
    fn drop(&mut self) {
        if let Ok(mut c) = self.csr.try_borrow_mut() {
            self.tab.release_stmt(&mut c);
        }
    }
}

impl Fts5Table {
    /// `sqlite3Fts5StorageStmtRelease` of the statement cursor `c` holds.
    fn release_stmt(&self, c: &mut CsrState) {
        if let Some((e, slot)) = c.p_stmt.take()
            && let Ok(st) = self.st.try_borrow()
        {
            super::vtabio::storage_stmt_release(&st.cache, e, slot);
        }
    }

    /// `fts5TripCursors`.
    fn trip_cursors(&self) {
        for (_, w) in self.global.csrs.borrow().iter() {
            if let Some(c) = w.upgrade()
                && let Ok(mut c) = c.try_borrow_mut()
                && c.e_plan == FTS5_PLAN_MATCH
            {
                c.csrflags |= FTS5CSR_REQUIRE_RESEEK;
            }
        }
    }

    /// `fts5ApiCallback`.
    fn api_callback(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        name: &'static str,
        f: AuxFn,
        args: &[Mem],
        out: &mut Mem,
    ) -> Result<()> {
        let i_csr_id = args.first().map_or(0, Mem::int_value);
        let csr = self.global.find(i_csr_id);
        let Some(csr) = csr else {
            return Err(err(format!("no such cursor: {i_csr_id}")));
        };
        let mut c = csr.borrow_mut();
        if c.e_plan == 0 || c.e_plan == FTS5_PLAN_SPECIAL {
            return Err(err(format!("no such cursor: {i_csr_id}")));
        }
        // An error code of the API (fts5SeekCursor's missing row, …)
        // reaches the statement as `sqlite3_result_error_code`: with the
        // code's own message, not the table's `zErrMsg`.
        self.api_invoke(ctx, &mut c, (name, f), &args[1..], out)
            .map_err(aux_error_code)
    }

    /// `fts5ApiInvoke`.
    fn api_invoke(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        c: &mut CsrState,
        aux: (&'static str, AuxFn),
        args: &[Mem],
        out: &mut Mem,
    ) -> Result<()> {
        c.p_aux = Some(aux.0);
        let mut api = Api {
            tab: self,
            csr: c,
            ctx,
        };
        let r = (aux.1)(&mut api, args, out);
        api.csr.p_aux = None;
        r
    }

    /// `fts5CursorFirst`.
    fn cursor_first(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        c: &mut CsrState,
        b_desc: bool,
    ) -> Result<()> {
        let expr = c.expr.clone().expect("expr");
        let mut st = self.st.borrow_mut();
        let r = with_io!(&mut *st, ctx, |cfg, idx, storage, io| expr
            .borrow_mut()
            .first(idx, cfg, &mut io, c.i_first_rowid, c.i_last_rowid, b_desc));
        if expr.borrow().eof() {
            c.csrflags |= FTS5CSR_EOF;
        }
        c.newrow();
        r
    }

    /// `fts5NextMethod`.
    fn cursor_next(&self, ctx: &mut VtabCtx<'_, '_>, c: &mut CsrState) -> Result<()> {
        if c.e_plan == FTS5_PLAN_MATCH
            && self.st.borrow().cfg.b_tokendata
            && let Some(e) = &c.expr
        {
            e.borrow_mut().clear_tokens();
        }
        if c.e_plan < 3 {
            let mut b_skip = false;
            self.cursor_reseek(ctx, c, &mut b_skip)?;
            if b_skip {
                return Ok(());
            }
            let expr = c.expr.clone().expect("expr");
            let mut st = self.st.borrow_mut();
            let last = c.i_last_rowid;
            with_io!(&mut *st, ctx, |cfg, idx, storage, io| expr
                .borrow_mut()
                .next(idx, cfg, &mut io, last))?;
            if expr.borrow().eof() {
                c.csrflags |= FTS5CSR_EOF;
            }
            c.newrow();
            return Ok(());
        }
        match c.e_plan {
            FTS5_PLAN_SPECIAL => {
                c.csrflags |= FTS5CSR_EOF;
            }
            FTS5_PLAN_SORTED_MATCH => {
                self.sorter_next(c);
            }
            _ => {
                c.scan_pos += 1;
                if c.scan_pos >= c.scan.len() {
                    c.csrflags |= FTS5CSR_EOF;
                } else {
                    c.csrflags |= FTS5CSR_REQUIRE_DOCSIZE;
                }
            }
        }
        Ok(())
    }

    /// `fts5CursorReseek`.
    fn cursor_reseek(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        c: &mut CsrState,
        pb_skip: &mut bool,
    ) -> Result<()> {
        if c.csrflags & FTS5CSR_REQUIRE_RESEEK != 0 {
            let b_desc = c.b_desc;
            let expr = c.expr.clone().expect("expr");
            let i_rowid = expr.borrow().rowid();
            let last = c.i_last_rowid;
            let mut st = self.st.borrow_mut();
            with_io!(&mut *st, ctx, |cfg, idx, storage, io| expr
                .borrow_mut()
                .first(idx, cfg, &mut io, i_rowid, last, b_desc))?;
            if i_rowid != expr.borrow().rowid() {
                *pb_skip = true;
            }
            c.csrflags &= !FTS5CSR_REQUIRE_RESEEK;
            c.newrow();
            if expr.borrow().eof() {
                c.csrflags |= FTS5CSR_EOF;
                *pb_skip = true;
            }
        }
        Ok(())
    }

    /// `fts5SorterNext`.
    fn sorter_next(&self, c: &mut CsrState) {
        if let Some(s) = c.sorter.as_mut() {
            s.pos += 1;
        }
        self.sorter_load(c);
    }

    /// Load the current row of the sorter (the body of `fts5SorterNext`
    /// after `sqlite3_step`).
    fn sorter_load(&self, c: &mut CsrState) {
        let n_phrase = c.expr.as_ref().map_or(0, |e| e.borrow().phrase_count()) as usize;
        let s = c.sorter.as_mut().expect("sorter");
        if s.pos >= s.rows.len() {
            c.csrflags |= FTS5CSR_EOF | FTS5CSR_REQUIRE_CONTENT;
            return;
        }
        let blob = &s.rows[s.pos].1;
        s.a_idx = vec![0; n_phrase];
        s.i_start = 0;
        if !blob.is_empty() {
            let mut a = 0usize;
            let mut i_off = 0usize;
            for i in 0..n_phrase.saturating_sub(1) {
                let (v, n) = get_varint32(&blob[a.min(blob.len())..]);
                a += n;
                i_off += v as usize;
                s.a_idx[i] = i_off;
            }
            if n_phrase > 0 {
                s.a_idx[n_phrase - 1] = blob.len().saturating_sub(a);
            }
            s.i_start = a;
        }
        c.newrow();
    }

    /// `fts5CursorFirstSorted`: run the query with the rank function as the
    /// sort key (the C module runs `SELECT rowid, rank FROM t ORDER BY
    /// <rank>(t, <args>)` with this cursor as the `FTS5_PLAN_SOURCE`; the
    /// rows come out in that order — a stable sort on the rank, ties in
    /// rowid order).
    fn cursor_first_sorted(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        c: &mut CsrState,
        b_desc: bool,
    ) -> Result<()> {
        // The source cursor.
        let n_col = self.st.borrow().cfg.n_col as usize;
        // fts5CursorFirstSorted's statement on the table itself, prepared
        // for each query.
        let ign = {
            let st = self.st.borrow();
            let (cfg, i_db) = (&st.cfg, st.i_db);
            let sql = format!(
                "SELECT rowid, rank FROM '{}'.'{}' ORDER BY {}(\"{}\"{}{}) {}",
                db_name(ctx, i_db).replace('\'', "''"),
                cfg.z_name.replace('\'', "''"),
                c.z_rank.as_deref().unwrap_or("bm25"),
                cfg.z_name.replace('"', "\"\""),
                if c.z_rank_args.is_some() { ", " } else { "" },
                c.z_rank_args.as_deref().unwrap_or(""),
                if b_desc { "DESC" } else { "ASC" }
            );
            drop(st);
            let _ = i_db;
            let answers = crate::vtab::vm_internal::auth_prepare_answers(ctx, &sql, false)?;
            crate::vtab::vm_internal::IgnInfo::of(&answers)
        };
        // The rows come from that nested statement, whose error reaches
        // this one as a result code alone.
        let _errmsg = super::config::ErrmsgScope::set(&self.st.borrow().cfg, false);
        let src = Rc::new(RefCell::new(CsrState::new(n_col)));
        let id = self.global.register(&src);
        let rank_fn = self.find_rank_function(ctx, c)?;
        let mut rows: Vec<(Mem, i64, Vec<u8>)> = Vec::new();
        let r = (|| -> Result<()> {
            let mut s = src.borrow_mut();
            s.i_csr_id = id;
            s.e_plan = FTS5_PLAN_SOURCE;
            s.expr = c.expr.clone();
            if c.b_desc {
                s.i_last_rowid = c.i_first_rowid;
                s.i_first_rowid = c.i_last_rowid;
            } else {
                s.i_last_rowid = c.i_last_rowid;
                s.i_first_rowid = c.i_first_rowid;
            }
            self.cursor_first(ctx, &mut s, false)?;
            while !s.eof() {
                let mut key = Mem::null();
                let args = c.ap_rank_arg.clone();
                self.api_invoke(ctx, &mut s, rank_fn, &args, &mut key)?;
                let blob = self.poslist_blob(&mut s)?;
                // The statement's `SQLITE_IGNORE`d reads: a NULL rowid
                // (read as 0) or rank (the position lists, as a blob).
                let rowid = if ign.read_ignored(0) { 0 } else { s.rowid() };
                let blob = if ign.read_ignored(1) {
                    Vec::new()
                } else {
                    blob
                };
                if ign.flags & crate::vtab::vm_internal::IGN_SELECT == 0 {
                    rows.push((key, rowid, blob));
                }
                self.cursor_next(ctx, &mut s)?;
            }
            Ok(())
        })();
        r.map_err(aux_error_code)?;
        // The SQLite sorter is stable: ties keep the scan order.
        rows.sort_by(|a, b| {
            let o = crate::vm::vdbe::mem::sqlite3_mem_compare(&a.0, &b.0, None);
            let o = if b_desc { -o } else { o };
            o.cmp(&0)
        });
        c.sorter = Some(Sorter {
            rows: rows.into_iter().map(|(_, r, b)| (r, b)).collect(),
            ..Sorter::default()
        });
        self.sorter_load(c);
        Ok(())
    }

    /// `fts5PoslistBlob`.
    fn poslist_blob(&self, c: &mut CsrState) -> Result<Vec<u8>> {
        let e_detail = self.st.borrow().cfg.e_detail;
        let expr = c.expr.clone().expect("expr");
        let mut e = expr.borrow_mut();
        let n_phrase = e.phrase_count();
        let mut val = Vec::new();
        match e_detail {
            FTS5_DETAIL_FULL => {
                for i in 0..n_phrase - 1 {
                    let n = e.poslist(i).len();
                    append_varint(&mut val, n as i64);
                }
                for i in 0..n_phrase {
                    let p = e.poslist(i).to_vec();
                    append_blob(&mut val, &p);
                }
            }
            FTS5_DETAIL_COLUMNS => {
                for i in 0..n_phrase - 1 {
                    let n = e.phrase_collist(i)?.len();
                    append_varint(&mut val, n as i64);
                }
                for i in 0..n_phrase {
                    let p = e.phrase_collist(i)?;
                    append_blob(&mut val, &p);
                }
            }
            _ => {}
        }
        Ok(val)
    }

    /// `fts5FindRankFunction`.
    fn find_rank_function(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        c: &mut CsrState,
    ) -> Result<(&'static str, AuxFn)> {
        if let Some(p) = c.p_rank {
            return Ok(p);
        }
        if let Some(args) = c.z_rank_args.clone() {
            c.ap_rank_arg = eval_constant_list(ctx, &args)?;
        }
        let z_rank = c
            .z_rank
            .clone()
            .unwrap_or_else(|| String::from(FTS5_DEFAULT_RANK));
        let aux = builtin_aux_functions()
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&z_rank))
            .copied()
            .ok_or_else(|| err(format!("no such function: {z_rank}")))?;
        c.p_rank = Some(aux);
        Ok(aux)
    }

    /// `fts5SeekCursor`.
    fn seek_cursor(&self, ctx: &mut VtabCtx<'_, '_>, c: &mut CsrState) -> Result<()> {
        // If the cursor does not yet have a statement handle, obtain one.
        if c.p_stmt.is_none() {
            let e = c.stmt_type();
            let mut st = self.st.borrow_mut();
            let slot = with_io!(&mut *st, ctx, |cfg, idx, storage, io| io
                .storage_stmt_take(cfg, e))?;
            c.p_stmt = Some((e, slot));
        }
        if c.csrflags & FTS5CSR_REQUIRE_CONTENT != 0 {
            let rowid = c.rowid();
            // A statement prepared with an ignored read finds no row
            // (its `WHERE id=?` reads NULL).
            let ign = c
                .p_stmt
                .as_ref()
                .map(|(_, s)| s.ign_info())
                .unwrap_or_default();
            let mut st = self.st.borrow_mut();
            let row = if super::storage::ign_no_rows(ign) {
                None
            } else {
                with_io!(&mut *st, ctx, |cfg, idx, storage, io| io
                    .content_lookup(cfg, rowid)
                    .map(|r| super::storage::ign_content_row(cfg, ign, r)))?
            };
            match row {
                Some(r) => {
                    c.row = Some(r);
                    c.csrflags &= !FTS5CSR_REQUIRE_CONTENT;
                }
                None => {
                    return Err(Error::CorruptCode(
                        format!(
                            "fts5: missing row {} from content table {}",
                            rowid,
                            st.cfg.z_content.as_deref().unwrap_or("")
                        ),
                        crate::error::SQLITE_CORRUPT_VTAB,
                    ));
                }
            }
        }
        Ok(())
    }

    /// `fts5TextFromStmt`: the text of column `i_col` of the current row
    /// and its locale (set on the configuration).
    fn text_from_row(
        &self,
        c: &CsrState,
        i_col: usize,
    ) -> Result<(Option<Vec<u8>>, Option<Vec<u8>>)> {
        let st = self.st.borrow();
        let cfg = &st.cfg;
        let row = c.content();
        let v = row
            .and_then(|r| r.get(i_col + 1))
            .cloned()
            .unwrap_or(Value::Null);
        if cfg.b_locale && cfg.e_content == FTS5_CONTENT_EXTERNAL && cfg.is_locale_value(&v) {
            let Value::Blob(b) = &v else { unreachable!() };
            let (t, l) = decode_locale_value(b)?;
            return Ok((Some(t), Some(l)));
        }
        let mut loc = None;
        if cfg.b_locale && cfg.e_content == FTS5_CONTENT_NORMAL {
            loc = row
                .and_then(|r| r.get(i_col + 1 + cfg.n_col as usize))
                .and_then(value_text);
        }
        Ok((value_text(&v), loc))
    }

    /// `fts5CsrPoslist`: the position list of phrase `i_phrase`.
    fn csr_poslist(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        c: &mut CsrState,
        i_phrase: i32,
    ) -> Result<Vec<u8>> {
        let (e_detail, contentless) = {
            let st = self.st.borrow();
            (st.cfg.e_detail, is_contentless(&st.cfg, true))
        };
        let b_live = c.sorter.is_none();
        let n_phrase = c.expr.as_ref().map_or(0, |e| e.borrow().phrase_count());
        if i_phrase < 0 || i_phrase >= n_phrase {
            return Err(sqlite_range());
        }
        if e_detail != FTS5_DETAIL_FULL && contentless {
            return Ok(Vec::new());
        }
        if c.csrflags & FTS5CSR_REQUIRE_POSLIST != 0 {
            if e_detail != FTS5_DETAIL_FULL {
                let expr = c.expr.clone().expect("expr");
                let mut pop = expr.borrow_mut().clear_poslists(b_live);
                self.seek_cursor(ctx, c)?;
                let n_col = self.st.borrow().cfg.n_col as usize;
                for i in 0..n_col {
                    if self.st.borrow().cfg.ab_unindexed[i] != 0 {
                        continue;
                    }
                    let (t, l) = self.text_from_row(c, i)?;
                    let st = self.st.borrow();
                    st.cfg.set_locale(l.as_deref());
                    let r = expr.borrow_mut().populate_poslists(
                        &st.cfg,
                        &mut pop,
                        i as i32,
                        t.as_deref().unwrap_or(&[]),
                    );
                    st.cfg.clear_locale();
                    r?;
                }
                if let Some(s) = &c.sorter {
                    let rowid = s.rows.get(s.pos).map_or(0, |r| r.0);
                    expr.borrow_mut().check_poslists(rowid);
                }
            }
            c.csrflags &= !FTS5CSR_REQUIRE_POSLIST;
        }
        if let Some(s) = &c.sorter
            && e_detail == FTS5_DETAIL_FULL
        {
            let blob = &s.rows[s.pos].1;
            let i1 = if i_phrase == 0 {
                0
            } else {
                s.a_idx[i_phrase as usize - 1]
            };
            let i2 = s.a_idx[i_phrase as usize];
            let a = s.i_start;
            return Ok(blob.get(a + i1..a + i2).unwrap_or(&[]).to_vec());
        }
        Ok(c.expr
            .as_ref()
            .map_or(Vec::new(), |e| e.borrow().poslist(i_phrase).to_vec()))
    }

    /// `fts5CacheInstArray`.
    fn cache_inst_array(&self, ctx: &mut VtabCtx<'_, '_>, c: &mut CsrState) -> Result<()> {
        let n_col = self.st.borrow().cfg.n_col;
        let n_iter = c.expr.as_ref().map_or(0, |e| e.borrow().phrase_count());
        let mut a_iter: Vec<Fts5PoslistReader> = Vec::with_capacity(n_iter as usize);
        for i in 0..n_iter {
            let a = self.csr_poslist(ctx, c, i)?;
            a_iter.push(Fts5PoslistReader::init(&a));
        }
        let mut a_inst = Vec::new();
        let mut n_inst = 0;
        let mut r = Ok(());
        loop {
            let mut i_best: i32 = -1;
            for (i, it) in a_iter.iter().enumerate() {
                if !it.b_eof && (i_best < 0 || it.i_pos < a_iter[i_best as usize].i_pos) {
                    i_best = i as i32;
                }
            }
            if i_best < 0 {
                break;
            }
            n_inst += 1;
            let it = &mut a_iter[i_best as usize];
            let col = pos2column(it.i_pos);
            a_inst.extend_from_slice(&[i_best, col, pos2offset(it.i_pos)]);
            if col >= n_col {
                r = Err(fts5_corrupt());
                break;
            }
            it.next();
        }
        c.a_inst = a_inst;
        c.n_inst_count = n_inst;
        if r.is_ok() {
            c.csrflags &= !FTS5CSR_REQUIRE_INST;
        }
        r
    }
}

/// Evaluate the constant expressions of `zRankArgs` (`SELECT <args>`).
fn eval_constant_list(ctx: &mut VtabCtx<'_, '_>, z: &str) -> Result<Vec<Mem>> {
    let sql = format!("SELECT {z}");
    let stmt = crate::sql::parse_one(&sql)?;
    let prog = crate::vm::codegen::sqlite3_prepare(&stmt, crate::vm::schema::VmSchema::empty(0))?;
    let rows = sqlite3_vtab_nested_run(ctx, 0, &prog, &[], Some(1))?;
    Ok(rows
        .into_iter()
        .next()
        .unwrap_or_default()
        .iter()
        .map(|v| {
            let mut m = Mem::null();
            m.set_value(v);
            m
        })
        .collect())
}

impl Fts5Cursor {
    /// The body of `fts5FilterMethod` (run with `pzErrmsg` set).
    fn filter_body(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        let tab = self.tab.clone();
        {
            let mut st = tab.st.borrow_mut();
            if st.b_tokenize_error {
                return Err(err(String::from("fts5 tokenizer error")));
            }
            st.ensure_loaded(ctx)?;
        }
        let mut c = self.csr.borrow_mut();
        if c.e_plan != 0 {
            tab.release_stmt(&mut c);
            c.reset();
        }
        let idx_str = idx_str.unwrap_or("").as_bytes();
        let mut i_idx_str = 0usize;
        let mut p_rank: Option<&Mem> = None;
        let mut p_rowid_eq: Option<&Mem> = None;
        let mut p_rowid_le: Option<&Mem> = None;
        let mut p_rowid_ge: Option<&Mem> = None;
        let mut expr: Option<Fts5Expr> = None;
        let read_col = |i: &mut usize| -> i32 {
            let mut c = 0i32;
            loop {
                c = c * 10 + i32::from(idx_str.get(*i).copied().unwrap_or(b'0').wrapping_sub(b'0'));
                *i += 1;
                if !idx_str.get(*i).is_some_and(u8::is_ascii_digit) {
                    break;
                }
            }
            c
        };
        for v in argv.iter() {
            let ch = idx_str.get(i_idx_str).copied().unwrap_or(b'>');
            i_idx_str += 1;
            match ch {
                b'r' => p_rank = Some(v),
                b'M' => {
                    // fts5ExtractExprText
                    let st = tab.st.borrow();
                    let cfg = &st.cfg;
                    let (z_text, b_reset) = if cfg.is_locale_value(&v.to_value()) {
                        let Value::Blob(b) = v.to_value() else {
                            unreachable!()
                        };
                        let (t, l) = decode_locale_value(&b)?;
                        cfg.set_locale(Some(&l));
                        (t, true)
                    } else {
                        (mem_text(v).unwrap_or_default(), false)
                    };
                    if v.flags & MEM_SUBTYPE != 0 && v.e_subtype == FTS5_INSTTOKEN_SUBTYPE {
                        cfg.b_insttoken_query.set(true);
                    }
                    let i_col = read_col(&mut i_idx_str);
                    let z = String::from_utf8_lossy(&z_text).into_owned();
                    let r = if let Some(rest) = z.strip_prefix('*') {
                        // fts5SpecialMatch
                        let q = rest.trim_start_matches(' ');
                        let n = q.find(' ').unwrap_or(q.len());
                        let w = &q[..n];
                        c.e_plan = FTS5_PLAN_SPECIAL;
                        if w.eq_ignore_ascii_case("reads") {
                            c.i_special = i64::from(st.idx.reads());
                            Ok(true)
                        } else if w.eq_ignore_ascii_case("id") {
                            c.i_special = c.i_csr_id;
                            Ok(true)
                        } else {
                            Err(err(format!("unknown special query: {w}")))
                        }
                    } else {
                        match Fts5Expr::new(cfg, false, i_col, &z) {
                            Ok(e) => {
                                expr = Fts5Expr::and(expr.take(), Some(e))?;
                                Ok(false)
                            }
                            Err(e) => Err(e),
                        }
                    };
                    if b_reset {
                        cfg.clear_locale();
                    }
                    cfg.b_insttoken_query.set(false);
                    if r? {
                        return Ok(());
                    }
                }
                b'L' | b'G' => {
                    let b_glob = ch == b'G';
                    let z_text = mem_text(v);
                    let i_col = read_col(&mut i_idx_str);
                    if let Some(t) = z_text {
                        let st = tab.st.borrow();
                        let e = Fts5Expr::pattern(&st.cfg, b_glob, i_col, &t)?;
                        expr = Fts5Expr::and(expr.take(), e)?;
                    }
                }
                b'=' => p_rowid_eq = Some(v),
                b'<' => p_rowid_le = Some(v),
                _ => p_rowid_ge = Some(v),
            }
        }
        let b_order_by_rank = idx_num & FTS5_BI_ORDER_RANK != 0;
        let b_desc = idx_num & FTS5_BI_ORDER_DESC != 0;
        c.b_desc = b_desc;
        if p_rowid_eq.is_some() {
            p_rowid_le = p_rowid_eq;
            p_rowid_ge = p_rowid_eq;
        }
        if b_desc {
            c.i_first_rowid = rowid_limit(p_rowid_le, LARGEST_INT64);
            c.i_last_rowid = rowid_limit(p_rowid_ge, SMALLEST_INT64);
        } else {
            c.i_last_rowid = rowid_limit(p_rowid_le, LARGEST_INT64);
            c.i_first_rowid = rowid_limit(p_rowid_ge, SMALLEST_INT64);
        }
        {
            let mut st = tab.st.borrow_mut();
            with_io!(&mut *st, ctx, |cfg, idx, storage, io| idx
                .load_config(cfg, &mut io))?;
        }
        if let Some(e) = expr {
            c.expr = Some(Rc::new(RefCell::new(e)));
            // fts5CursorParseRank
            match p_rank {
                Some(r) => {
                    let z = mem_text(r);
                    match z {
                        // A NULL rank: SQLITE_ERROR, reported with `%s` of
                        // the NULL text (empty).
                        None => {
                            return Err(err(String::from("parse error in rank function: ")));
                        }
                        Some(z) => {
                            let zs = String::from_utf8_lossy(&z).into_owned();
                            match parse_rank(Some(&zs)) {
                                Some((a, b)) => {
                                    c.z_rank = Some(a);
                                    c.z_rank_args = b;
                                }
                                None => {
                                    return Err(err(format!("parse error in rank function: {zs}")));
                                }
                            }
                        }
                    }
                }
                None => {
                    let st = tab.st.borrow();
                    if st.cfg.z_rank.is_some() {
                        c.z_rank = st.cfg.z_rank.clone();
                        c.z_rank_args = st.cfg.z_rank_args.clone();
                    } else {
                        c.z_rank = Some(String::from(FTS5_DEFAULT_RANK));
                        c.z_rank_args = None;
                    }
                }
            }
            if b_order_by_rank {
                c.e_plan = FTS5_PLAN_SORTED_MATCH;
                tab.cursor_first_sorted(ctx, &mut c, b_desc)?;
            } else {
                c.e_plan = FTS5_PLAN_MATCH;
                tab.cursor_first(ctx, &mut c, b_desc)?;
            }
            return Ok(());
        }
        let has_content = tab.st.borrow().cfg.z_content.is_some();
        if !has_content {
            let name = tab.st.borrow().cfg.z_name.clone();
            return Err(err(format!("{name}: table does not support scanning")));
        }
        c.e_plan = if p_rowid_eq.is_some() {
            FTS5_PLAN_ROWID
        } else {
            FTS5_PLAN_SCAN
        };
        let mut st = tab.st.borrow_mut();
        let (lo, hi) = if b_desc {
            (c.i_last_rowid, c.i_first_rowid)
        } else {
            (c.i_first_rowid, c.i_last_rowid)
        };
        let e_stmt = c.stmt_type();
        let rows = with_io!(&mut *st, ctx, |cfg, idx, storage, io| {
            // sqlite3Fts5StorageStmt: the cursor takes the statement.
            c.p_stmt = Some((e_stmt, io.storage_stmt_take(cfg, e_stmt)?));
            // The scans have a `WHERE` on the rowid: an ignored read of it
            // finds no rows; an ignored read of a column reads NULL.
            let ign = c
                .p_stmt
                .as_ref()
                .map(|(_, s)| s.ign_info())
                .unwrap_or_default();
            if super::storage::ign_no_rows(ign) {
                Ok(Vec::new())
            } else if let Some(eq) = p_rowid_eq {
                let mut m = eq.clone();
                if super::config::numeric_type_is_int(&mut m) {
                    let r = m.int_value();
                    io.content_lookup(cfg, r).map(|o| {
                        super::storage::ign_content_row(cfg, ign, o)
                            .into_iter()
                            .collect::<Vec<_>>()
                    })
                } else {
                    Ok(Vec::new())
                }
            } else {
                io.content_scan(cfg, lo, hi, b_desc, false)
                    .map(|rows| super::storage::scan_ignoring(cfg, ign, rows, true))
            }
        })?;
        drop(st);
        c.scan = rows;
        c.scan_pos = 0;
        if c.scan.is_empty() {
            c.csrflags |= FTS5CSR_EOF;
        } else {
            c.csrflags |= FTS5CSR_REQUIRE_DOCSIZE;
        }
        Ok(())
    }
}

impl VtabCursor for Fts5Cursor {
    /// `fts5FilterMethod`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        let tab = self.tab.clone();
        let _errmsg = super::config::ErrmsgScope::new(&tab.st.borrow().cfg);
        let r = self.filter_body(ctx, idx_num, idx_str, argv);
        let mut st = tab.st.borrow_mut();
        st.config_load_settle();
        st.cfg.errmsg_result(r)
    }

    fn next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let mut c = self.csr.borrow_mut();
        self.tab.cursor_next(ctx, &mut c)
    }

    fn eof(&self) -> bool {
        self.csr.borrow().eof()
    }

    /// `fts5ColumnMethod`.
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let tab = self.tab.clone();
        let mut c = self.csr.borrow_mut();
        let (n_col, e_content) = {
            let st = tab.st.borrow();
            (st.cfg.n_col, st.cfg.e_content)
        };
        if c.e_plan == FTS5_PLAN_SPECIAL {
            if i == n_col {
                out.set_int(c.i_special);
            }
            return Ok(());
        }
        if i == n_col {
            out.set_int(c.i_csr_id);
        } else if i == n_col + 1 {
            if c.e_plan == FTS5_PLAN_SOURCE {
                let b = tab.poslist_blob(&mut c)?;
                out.set_blob(&b);
            } else if c.e_plan == FTS5_PLAN_MATCH || c.e_plan == FTS5_PLAN_SORTED_MATCH {
                let f = tab.find_rank_function(ctx, &mut c)?;
                let args = c.ap_rank_arg.clone();
                // The rank function's error is its result code alone
                // (`sqlite3_result_error_code`).
                tab.api_invoke(ctx, &mut c, f, &args, out)
                    .map_err(aux_error_code)?;
            }
        } else if !ctx.nochange && e_content != FTS5_CONTENT_NONE {
            if c.e_plan < FTS5_PLAN_SCAN || c.sorter.is_some() {
                // `pConfig->pzErrmsg = &pTab->p.base.zErrMsg` before
                // fts5SeekCursor.
                let _errmsg = super::config::ErrmsgScope::new(&tab.st.borrow().cfg);
                let r = tab.seek_cursor(ctx, &mut c);
                tab.st.borrow().cfg.errmsg_result(r)?;
            }
            let v = c
                .content()
                .and_then(|r| r.get(i as usize + 1))
                .cloned()
                .unwrap_or(Value::Null);
            let st = tab.st.borrow();
            if st.cfg.b_locale && e_content == FTS5_CONTENT_EXTERNAL && st.cfg.is_locale_value(&v) {
                let Value::Blob(b) = &v else { unreachable!() };
                let (t, _) = decode_locale_value(b)?;
                out.set_str(&t);
            } else {
                out.set_value(&v);
            }
        }
        Ok(())
    }

    /// `fts5RowidMethod`.
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        let c = self.csr.borrow();
        if c.e_plan == FTS5_PLAN_SPECIAL {
            return Ok(0);
        }
        Ok(c.rowid())
    }
}

// ---------------------------------------------------------------------
// The auxiliary-function API (Fts5ExtensionApi)
// ---------------------------------------------------------------------

/// `Fts5Context`: the cursor an auxiliary function runs on.
struct Api<'x, 'a, 'e> {
    tab: &'x Fts5Table,
    csr: &'x mut CsrState,
    ctx: &'x mut VtabCtx<'a, 'e>,
}

impl Fts5ExtApi for Api<'_, '_, '_> {
    fn column_count(&self) -> i32 {
        self.tab.st.borrow().cfg.n_col
    }

    fn row_count(&mut self) -> Result<i64> {
        let mut st = self.tab.st.borrow_mut();
        with_io!(&mut *st, self.ctx, |cfg, idx, storage, io| storage
            .row_count(cfg, idx, &mut io))
    }

    fn column_total_size(&mut self, i_col: i32) -> Result<i64> {
        let mut st = self.tab.st.borrow_mut();
        with_io!(&mut *st, self.ctx, |cfg, idx, storage, io| storage
            .size(cfg, idx, &mut io, i_col))
    }

    fn tokenize(
        &mut self,
        text: &[u8],
        locale: Option<&[u8]>,
        x_token: super::tokenize::TokenCb<'_>,
    ) -> Result<()> {
        let st = self.tab.st.borrow();
        st.cfg.set_locale(locale);
        let r = st.cfg.tokenize(FTS5_TOKENIZE_AUX, Some(text), x_token);
        st.cfg.clear_locale();
        r
    }

    fn phrase_count(&self) -> i32 {
        self.csr
            .expr
            .as_ref()
            .map_or(0, |e| e.borrow().phrase_count())
    }

    fn phrase_size(&self, i_phrase: i32) -> i32 {
        self.csr
            .expr
            .as_ref()
            .map_or(0, |e| e.borrow().phrase_size(i_phrase))
    }

    fn inst_count(&mut self) -> Result<i32> {
        if self.csr.csrflags & FTS5CSR_REQUIRE_INST != 0 {
            self.tab.cache_inst_array(self.ctx, self.csr)?;
        }
        Ok(self.csr.n_inst_count)
    }

    fn inst(&mut self, i_idx: i32) -> Result<(i32, i32, i32)> {
        if self.csr.csrflags & FTS5CSR_REQUIRE_INST != 0 {
            self.tab.cache_inst_array(self.ctx, self.csr)?;
        }
        if i_idx < 0 || i_idx >= self.csr.n_inst_count {
            return Err(sqlite_range());
        }
        let a = &self.csr.a_inst[i_idx as usize * 3..];
        Ok((a[0], a[1], a[2]))
    }

    fn rowid(&mut self) -> i64 {
        self.csr.rowid()
    }

    fn column_text(&mut self, i_col: i32) -> Result<Option<Vec<u8>>> {
        let (n_col, contentless) = {
            let st = self.tab.st.borrow();
            (st.cfg.n_col, is_contentless(&st.cfg, false))
        };
        if i_col < 0 || i_col >= n_col {
            return Err(sqlite_range());
        }
        if contentless {
            return Ok(None);
        }
        if self.csr.e_plan < FTS5_PLAN_SCAN || self.csr.sorter.is_some() {
            self.tab.seek_cursor(self.ctx, self.csr)?;
        }
        let (t, _) = self.tab.text_from_row(self.csr, i_col as usize)?;
        Ok(t)
    }

    fn column_size(&mut self, i_col: i32) -> Result<i32> {
        let tab = self.tab;
        if self.csr.csrflags & FTS5CSR_REQUIRE_DOCSIZE != 0 {
            let (b_columnsize, no_content, n_col) = {
                let st = tab.st.borrow();
                (
                    st.cfg.b_columnsize,
                    st.cfg.z_content.is_none() || st.cfg.e_content == FTS5_CONTENT_UNINDEXED,
                    st.cfg.n_col as usize,
                )
            };
            if b_columnsize {
                let rowid = self.csr.rowid();
                let mut a = vec![0i32; n_col];
                let mut st = tab.st.borrow_mut();
                with_io!(&mut *st, self.ctx, |cfg, idx, storage, io| storage
                    .docsize(cfg, &mut io, rowid, &mut a))?;
                self.csr.a_column_size = a;
            } else if no_content {
                let st = tab.st.borrow();
                for i in 0..n_col {
                    if st.cfg.ab_unindexed[i] == 0 {
                        self.csr.a_column_size[i] = -1;
                    }
                }
            } else {
                if self.csr.e_plan < FTS5_PLAN_SCAN || self.csr.sorter.is_some() {
                    tab.seek_cursor(self.ctx, self.csr)?;
                }
                for i in 0..n_col {
                    if tab.st.borrow().cfg.ab_unindexed[i] != 0 {
                        continue;
                    }
                    let (t, l) = tab.text_from_row(self.csr, i)?;
                    let st = tab.st.borrow();
                    let mut n = 0i32;
                    st.cfg.set_locale(l.as_deref());
                    let r = st
                        .cfg
                        .tokenize(FTS5_TOKENIZE_AUX, t.as_deref(), &mut |tf, _, _, _| {
                            if tf & FTS5_TOKEN_COLOCATED == 0 {
                                n += 1;
                            }
                            Ok(())
                        });
                    st.cfg.clear_locale();
                    r?;
                    self.csr.a_column_size[i] = n;
                }
            }
            self.csr.csrflags &= !FTS5CSR_REQUIRE_DOCSIZE;
        }
        let n_col = self.csr.a_column_size.len() as i32;
        if i_col < 0 {
            Ok(self.csr.a_column_size.iter().sum())
        } else if i_col < n_col {
            Ok(self.csr.a_column_size[i_col as usize])
        } else {
            Err(sqlite_range())
        }
    }

    fn query_phrase(
        &mut self,
        i_phrase: i32,
        cb: &mut dyn FnMut(&mut dyn Fts5ExtApi) -> Result<bool>,
    ) -> Result<()> {
        let tab = self.tab;
        let n_col = tab.st.borrow().cfg.n_col as usize;
        let new = Rc::new(RefCell::new(CsrState::new(n_col)));
        let id = tab.global.register(&new);
        let mut n = new.borrow_mut();
        n.i_csr_id = id;
        n.e_plan = FTS5_PLAN_MATCH;
        n.i_first_rowid = SMALLEST_INT64;
        n.i_last_rowid = LARGEST_INT64;
        let e = self
            .csr
            .expr
            .as_ref()
            .expect("expr")
            .borrow()
            .clone_phrase(i_phrase)?;
        n.expr = Some(Rc::new(RefCell::new(e)));
        tab.cursor_first(self.ctx, &mut n, false)?;
        while !n.eof() {
            let mut api = Api {
                tab,
                csr: &mut n,
                ctx: self.ctx,
            };
            if !cb(&mut api)? {
                break;
            }
            tab.cursor_next(self.ctx, &mut n)?;
        }
        Ok(())
    }

    fn set_auxdata(&mut self, data: Option<Rc<dyn core::any::Any>>) {
        let k = self.csr.p_aux.unwrap_or("");
        if let Some(e) = self.csr.auxdata.iter_mut().find(|(n, _)| *n == k) {
            e.1 = data;
        } else {
            self.csr.auxdata.push((k, data));
        }
    }

    fn get_auxdata(&mut self, b_clear: bool) -> Option<Rc<dyn core::any::Any>> {
        let k = self.csr.p_aux.unwrap_or("");
        let e = self.csr.auxdata.iter_mut().find(|(n, _)| *n == k)?;
        if b_clear { e.1.take() } else { e.1.clone() }
    }

    fn phrase_first(&mut self, i_phrase: i32) -> Result<(Fts5PhraseIter, i32, i32)> {
        let a = self.tab.csr_poslist(self.ctx, self.csr, i_phrase)?;
        let mut it = Fts5PhraseIter { data: a, pos: 0 };
        let (mut c, mut o) = (0, 0);
        self.phrase_next(&mut it, &mut c, &mut o);
        Ok((it, c, o))
    }

    fn phrase_next(&mut self, it: &mut Fts5PhraseIter, pi_col: &mut i32, pi_off: &mut i32) {
        if it.pos >= it.data.len() {
            *pi_col = -1;
            *pi_off = -1;
            return;
        }
        let (mut i_val, n) = get_varint32(&it.data[it.pos..]);
        it.pos += n;
        if i_val == 1 {
            let n_col = self.tab.st.borrow().cfg.n_col;
            let (v, n) = get_varint32(&it.data[it.pos.min(it.data.len())..]);
            it.pos += n;
            *pi_col = if v as i32 >= n_col {
                n_col - 1
            } else {
                v as i32
            };
            *pi_off = 0;
            let (v, n) = get_varint32(&it.data[it.pos.min(it.data.len())..]);
            it.pos += n;
            i_val = v;
        }
        *pi_off += i_val as i32 - 2;
    }

    fn phrase_first_column(&mut self, i_phrase: i32) -> Result<(Fts5PhraseIter, i32)> {
        let e_detail = self.tab.st.borrow().cfg.e_detail;
        if e_detail == FTS5_DETAIL_COLUMNS {
            let n_phrase = self.phrase_count();
            if i_phrase < 0 || i_phrase >= n_phrase {
                return Err(sqlite_range());
            }
            let a = if let Some(s) = &self.csr.sorter {
                let blob = &s.rows[s.pos].1;
                let i1 = if i_phrase == 0 {
                    0
                } else {
                    s.a_idx[i_phrase as usize - 1]
                };
                let i2 = s.a_idx[i_phrase as usize];
                blob.get(s.i_start + i1..s.i_start + i2)
                    .unwrap_or(&[])
                    .to_vec()
            } else {
                self.csr
                    .expr
                    .as_ref()
                    .expect("expr")
                    .borrow_mut()
                    .phrase_collist(i_phrase)?
            };
            let mut it = Fts5PhraseIter { data: a, pos: 0 };
            let mut c = 0;
            self.phrase_next_column(&mut it, &mut c);
            Ok((it, c))
        } else {
            let a = self.tab.csr_poslist(self.ctx, self.csr, i_phrase)?;
            let mut it = Fts5PhraseIter { data: a, pos: 0 };

            let col = if it.data.is_empty() {
                -1
            } else if it.data[0] == 0x01 {
                let (v, n) = get_varint32(&it.data[1..]);
                it.pos = 1 + n;
                v as i32
            } else {
                0
            };
            Ok((it, col))
        }
    }

    fn phrase_next_column(&mut self, it: &mut Fts5PhraseIter, pi_col: &mut i32) {
        let e_detail = self.tab.st.borrow().cfg.e_detail;
        if e_detail == FTS5_DETAIL_COLUMNS {
            if it.pos >= it.data.len() {
                *pi_col = -1;
            } else {
                let (v, n) = get_varint32(&it.data[it.pos..]);
                it.pos += n;
                *pi_col += v as i32 - 2;
            }
        } else {
            loop {
                if it.pos >= it.data.len() {
                    *pi_col = -1;
                    return;
                }
                if it.data[it.pos] == 0x01 {
                    break;
                }
                let (_, n) = get_varint32(&it.data[it.pos..]);
                it.pos += n;
            }
            let (v, n) = get_varint32(&it.data[(it.pos + 1).min(it.data.len())..]);
            it.pos += 1 + n;
            *pi_col = v as i32;
        }
    }

    fn query_token(&mut self, i_phrase: i32, i_token: i32) -> Result<Vec<u8>> {
        self.csr
            .expr
            .as_ref()
            .ok_or_else(sqlite_range)?
            .borrow()
            .query_token(i_phrase, i_token)
    }

    fn inst_token(&mut self, i_idx: i32, i_token: i32) -> Result<Vec<u8>> {
        if self.csr.csrflags & FTS5CSR_REQUIRE_INST != 0 {
            self.tab.cache_inst_array(self.ctx, self.csr)?;
        }
        if i_idx < 0 || i_idx >= self.csr.n_inst_count {
            return Err(sqlite_range());
        }
        let a = &self.csr.a_inst[i_idx as usize * 3..];
        let (i_phrase, i_col, i_off) = (a[0], a[1], a[2]);
        let i_rowid = self.csr.rowid();
        let expr = self.csr.expr.clone().expect("expr");
        let mut st = self.tab.st.borrow_mut();
        with_io!(&mut *st, self.ctx, |cfg, idx, storage, io| expr
            .borrow_mut()
            .inst_token(
                idx, cfg, &mut io, i_rowid, i_phrase, i_col, i_off, i_token
            ))
    }

    fn column_locale(&mut self, i_col: i32) -> Result<Option<Vec<u8>>> {
        let (n_col, ok) = {
            let st = self.tab.st.borrow();
            let cfg = &st.cfg;
            (
                cfg.n_col,
                i_col >= 0
                    && i_col < cfg.n_col
                    && cfg.ab_unindexed[i_col as usize] == 0
                    && !is_contentless(cfg, true)
                    && cfg.b_locale,
            )
        };
        if i_col < 0 || i_col >= n_col {
            return Err(sqlite_range());
        }
        if !ok {
            return Ok(None);
        }
        if self.csr.e_plan < FTS5_PLAN_SCAN || self.csr.sorter.is_some() {
            self.tab.seek_cursor(self.ctx, self.csr)?;
        }
        let (_, l) = self.tab.text_from_row(self.csr, i_col as usize)?;
        Ok(l)
    }
}

impl Fts5Table {
    /// Connect the fts5 table `z_tab` of database `i_db` from its
    /// `sqlite_schema` row (`None` when it is not an fts5 table).
    pub(crate) fn connect_by_name(
        ctx: &mut VtabCtx<'_, '_>,
        i_db: i32,
        z_tab: &str,
    ) -> Result<Option<Fts5Table>> {
        let Some(src) = ctx.src(i_db) else {
            return Ok(None);
        };
        let rows = crate::vtab::vm_shadow::master_rows(src)?;
        let Some(sql) = rows
            .iter()
            .find(|r| r.typ() == "table" && r.name().eq_ignore_ascii_case(z_tab))
            .and_then(|r| match r.cols.get(4) {
                Some(Value::Text(t)) => Some(String::from(t.as_str())),
                _ => None,
            })
        else {
            return Ok(None);
        };
        let Ok(crate::sql::ast::Statement::CreateVirtualTable(cvt)) = crate::sql::parse_one(&sql)
        else {
            return Ok(None);
        };
        if !cvt.module.eq_ignore_ascii_case("fts5") {
            return Ok(None);
        }
        let z_db = String::from(ctx.db_name(i_db));
        let c = fts5_connect_db(
            &VtabArgs {
                z_module: "fts5",
                z_tab: &cvt.name,
                args: &cvt.args,
                i_db,
                schema: None,
            },
            &z_db,
        )?;
        let _ = c.decl;
        // Rebuild the handle from the connected module.
        let n = c.module;
        let t: &dyn core::any::Any = n.as_any().ok_or_else(fts5_corrupt)?;
        Ok(t.downcast_ref::<Fts5Table>().cloned())
    }

    /// Run `f` on the configuration, index and shadow-table access.
    pub(crate) fn with_state<R>(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        f: impl FnOnce(&mut Fts5Config, &mut Fts5Index, &mut VtabIo) -> Result<R>,
    ) -> Result<R> {
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        st.ensure_loaded(ctx)?;
        with_io!(st, ctx, |cfg, idx, storage, io| f(cfg, idx, &mut io))
    }

    /// `sqlite3Fts5FlushToDisk`.
    pub(crate) fn flush(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.trip_cursors();
        let mut st = self.st.borrow_mut();
        let st = &mut *st;
        st.ensure_loaded(ctx)?;
        with_io!(st, ctx, |cfg, idx, storage, io| storage
            .sync(cfg, idx, &mut io))
    }

    /// The key of the table's entry in its database handle's store
    /// ([`publish`](Self::publish)).
    fn store_key(&self) -> String {
        format!(
            "fts5-live:{}",
            self.st.borrow().cfg.z_name.to_ascii_lowercase()
        )
    }

    /// Record this instance with its database handle as the one holding
    /// the table's transaction state (pending terms): an `fts5vocab` table
    /// of another database finds it there (C reaches every table of the
    /// connection through the module's `Fts5Global`).
    fn publish(&self, ctx: &VtabCtx<'_, '_>) {
        let i_db = self.st.borrow().i_db;
        if let Some(store) = ctx.src(i_db).and_then(|s| s.vtab_store()) {
            let live = Fts5Live {
                st: Rc::downgrade(&self.st),
                global: Rc::clone(&self.global),
            };
            store
                .borrow_mut()
                .insert(self.store_key(), Rc::new(live) as Rc<dyn core::any::Any>);
        }
    }

    /// The instance of table `z_tab` of database `i_db` that joined the
    /// open transaction ([`publish`](Self::publish)).
    pub(crate) fn live_in_store(
        ctx: &VtabCtx<'_, '_>,
        i_db: i32,
        z_tab: &str,
    ) -> Option<Fts5Table> {
        let store = ctx.src(i_db)?.vtab_store()?;
        let key = format!("fts5-live:{}", z_tab.to_ascii_lowercase());
        let v = Rc::clone(store.borrow().get(&key)?);
        let live = v.downcast::<Fts5Live>().ok()?;
        let st = live.st.upgrade()?;
        if !st.borrow().b_in_txn {
            return None;
        }
        Some(Fts5Table {
            st,
            global: Rc::clone(&live.global),
        })
    }

    /// Whether [`flush`](Self::flush) would write: pending terms, or the
    /// totals of a write not saved yet.
    pub(crate) fn needs_flush(&self) -> bool {
        let st = self.st.borrow();
        st.storage.b_totals_valid || st.idx.has_pending()
    }

    /// The database of the table.
    pub(crate) fn i_db(&self) -> i32 {
        self.st.borrow().i_db
    }

    /// `sqlite3Fts5StructureRef` (see `Fts5Index::structure_token`).
    pub(crate) fn structure_token(&self) -> u64 {
        self.st.borrow().idx.structure_token()
    }
}

/// The fts5 SQL functions of `fts5Init`: `fts5()`, `fts5_source_id()`,
/// `fts5_locale()` and `fts5_insttoken()`.
pub(crate) fn scalar_function(name: &str) -> Option<fn(&[Mem], &mut Mem) -> Result<()>> {
    let f: fn(&[Mem], &mut Mem) -> Result<()> = match name {
        // fts5Fts5Func: only fills a `fts5_api_ptr` pointer argument.
        "fts5" => |_, _| Ok(()),
        "fts5_source_id" => |_, out| {
            out.set_str(format!("fts5: {}", crate::TARGET_SQLITE_SOURCE_ID).as_bytes());
            Ok(())
        },
        "fts5_locale" => |args, out| {
            let z_locale = args.first().and_then(mem_text);
            let z_text = args.get(1).and_then(mem_text);
            match z_locale {
                Some(l) if !l.is_empty() => {
                    let mut b = locale_header().to_vec();
                    b.extend_from_slice(&l);
                    b.push(0);
                    b.extend_from_slice(z_text.as_deref().unwrap_or(&[]));
                    out.set_blob(&b);
                }
                _ => match z_text {
                    Some(t) => out.set_str(&t),
                    None => out.set_null(),
                },
            }
            Ok(())
        },
        "fts5_insttoken" => |args, out| {
            if let Some(a) = args.first() {
                out.copy_from(a);
            }
            out.e_subtype = FTS5_INSTTOKEN_SUBTYPE;
            out.flags |= MEM_SUBTYPE;
            Ok(())
        },
        _ => return None,
    };
    Some(f)
}

#[allow(dead_code)]
fn _unused() -> (i32, i32) {
    (FTS5_PLAN_ROWID, FTS5CSR_REQUIRE_RESEEK)
}
