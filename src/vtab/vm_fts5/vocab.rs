//! fts5_vocab.c: the `fts5vocab` module (`col`, `row` and `instance`
//! tables over the terms of an fts5 index).

use super::buffer::{fast_get_varint32, pos2column, pos2offset, poslist_next64};
use super::config::{FTS5_DETAIL_COLUMNS, FTS5_DETAIL_FULL, FTS5_DETAIL_NONE, dequote};
use super::fts5_corrupt;
use super::index::{FTS5INDEX_QUERY_NOTOKENDATA, FTS5INDEX_QUERY_SCAN, Fts5IndexIter};
use super::table::Fts5Table;
use crate::error::{Error, Result};
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// The module definition.
pub(crate) const FTS5VOCAB_MODULE: VtabModuleDef = VtabModuleDef {
    name: "fts5vocab",
    x_connect: vocab_connect,
    b_constraint: false,
    e_vtab_risk: SQLITE_VTABRISK_NORMAL,
};

const FTS5_VOCAB_COL: i32 = 0;
const FTS5_VOCAB_ROW: i32 = 1;
const FTS5_VOCAB_INSTANCE: i32 = 2;
const FTS5_VOCAB_TERM_EQ: i32 = 0x0100;
const FTS5_VOCAB_TERM_GE: i32 = 0x0200;
const FTS5_VOCAB_TERM_LE: i32 = 0x0400;
const FTS5_VOCAB_COLUSED_MASK: i32 = 0xFF;

/// `Fts5VocabTable`.
#[derive(Debug)]
pub(crate) struct VocabTable {
    z_fts5_tbl: String,
    /// `zFts5Db` when named (the `temp` form with three arguments); else
    /// the vocab table's own database, `i_db`.
    z_fts5_db: Option<String>,
    i_db: i32,
    e_type: i32,
    b_utf8: bool,
    /// The connected virtual tables of the vocab table's database (C finds
    /// the live FTS5 table through the module's `Fts5Global`).
    live: Option<crate::vm::schema::LiveVtabs>,
}

/// `fts5VocabInitVtab`.
fn vocab_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    let z_db_self = if a.i_db == 1 { "temp" } else { "main" };
    let argc = a.args.len() + 3;
    let b_db = argc == 6 && z_db_self == "temp";
    if argc != 5 && !b_db {
        return Err(Error::Error(String::from(
            "wrong number of vtable arguments",
        )));
    }
    let (z_db, z_tab, z_type) = if b_db {
        (a.args[0].as_str(), a.args[1].as_str(), a.args[2].as_str())
    } else {
        (z_db_self, a.args[0].as_str(), a.args[1].as_str())
    };
    let ty = String::from_utf8_lossy(&dequote(z_type.as_bytes())).into_owned();
    let e_type = if ty.eq_ignore_ascii_case("col") {
        FTS5_VOCAB_COL
    } else if ty.eq_ignore_ascii_case("row") {
        FTS5_VOCAB_ROW
    } else if ty.eq_ignore_ascii_case("instance") {
        FTS5_VOCAB_INSTANCE
    } else {
        return Err(Error::Error(format!(
            "fts5vocab: unknown table type: {}",
            super::config::quote_q(&ty)
        )));
    };
    let schema = [
        "CREATE TABlE vocab(term, col, doc, cnt, PRIMARY KEY(term, col)) WITHOUT ROWID",
        "CREATE TABlE vocab(term, doc, cnt, PRIMARY KEY(term)) WITHOUT ROWID",
        "CREATE TABlE vocab(term, doc, col, offset, PRIMARY KEY(term, doc, col, offset)) WITHOUT ROWID",
    ][e_type as usize];
    Ok(VtabConnect::new(
        String::from(schema),
        Box::new(VocabTable {
            z_fts5_tbl: String::from_utf8_lossy(&dequote(z_tab.as_bytes())).into_owned(),
            z_fts5_db: b_db
                .then(|| String::from_utf8_lossy(&dequote(z_db.as_bytes())).into_owned()),
            i_db: a.i_db,
            e_type,
            b_utf8: true,
            live: a.schema.map(crate::vm::schema::LiveVtabs::of),
        }),
    ))
}

impl VtabModule for VocabTable {
    /// `fts5VocabBestIndexMethod`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut i_term_eq = -1i32;
        let mut i_term_ge = -1i32;
        let mut i_term_le = -1i32;
        let mut idx_num = (info.col_used as i32) & FTS5_VOCAB_COLUSED_MASK;
        let mut n_arg = 0;
        let n = info.a_constraint.len();
        if info.a_constraint_usage.len() < n {
            info.a_constraint_usage
                .resize(n, IndexConstraintUsage::default());
        }
        for i in 0..n {
            let p = info.a_constraint[i];
            if !p.usable {
                continue;
            }
            let is_binary = info
                .a_coll
                .get(i)
                .is_none_or(|c| c.is_empty() || c.eq_ignore_ascii_case("binary"));
            if p.i_column == 0 && is_binary {
                if p.op == SQLITE_INDEX_CONSTRAINT_EQ {
                    i_term_eq = i as i32;
                }
                if self.b_utf8 {
                    if p.op == SQLITE_INDEX_CONSTRAINT_LE || p.op == SQLITE_INDEX_CONSTRAINT_LT {
                        i_term_le = i as i32;
                    }
                    if p.op == SQLITE_INDEX_CONSTRAINT_GE || p.op == SQLITE_INDEX_CONSTRAINT_GT {
                        i_term_ge = i as i32;
                    }
                }
            }
        }
        if i_term_eq >= 0 {
            idx_num |= FTS5_VOCAB_TERM_EQ;
            n_arg += 1;
            info.a_constraint_usage[i_term_eq as usize].argv_index = n_arg;
            info.estimated_cost = 100.0;
        } else {
            info.estimated_cost = 1000000.0;
            if i_term_ge >= 0 {
                idx_num |= FTS5_VOCAB_TERM_GE;
                n_arg += 1;
                info.a_constraint_usage[i_term_ge as usize].argv_index = n_arg;
                info.estimated_cost /= 2.0;
            }
            if i_term_le >= 0 {
                idx_num |= FTS5_VOCAB_TERM_LE;
                n_arg += 1;
                info.a_constraint_usage[i_term_le as usize].argv_index = n_arg;
                info.estimated_cost /= 2.0;
            }
        }
        if self.b_utf8
            && info.a_order_by.len() == 1
            && info.a_order_by[0].i_column == 0
            && !info.a_order_by[0].desc
        {
            info.order_by_consumed = true;
        }
        info.idx_num = idx_num;
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(VocabCursor {
            z_fts5_tbl: self.z_fts5_tbl.clone(),
            z_fts5_db: self.z_fts5_db.clone(),
            i_db: self.i_db,
            e_type: self.e_type,
            live: self.live.clone(),
            fts5: None,
            n_col: 0,
            e_detail: 0,
            az_col: Vec::new(),
            b_eof: true,
            iter: None,
            p_struct: 0,
            le_term: None,
            col_used: 0,
            i_col: 0,
            a_cnt: Vec::new(),
            a_doc: Vec::new(),
            rowid: 0,
            term: Vec::new(),
            i_inst_pos: 0,
            i_inst_off: 0,
        }))
    }
}

/// `Fts5VocabCursor`.
struct VocabCursor {
    z_fts5_tbl: String,
    z_fts5_db: Option<String>,
    i_db: i32,
    e_type: i32,
    live: Option<crate::vm::schema::LiveVtabs>,
    fts5: Option<Fts5Table>,
    n_col: usize,
    e_detail: i32,
    az_col: Vec<String>,
    b_eof: bool,
    iter: Option<Fts5IndexIter>,
    p_struct: u64,
    le_term: Option<Vec<u8>>,
    col_used: i32,
    i_col: usize,
    a_cnt: Vec<i64>,
    a_doc: Vec<i64>,
    rowid: i64,
    term: Vec<u8>,
    i_inst_pos: i64,
    i_inst_off: usize,
}

impl VocabCursor {
    /// The fts5 table (the `fts5VocabOpenMethod` lookup), flushed to disk:
    /// the live instance the connection runs (so its pending terms are
    /// flushed, and a change of its index aborts the scan), else one
    /// connected for the cursor (a table of another database).
    fn table(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<Fts5Table> {
        if let Some(t) = &self.fts5 {
            return Ok(t.clone());
        }
        let (i_db, z_db) = match &self.z_fts5_db {
            Some(z) => (ctx.find_db_name(z).unwrap_or(-1), z.clone()),
            None => (self.i_db, String::from(ctx.db_name(self.i_db))),
        };
        let live = self
            .live
            .as_ref()
            .filter(|_| i_db >= 0)
            .and_then(|l| l.find(i_db, &self.z_fts5_tbl));
        let t = if let Some(tab) = live {
            tab.vtab
                .as_ref()
                .and_then(|v| v.module.as_any())
                .and_then(|a| a.downcast_ref::<Fts5Table>())
                .cloned()
        } else if i_db < 0 {
            None
        } else if let Some(t) = Fts5Table::live_in_store(ctx, i_db, &self.z_fts5_tbl) {
            // A table of another database, in the open transaction.
            Some(t)
        } else {
            Fts5Table::connect_by_name(ctx, i_db, &self.z_fts5_tbl)?
        };
        let Some(t) = t else {
            return Err(Error::Error(format!(
                "no such fts5 table: {z_db}.{}",
                self.z_fts5_tbl
            )));
        };
        // sqlite3Fts5FlushToDisk: in a SELECT run on the read path, the
        // statement moves to the write path before anything changes.
        if t.needs_flush() {
            ctx.require_writer(t.i_db())?;
        }
        t.flush(ctx)?;
        let (n, d, az) = t.with_state(ctx, |cfg, _, _| {
            Ok((cfg.n_col as usize, cfg.e_detail, cfg.az_col.clone()))
        })?;
        self.n_col = n;
        self.e_detail = d;
        self.az_col = az;
        self.a_cnt = vec![0; n];
        self.a_doc = vec![0; n];
        self.fts5 = Some(t.clone());
        Ok(t)
    }

    /// `fts5VocabResetCursor`.
    fn reset(&mut self) {
        self.rowid = 0;
        self.iter = None;
        self.p_struct = 0;
        self.le_term = None;
        self.b_eof = false;
        self.i_col = 0;
        self.i_inst_pos = 0;
        self.i_inst_off = 0;
        self.col_used = 0;
        self.a_cnt.iter_mut().for_each(|x| *x = 0);
        self.a_doc.iter_mut().for_each(|x| *x = 0);
    }

    /// Whether `term` is past the `term <= ?` bound.
    fn past_le(&self, term: &[u8]) -> bool {
        match &self.le_term {
            Some(le) => {
                let n = term.len().min(le.len());
                let c = le[..n].cmp(&term[..n]);
                c == core::cmp::Ordering::Less
                    || (c == core::cmp::Ordering::Equal && le.len() < term.len())
            }
            None => false,
        }
    }

    /// `fts5VocabInstanceNewTerm`.
    fn instance_new_term(&mut self) {
        let it = self.iter.as_ref().expect("iter");
        if it.b_eof {
            self.b_eof = true;
        } else {
            let t = it.term().to_vec();
            if self.past_le(&t) {
                self.b_eof = true;
            }
            self.term = t;
        }
    }

    fn next_scan(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let t = self.fts5.clone().expect("fts5");
        let it = self.iter.as_mut().expect("iter");
        t.with_state(ctx, |cfg, idx, io| it.next_scan(idx, cfg, io))
    }

    /// `fts5VocabInstanceNext`.
    fn instance_next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        loop {
            if self.e_detail != FTS5_DETAIL_NONE {
                let it = self.iter.as_ref().expect("iter");
                let mut off = self.i_inst_off;
                let mut pos = self.i_inst_pos;
                let eof = poslist_next64(it.data(), &mut off, &mut pos);
                self.i_inst_off = off;
                self.i_inst_pos = pos;
                if !eof {
                    break;
                }
            }
            self.i_inst_pos = 0;
            self.i_inst_off = 0;
            match self.next_scan(ctx) {
                Ok(()) => {
                    self.instance_new_term();
                    if self.b_eof || self.e_detail == FTS5_DETAIL_NONE {
                        break;
                    }
                }
                Err(e) => {
                    self.b_eof = true;
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// `fts5VocabNextMethod`.
    fn vnext(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let t = self.fts5.clone().expect("fts5");
        if t.structure_token() != self.p_struct {
            return Err(super::sqlite_abort());
        }
        self.rowid += 1;
        if self.e_type == FTS5_VOCAB_INSTANCE {
            return self.instance_next(ctx);
        }
        let n_col = self.n_col;
        if self.e_type == FTS5_VOCAB_COL {
            self.i_col += 1;
            while self.i_col < n_col {
                if self.a_doc[self.i_col] != 0 {
                    break;
                }
                self.i_col += 1;
            }
        }
        if self.e_type != FTS5_VOCAB_COL || self.i_col >= n_col {
            let it = self.iter.as_ref().expect("iter");
            if it.b_eof {
                self.b_eof = true;
            } else {
                let z_term = it.term().to_vec();
                if self.past_le(&z_term) {
                    self.b_eof = true;
                    return Ok(());
                }
                self.term = z_term;
                self.a_cnt.iter_mut().for_each(|x| *x = 0);
                self.a_doc.iter_mut().for_each(|x| *x = 0);
                self.i_col = 0;
                loop {
                    let e_detail = self.e_detail;
                    let p_pos = self.iter.as_ref().expect("iter").data().to_vec();
                    let n_pos = p_pos.len();
                    match self.e_type {
                        FTS5_VOCAB_ROW => {
                            if e_detail == FTS5_DETAIL_FULL && self.col_used & 0x04 != 0 {
                                let mut i_pos = 0usize;
                                while i_pos < n_pos {
                                    let ii = fast_get_varint32(&p_pos, &mut i_pos);
                                    if ii == 1 {
                                        fast_get_varint32(&p_pos, &mut i_pos);
                                    } else {
                                        self.a_cnt[0] += 1;
                                    }
                                }
                            }
                            self.a_doc[0] += 1;
                        }
                        FTS5_VOCAB_COL => {
                            let mut i_off = 0usize;
                            let mut i_pos = 0i64;
                            if e_detail == FTS5_DETAIL_FULL {
                                let mut i_col: i64 = -1;
                                while !poslist_next64(&p_pos, &mut i_off, &mut i_pos) {
                                    let ii = pos2column(i_pos) as usize;
                                    if i_col != ii as i64 {
                                        if ii >= n_col {
                                            return Err(fts5_corrupt());
                                        }
                                        self.a_doc[ii] += 1;
                                        i_col = ii as i64;
                                    }
                                    self.a_cnt[ii] += 1;
                                }
                            } else if e_detail == FTS5_DETAIL_COLUMNS {
                                while !poslist_next64(&p_pos, &mut i_off, &mut i_pos) {
                                    if i_pos < 0 || i_pos as usize >= n_col {
                                        return Err(fts5_corrupt());
                                    }
                                    self.a_doc[i_pos as usize] += 1;
                                }
                            } else {
                                self.a_doc[0] += 1;
                            }
                        }
                        _ => {}
                    }
                    self.next_scan(ctx)?;
                    let it = self.iter.as_ref().expect("iter");
                    if it.term() != self.term.as_slice() {
                        break;
                    }
                    if it.b_eof {
                        break;
                    }
                }
            }
        }
        if !self.b_eof && self.e_type == FTS5_VOCAB_COL {
            while self.i_col < n_col && self.a_doc[self.i_col] == 0 {
                self.i_col += 1;
            }
            if self.i_col == n_col {
                return Err(fts5_corrupt());
            }
        }
        Ok(())
    }
}

/// `fts5VocabValueText`: the text of a TEXT value (`None` otherwise).
fn value_text_only(m: &Mem) -> Option<Vec<u8>> {
    if m.value_type() == 3 {
        Some(m.z.clone())
    } else {
        None
    }
}

impl VtabCursor for VocabCursor {
    /// `fts5VocabFilterMethod`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        let t = self.table(ctx)?;
        self.reset();
        let mut i_val = 0;
        let mut f = FTS5INDEX_QUERY_SCAN;
        let mut z_term: Vec<u8> = Vec::new();
        let mut p_eq = None;
        let mut p_ge = None;
        let mut p_le = None;
        if idx_num & FTS5_VOCAB_TERM_EQ != 0 {
            p_eq = value_text_only(&argv[i_val]);
            i_val += 1;
        }
        if idx_num & FTS5_VOCAB_TERM_GE != 0 {
            p_ge = value_text_only(&argv[i_val]);
            i_val += 1;
        }
        if idx_num & FTS5_VOCAB_TERM_LE != 0 {
            let v = &argv[i_val];
            p_le = if v.value_type() == 3 { Some(()) } else { None };
            if p_le.is_some() {
                self.le_term = Some(value_text_only(v).unwrap_or_default());
            }
        }
        let _ = p_le;
        self.col_used = idx_num & FTS5_VOCAB_COLUSED_MASK;
        if let Some(e) = p_eq {
            z_term = e;
            f = FTS5INDEX_QUERY_NOTOKENDATA;
        } else if let Some(g) = p_ge {
            z_term = g;
        }
        let it = t.with_state(ctx, |cfg, idx, io| idx.query(cfg, io, &z_term, f, None))?;
        self.iter = Some(it);
        self.p_struct = t.structure_token();
        if self.e_type == FTS5_VOCAB_INSTANCE {
            self.instance_new_term();
        }
        if !self.b_eof && (self.e_type != FTS5_VOCAB_INSTANCE || self.e_detail != FTS5_DETAIL_NONE)
        {
            self.vnext(ctx)?;
        }
        Ok(())
    }

    fn next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.vnext(ctx)
    }

    fn eof(&self) -> bool {
        self.b_eof
    }

    /// `fts5VocabColumnMethod`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i_col: i32, out: &mut Mem) -> Result<()> {
        let e_detail = self.e_detail;
        let mut i_val = 0i64;
        if i_col == 0 {
            out.set_str(&self.term);
        } else if self.e_type == FTS5_VOCAB_COL {
            if i_col == 1 {
                if e_detail != FTS5_DETAIL_NONE {
                    out.set_str(self.az_col[self.i_col].as_bytes());
                }
            } else if i_col == 2 {
                i_val = self.a_doc[self.i_col];
            } else {
                i_val = self.a_cnt[self.i_col];
            }
        } else if self.e_type == FTS5_VOCAB_ROW {
            i_val = if i_col == 1 {
                self.a_doc[0]
            } else {
                self.a_cnt[0]
            };
        } else {
            match i_col {
                1 => out.set_int(self.iter.as_ref().map_or(0, |i| i.i_rowid)),
                2 => {
                    let ii = if e_detail == FTS5_DETAIL_FULL {
                        pos2column(self.i_inst_pos)
                    } else if e_detail == FTS5_DETAIL_COLUMNS {
                        self.i_inst_pos as i32
                    } else {
                        -1
                    };
                    if ii >= 0 && (ii as usize) < self.n_col {
                        out.set_str(self.az_col[ii as usize].as_bytes());
                    }
                }
                _ => {
                    if e_detail == FTS5_DETAIL_FULL {
                        out.set_int(i64::from(pos2offset(self.i_inst_pos)));
                    }
                }
            }
        }
        if i_val > 0 {
            out.set_int(i_val);
        }
        Ok(())
    }

    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.rowid)
    }
}
