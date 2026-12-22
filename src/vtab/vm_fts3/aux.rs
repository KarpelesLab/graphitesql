//! fts3_aux.c: the `fts4aux` module — the terms of an FTS3/FTS4 table's
//! index with their document and occurrence counts, per column.

use super::io::StmtCache;
use super::segment::{
    MultiSegReader, SegFilter, seg_reader_cursor, seg_reader_start, seg_reader_step,
};
use super::table::Fts3Tab;
use super::*;
use crate::error::{Error, Result};
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

/// The `fts4aux` module.
pub(crate) const FTS4AUX_MODULE: VtabModuleDef = VtabModuleDef {
    name: "fts4aux",
    x_connect: fts3aux_connect,
    b_constraint: false,
    e_vtab_risk: SQLITE_VTABRISK_NORMAL,
};

/// `FTS3_AUX_SCHEMA`.
const FTS3_AUX_SCHEMA: &str = "CREATE TABLE x(term, col, documents, occurrences, languageid HIDDEN, \
     PRIMARY KEY(term, col, languageid)) WITHOUT ROWID";

const FTS4AUX_EQ_CONSTRAINT: i32 = 1;
const FTS4AUX_GE_CONSTRAINT: i32 = 2;
const FTS4AUX_LE_CONSTRAINT: i32 = 4;

/// `Fts3auxTable`.
#[derive(Debug)]
pub(crate) struct Fts3AuxTable {
    /// `pFts3Tab`: the target table, as much of it as fts4aux reads.
    tab: Rc<RefCell<Fts3Tab>>,
    /// The target's database name (`zDb`).
    z_db: String,
}

/// `fts3auxConnectMethod`.
fn fts3aux_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    let bad = || Error::Error(String::from("invalid arguments to fts4aux constructor"));
    let z_db_self = if a.i_db == 1 { "temp" } else { "main" };
    let (z_db, z_fts3) = match a.args.len() {
        // (the table's own database, addressed by index below)
        1 => (String::new(), a.args[0].clone()),
        2 if z_db_self.len() == 4 && z_db_self.eq_ignore_ascii_case("temp") => {
            (a.args[0].clone(), a.args[1].clone())
        }
        _ => return Err(bad()),
    };
    let z_name =
        String::from_utf8_lossy(&super::tokenizer::dequote(z_fts3.as_bytes())).into_owned();
    let tab = Fts3Tab {
        z_db: z_db.clone(),
        z_name,
        n_column: 0,
        az_column: Vec::new(),
        ab_notindexed: Vec::new(),
        tokenizer: super::tokenizer::init_tokenizer("simple")?,
        z_content_tbl: None,
        z_languageid: None,
        n_autoincrmerge: 0,
        n_leaf_add: 0,
        b_lock: 0,
        n_write: 0,
        z_read_exprlist: String::new(),
        z_write_exprlist: String::new(),
        n_node_size: 0,
        b_fts4: false,
        b_has_stat: 0,
        b_has_docsize: false,
        b_desc_idx: false,
        b_ignore_savepoint: false,
        n_pgsz: 0,
        i_savepoint: 0,
        a_index: Vec::new(),
        n_index: 1,
        n_max_pending_data: 0,
        n_pending_data: 0,
        i_prev_docid: 0,
        i_prev_langid: 0,
        b_prev_delete: false,
        i_db: a.i_db,
        stmts: StmtCache::default(),
        n_shadow_changes: 0,
        b_in_txn: false,
        seg_root: core::cell::Cell::new(None),
        auth: Default::default(),
    };
    Ok(VtabConnect::new(
        String::from(FTS3_AUX_SCHEMA),
        Box::new(Fts3AuxTable {
            tab: Rc::new(RefCell::new(tab)),
            z_db,
        }),
    ))
}

impl VtabModule for Fts3AuxTable {
    /// `fts3auxBestIndexMethod`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut i_eq = -1i32;
        let mut i_ge = -1i32;
        let mut i_le = -1i32;
        let mut i_langid = -1i32;
        let mut i_next = 1;
        if info.a_order_by.len() == 1
            && info.a_order_by[0].i_column == 0
            && !info.a_order_by[0].desc
        {
            info.order_by_consumed = true;
        }
        let n = info.a_constraint.len();
        if info.a_constraint_usage.len() < n {
            info.a_constraint_usage
                .resize(n, IndexConstraintUsage::default());
        }
        for i in 0..n {
            let c = info.a_constraint[i];
            let binary = info
                .a_coll
                .get(i)
                .is_none_or(|z| z.eq_ignore_ascii_case("binary"));
            if c.usable && binary {
                if c.i_column == 0 {
                    match c.op {
                        SQLITE_INDEX_CONSTRAINT_EQ => i_eq = i as i32,
                        SQLITE_INDEX_CONSTRAINT_LT | SQLITE_INDEX_CONSTRAINT_LE => i_le = i as i32,
                        SQLITE_INDEX_CONSTRAINT_GT | SQLITE_INDEX_CONSTRAINT_GE => i_ge = i as i32,
                        _ => {}
                    }
                }
                if c.i_column == 4 && c.op == SQLITE_INDEX_CONSTRAINT_EQ {
                    i_langid = i as i32;
                }
            }
        }
        if i_eq >= 0 {
            info.idx_num = FTS4AUX_EQ_CONSTRAINT;
            info.a_constraint_usage[i_eq as usize].argv_index = i_next;
            i_next += 1;
            info.estimated_cost = 5.0;
        } else {
            info.idx_num = 0;
            info.estimated_cost = 20000.0;
            if i_ge >= 0 {
                info.idx_num += FTS4AUX_GE_CONSTRAINT;
                info.a_constraint_usage[i_ge as usize].argv_index = i_next;
                i_next += 1;
                info.estimated_cost /= 2.0;
            }
            if i_le >= 0 {
                info.idx_num += FTS4AUX_LE_CONSTRAINT;
                info.a_constraint_usage[i_le as usize].argv_index = i_next;
                i_next += 1;
                info.estimated_cost /= 2.0;
            }
        }
        if i_langid >= 0 {
            info.a_constraint_usage[i_langid as usize].argv_index = i_next;
            info.estimated_cost -= 1.0;
        }
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(Fts3AuxCursor {
            tab: Rc::clone(&self.tab),
            z_db: self.z_db.clone(),
            csr: MultiSegReader::default(),
            z_stop: None,
            i_langid: 0,
            is_eof: false,
            i_rowid: 0,
            i_col: 0,
            a_stat: Vec::new(),
        }))
    }
}

/// `Fts3auxCursor`.
struct Fts3AuxCursor {
    tab: Rc<RefCell<Fts3Tab>>,
    z_db: String,
    csr: MultiSegReader,
    z_stop: Option<Vec<u8>>,
    i_langid: i32,
    is_eof: bool,
    i_rowid: i64,
    i_col: usize,
    /// `aStat`: `(nDoc, nOcc)` per column (+1).
    a_stat: Vec<(i64, i64)>,
}

impl Fts3AuxCursor {
    /// `fts3auxGrowStatArray`.
    fn grow(&mut self, n: usize) {
        if n > self.a_stat.len() {
            self.a_stat.resize(n, (0, 0));
        }
    }

    /// `fts3auxNextMethod`.
    fn next_inner(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.i_rowid += 1;
        self.i_col += 1;
        while self.i_col < self.a_stat.len() {
            if self.a_stat[self.i_col].0 > 0 {
                return Ok(());
            }
            self.i_col += 1;
        }
        let tab = Rc::clone(&self.tab);
        let p = tab.borrow();
        if !seg_reader_step(&p, ctx, &mut self.csr)? {
            self.is_eof = true;
            return Ok(());
        }
        if let Some(stop) = &self.z_stop {
            let n_term = self.csr.z_term.len();
            let n = stop.len().min(n_term);
            let mc = memcmp(stop, &self.csr.z_term, n);
            if mc < 0 || (mc == 0 && n_term > stop.len()) {
                self.is_eof = true;
                return Ok(());
            }
        }
        self.grow(2);
        for s in self.a_stat.iter_mut() {
            *s = (0, 0);
        }
        let a = core::mem::take(&mut self.csr.a_doclist);
        let mut i = 0usize;
        let mut i_col: usize = 0;
        let mut e_state = 0;
        let mut rc = Ok(());
        while i < a.len() {
            let (v, k) = get_varint(&a, i);
            i += k;
            match e_state {
                0 => {
                    self.a_stat[0].0 += 1;
                    e_state = 1;
                    i_col = 0;
                }
                _ => {
                    if e_state == 1 {
                        if v > 1 {
                            self.a_stat[1].0 += 1;
                        }
                        e_state = 2;
                    }
                    if e_state == 2 {
                        if v == 0 {
                            e_state = 0;
                        } else if v == 1 {
                            e_state = 3;
                        } else {
                            self.a_stat[i_col + 1].1 += 1;
                            self.a_stat[0].1 += 1;
                        }
                    } else {
                        // State 3: a column number.
                        if !(1..=32767).contains(&v) {
                            rc = Err(corrupt());
                            break;
                        }
                        i_col = v as usize;
                        self.grow(i_col + 2);
                        self.a_stat[i_col + 1].0 += 1;
                        e_state = 2;
                    }
                }
            }
        }
        self.csr.a_doclist = a;
        self.i_col = 0;
        rc
    }
}

/// `fts3auxConfigureTable`: the target's `bDescIdx` (its `order=` option,
/// as the connected table would have it).
fn configure_table(p: &mut Fts3Tab, ctx: &VtabCtx<'_, '_>) {
    p.b_desc_idx = false;
    let Some(src) = ctx.src(p.i_db) else { return };
    let Ok(schema) = crate::schema::Schema::read(src) else {
        return;
    };
    let Some(obj) = schema.objects().iter().find(|o| {
        o.obj_type == crate::schema::ObjectType::Table && o.name.eq_ignore_ascii_case(&p.z_name)
    }) else {
        return;
    };
    let Some(sql) = obj.sql.as_deref() else {
        return;
    };
    let Ok(crate::sql::ast::Statement::CreateVirtualTable(cvt)) = crate::sql::parse_one(sql) else {
        return;
    };
    let m = cvt.module.to_ascii_lowercase();
    if m != "fts3" && m != "fts4" {
        return;
    }
    let args = VtabArgs {
        z_module: &cvt.module,
        z_tab: &obj.name,
        args: &cvt.args,
        i_db: p.i_db,
        schema: Some(&schema),
    };
    if let Ok(c) = super::table::fts3_connect(&args)
        && let Some(any) = c.module.as_any()
        && let Some(m) = any.downcast_ref::<super::table::Fts3Module>()
    {
        p.b_desc_idx = m.cell.current().tab.borrow().b_desc_idx;
    }
}

impl VtabCursor for Fts3AuxCursor {
    /// `fts3auxFilterMethod`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        let mut i_next = 0usize;
        let mut i_eq: Option<usize> = None;
        let mut i_ge: Option<usize> = None;
        let mut i_le: Option<usize> = None;
        let mut is_scan = false;
        if idx_num == FTS4AUX_EQ_CONSTRAINT {
            i_eq = Some(i_next);
            i_next += 1;
        } else {
            is_scan = true;
            if idx_num & FTS4AUX_GE_CONSTRAINT != 0 {
                i_ge = Some(i_next);
                i_next += 1;
            }
            if idx_num & FTS4AUX_LE_CONSTRAINT != 0 {
                i_le = Some(i_next);
                i_next += 1;
            }
        }
        let i_langid = if i_next < argv.len() {
            Some(i_next)
        } else {
            None
        };
        self.csr = MultiSegReader::default();
        self.a_stat.clear();
        self.z_stop = None;
        self.is_eof = false;
        self.i_rowid = 0;
        self.i_col = 0;
        let mut filter = SegFilter {
            z_term: None,
            i_col: 0,
            flags: FTS3_SEGMENT_REQUIRE_POS
                | FTS3_SEGMENT_IGNORE_EMPTY
                | if is_scan { FTS3_SEGMENT_SCAN } else { 0 },
        };
        if (i_eq.is_some() || i_ge.is_some()) && argv[0].value_type() == 3 {
            let z = cstr(&argv[0].z);
            filter.z_term = Some(z.to_vec());
        }
        if let Some(le) = i_le
            && argv[le].value_type() == 3
        {
            self.z_stop = Some(cstr(&argv[le].z).to_vec());
        }
        let mut lang = 0;
        if let Some(l) = i_langid {
            lang = argv[l].int_value() as i32;
            if lang < 0 {
                lang = 0;
            }
        }
        self.i_langid = lang;
        let tab = Rc::clone(&self.tab);
        let mut p = tab.borrow_mut();
        // The target's database.
        if !self.z_db.is_empty()
            && let Some(i) = ctx.find_db_name(&self.z_db)
        {
            p.i_db = i;
        }
        configure_table(&mut p, ctx);
        let z = filter.z_term.clone();
        self.csr = seg_reader_cursor(
            &mut p,
            ctx,
            lang,
            0,
            FTS3_SEGCURSOR_ALL,
            z.as_deref(),
            false,
            is_scan,
        )?;
        seg_reader_start(&p, ctx, &mut self.csr, filter)?;
        drop(p);
        self.next_inner(ctx)
    }

    fn next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.next_inner(ctx)
    }

    fn eof(&self) -> bool {
        self.is_eof
    }

    /// `fts3auxColumnMethod`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        match i {
            0 => out.set_str(&self.csr.z_term),
            1 => {
                if self.i_col != 0 {
                    out.set_int(self.i_col as i64 - 1);
                } else {
                    out.set_str(b"*");
                }
            }
            2 => out.set_int(self.a_stat.get(self.i_col).map_or(0, |s| s.0)),
            3 => out.set_int(self.a_stat.get(self.i_col).map_or(0, |s| s.1)),
            _ => out.set_int(i64::from(self.i_langid)),
        }
        Ok(())
    }

    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.i_rowid)
    }
}

/// A C string's bytes (up to the first NUL).
fn cstr(z: &[u8]) -> &[u8] {
    match z.iter().position(|&c| c == 0) {
        Some(i) => &z[..i],
        None => z,
    }
}
