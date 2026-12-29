//! The `dbstat` virtual table on the VM: a port of dbstat.c.
//!
//! One row per b-tree page (and overflow page) of a database, in the order
//! the b-trees appear in `sqlite_schema` (`sqlite_schema` itself first)
//! and, within a b-tree, in depth-first order; or one row per b-tree with
//! `aggregate=TRUE`. The table is eponymous and may also be created with
//! `CREATE VIRTUAL TABLE x USING dbstat(<schema>)`.

use crate::error::{Error, Result};
use crate::pager::PageSource;
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

/// `DBSTAT_PAGE_PADDING_BYTES`.
const DBSTAT_PAGE_PADDING_BYTES: usize = 256;

/// `zDbstatSchema`.
const DBSTAT_SCHEMA: &str = "CREATE TABLE x( name       TEXT, path       TEXT, pageno     INTEGER, pagetype   TEXT, ncell      INTEGER, payload    INTEGER, unused     INTEGER, mx_payload INTEGER, pgoffset   INTEGER, pgsize     INTEGER, schema     TEXT HIDDEN, aggregate  BOOLEAN HIDDEN)";

/// `StatTable`.
#[derive(Debug)]
pub(crate) struct StatTable {
    /// `zDb`: the schema to analyze (`None`: main), by name.
    z_db: Option<String>,
}

/// `sqlite3Dequote`: strip the quotes of a quoted identifier.
pub(crate) fn sqlite3_dequote(z: &str) -> String {
    let b = z.as_bytes();
    let Some(&q) = b.first() else {
        return String::new();
    };
    let close = match q {
        b'"' | b'\'' | b'`' => q,
        b'[' => b']',
        _ => return String::from(z),
    };
    let mut out = String::new();
    let mut chars = z[1..].chars().peekable();
    while let Some(c) = chars.next() {
        if c as u32 == u32::from(close) {
            if close != b']' && chars.peek().is_some_and(|&n| n as u32 == u32::from(close)) {
                chars.next();
                out.push(c);
                continue;
            }
            break;
        }
        out.push(c);
    }
    out
}

/// `statConnect`.
pub(crate) fn stat_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    // The database name is resolved when the table is read (the names of
    // the attached databases are the running program's).
    let z_db = a.args.first().map(|z| sqlite3_dequote(z.trim()));
    Ok(VtabConnect::new(
        String::from(DBSTAT_SCHEMA),
        Box::new(StatTable { z_db }),
    ))
}

/// The module definition (`SQLITE_VTAB_DIRECTONLY`).
pub(crate) const DBSTAT_MODULE: VtabModuleDef = VtabModuleDef {
    name: "dbstat",
    x_connect: stat_connect,
    b_constraint: false,
    e_vtab_risk: SQLITE_VTABRISK_HIGH,
};

impl VtabModule for StatTable {
    /// `statBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut i_schema = None;
        let mut i_name = None;
        let mut i_agg = None;
        for i in 0..info.a_constraint.len() {
            let c = info.a_constraint[i];
            if c.op != SQLITE_INDEX_CONSTRAINT_EQ {
                continue;
            }
            if !c.usable {
                // Force DBSTAT table should always be the right-most table
                // in a join.
                return Ok(BEST_INDEX_CONSTRAINT);
            }
            let z_coll = info.a_coll.get(i).map_or("BINARY", String::as_str);
            match c.i_column {
                0 => {
                    if z_coll.eq_ignore_ascii_case("BINARY") {
                        i_name = Some(i);
                    }
                }
                10 => {
                    if z_coll.eq_ignore_ascii_case("BINARY")
                        || z_coll.eq_ignore_ascii_case("NOCASE")
                    {
                        i_schema = Some(i);
                    }
                }
                11 => i_agg = Some(i),
                _ => {}
            }
        }
        let mut n = 0;
        if let Some(i) = i_schema {
            n += 1;
            info.a_constraint_usage[i].argv_index = n;
            info.a_constraint_usage[i].omit = true;
            info.idx_num |= 0x01;
        }
        if let Some(i) = i_name {
            n += 1;
            info.a_constraint_usage[i].argv_index = n;
            info.idx_num |= 0x02;
        }
        if let Some(i) = i_agg {
            n += 1;
            info.a_constraint_usage[i].argv_index = n;
            info.idx_num |= 0x04;
        }
        info.estimated_cost = 1.0;
        let ob = &info.a_order_by;
        if (ob.len() == 1 && ob[0].i_column == 0 && !ob[0].desc)
            || (ob.len() == 2
                && ob[0].i_column == 0
                && !ob[0].desc
                && ob[1].i_column == 1
                && !ob[1].desc)
        {
            info.order_by_consumed = true;
            info.idx_num |= 0x08;
        }
        info.idx_flags |= SQLITE_INDEX_SCAN_HEX;
        Ok(BEST_INDEX_OK)
    }

    /// `statConnect` as `xCreate`: the schema argument must name a
    /// database.
    fn create(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if let Some(z) = &self.z_db
            && ctx.find_db_name(z).is_none()
        {
            return Err(Error::Error(format!("no such database: {z}")));
        }
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(StatCursor {
            z_db: self.z_db.clone(),
            ..StatCursor::default()
        }))
    }
}

/// `StatCell`.
#[derive(Default, Clone)]
struct StatCell {
    n_local: i64,
    i_child_pg: u32,
    a_ovfl: Vec<u32>,
    n_last_ovfl: i64,
    i_ovfl: usize,
}

/// `StatPage`.
#[derive(Default, Clone)]
struct StatPage {
    i_pgno: u32,
    a_pg: Vec<u8>,
    i_cell: usize,
    z_path: String,
    flags: u8,
    a_cell: Vec<StatCell>,
    n_unused: i64,
    i_right_child_pg: u32,
    n_mx_payload: i64,
}

impl StatPage {
    /// `statClearPage` (keeping the buffers).
    fn clear(&mut self) {
        let a_pg = core::mem::take(&mut self.a_pg);
        let mut z_path = core::mem::take(&mut self.z_path);
        let mut a_cell = core::mem::take(&mut self.a_cell);
        z_path.clear();
        a_cell.clear();
        *self = StatPage {
            a_pg,
            z_path,
            a_cell,
            ..StatPage::default()
        };
    }
}

/// `StatCursor`.
#[derive(Default)]
struct StatCursor {
    z_db: Option<String>,
    /// The rows of the b-tree query (`pStmt`): name and root page.
    rows: Vec<(String, u32)>,
    /// The current row of `rows` (`pStmt`'s position, + 1).
    i_row: usize,
    is_eof: bool,
    is_agg: bool,
    i_db: i32,
    a_page: Vec<StatPage>,
    i_page: i32,
    i_pageno: u32,
    z_name: String,
    /// The `path` column (`zPath`), when `has_path`.
    z_path: String,
    has_path: bool,
    z_pagetype: &'static str,
    n_page: i64,
    n_cell: i64,
    n_mx_payload: i64,
    n_unused: i64,
    n_payload: i64,
    i_offset: i64,
    sz_page: i64,
}

/// `getLocalPayload`.
fn get_local_payload(n_usable: i64, flags: u8, n_total: i64) -> i64 {
    let n_min_local = (n_usable - 12) * 32 / 255 - 23;
    let n_max_local = if flags == 0x0D {
        n_usable - 35
    } else {
        (n_usable - 12) * 64 / 255 - 23
    };
    let mut n_local = n_min_local + (n_total - n_min_local) % (n_usable - 4);
    if n_local > n_max_local {
        n_local = n_min_local;
    }
    n_local
}

fn get2(a: &[u8], i: usize) -> usize {
    (usize::from(a[i]) << 8) | usize::from(a[i + 1])
}

fn get4(a: &[u8], i: usize) -> u32 {
    u32::from_be_bytes([a[i], a[i + 1], a[i + 2], a[i + 3]])
}

/// `statDecodePage`.
fn stat_decode_page(src: &dyn PageSource, p: &mut StatPage) -> Result<()> {
    if decode_page_inner(src, p)?.is_none() {
        // statPageIsCorrupt
        p.flags = 0;
        p.a_cell.clear();
    }
    Ok(())
}

fn decode_page_inner(src: &dyn PageSource, p: &mut StatPage) -> Result<Option<()>> {
    let sz_page = src.header().page_size as usize;
    let a = &p.a_pg;
    let h = if p.i_pgno == 1 { 100 } else { 0 };
    p.flags = a[h];
    let (is_leaf, mut n_hdr) = match p.flags {
        0x0A | 0x0D => (true, 8usize),
        0x05 | 0x02 => (false, 12usize),
        _ => return Ok(None),
    };
    if p.i_pgno == 1 {
        n_hdr += 100;
    }
    let n_cell = get2(a, h + 3);
    p.n_mx_payload = 0;
    let mut n_unused = get2(a, h + 5) as i64;
    if n_unused == 0 {
        n_unused = 65536;
    }
    n_unused -= (n_hdr + 2 * n_cell) as i64;
    n_unused += i64::from(a[h + 7]);
    let mut i_off = get2(a, h + 1);
    while i_off != 0 {
        if i_off >= sz_page {
            return Ok(None);
        }
        n_unused += get2(a, i_off + 2) as i64;
        let i_next = get2(a, i_off);
        if i_next < i_off + 4 && i_next > 0 {
            return Ok(None);
        }
        i_off = i_next;
    }
    p.n_unused = n_unused;
    p.i_right_child_pg = if is_leaf { 0 } else { get4(a, h + 8) };
    let mut cells = core::mem::take(&mut p.a_cell);
    cells.clear();
    cells.resize_with(n_cell, StatCell::default);
    if n_cell > 0 {
        let n_usable = src.usable_size() as i64;
        for (i, cell) in cells.iter_mut().enumerate() {
            let mut i_off = get2(a, n_hdr + i * 2);
            if i_off < n_hdr || i_off >= sz_page {
                return Ok(None);
            }
            if !is_leaf {
                cell.i_child_pg = get4(a, i_off);
                i_off += 4;
            }
            if p.flags == 0x05 {
                // A table interior node: no payload.
                continue;
            }
            let (n_payload, k) = crate::vm::vdbe::record::get_varint32(&a[i_off..]);
            i_off += k;
            if p.flags == 0x0D {
                let k = crate::util::varint::decode(&a[i_off..]).map_or(1, |(_, k)| k);
                i_off += k;
            }
            let n_payload = i64::from(n_payload);
            if n_payload > p.n_mx_payload {
                p.n_mx_payload = n_payload;
            }
            let n_local = get_local_payload(n_usable, p.flags, n_payload);
            if n_local < 0 {
                return Ok(None);
            }
            cell.n_local = n_local;
            if n_payload > n_local {
                let n_ovfl = ((n_payload - n_local) + n_usable - 4 - 1) / (n_usable - 4);
                if i_off as i64 + n_local + 4 > n_usable || n_payload > 0x7fff_ffff {
                    return Ok(None);
                }
                cell.n_last_ovfl = (n_payload - n_local) - (n_ovfl - 1) * (n_usable - 4);
                let mut ovfl = Vec::with_capacity(n_ovfl as usize);
                ovfl.push(get4(a, i_off + n_local as usize));
                for _ in 1..n_ovfl {
                    let prev = *ovfl.last().expect("overflow page");
                    let pg = src.page(prev)?;
                    ovfl.push(get4(pg.data(), 0));
                }
                cell.a_ovfl = ovfl;
            }
        }
    }
    p.a_cell = cells;
    Ok(Some(()))
}

/// `statGetPage`.
fn stat_get_page(src: &dyn PageSource, i_pg: u32, p: &mut StatPage) -> Result<()> {
    let pgsz = src.header().page_size as usize;
    let page = src.page(i_pg)?;
    let d = page.data();
    p.a_pg.clear();
    p.a_pg.extend_from_slice(&d[..pgsz.min(d.len())]);
    p.a_pg.resize(pgsz + DBSTAT_PAGE_PADDING_BYTES, 0);
    Ok(())
}

impl StatCursor {
    /// `statResetCounts`.
    fn reset_counts(&mut self) {
        self.n_cell = 0;
        self.n_mx_payload = 0;
        self.n_unused = 0;
        self.n_payload = 0;
        self.sz_page = 0;
        self.n_page = 0;
    }

    /// `statSizeAndOffset`.
    fn size_and_offset(&mut self, src: &dyn PageSource) {
        let pgsz = i64::from(src.header().page_size);
        self.sz_page += pgsz;
        self.i_offset = self.sz_page * (i64::from(self.i_pageno) - 1);
    }

    fn page(&mut self, i: i32) -> &mut StatPage {
        let i = i as usize;
        if self.a_page.len() <= i {
            self.a_page.resize_with(i + 1, StatPage::default);
        }
        &mut self.a_page[i]
    }

    /// `statNext`.
    fn stat_next(&mut self, src: &dyn PageSource) -> Result<()> {
        self.has_path = false;
        loop {
            // statNextRestart
            if self.i_page < 0 {
                // Start measuring space on the next btree.
                self.reset_counts();
                if self.i_row < self.rows.len() {
                    let i_root = self.rows[self.i_row].1;
                    self.z_name.clone_from(&self.rows[self.i_row].0);
                    self.i_row += 1;
                    if src.page_count() == 0 {
                        self.is_eof = true;
                        return Ok(());
                    }
                    let is_agg = self.is_agg;
                    let p = self.page(0);
                    stat_get_page(src, i_root, p)?;
                    p.i_pgno = i_root;
                    p.i_cell = 0;
                    if !is_agg {
                        p.z_path.clear();
                        p.z_path.push('/');
                    }
                    self.i_page = 0;
                    self.n_page = 1;
                } else {
                    self.is_eof = true;
                    return Ok(());
                }
            } else {
                // Continue analyzing the btree previously started.
                if !self.is_agg {
                    self.reset_counts();
                }
                let n_usable = src.usable_size() as i64;
                let ip = self.i_page as usize;
                loop {
                    let p = &mut self.a_page[ip];
                    if p.i_cell >= p.a_cell.len() {
                        break;
                    }
                    let i_cell = p.i_cell;
                    let cell = &mut p.a_cell[i_cell];
                    if cell.i_ovfl < cell.a_ovfl.len() {
                        let i_ovfl = cell.i_ovfl;
                        let pgno = cell.a_ovfl[i_ovfl];
                        let last = i_ovfl == cell.a_ovfl.len() - 1;
                        let n_last = cell.n_last_ovfl;
                        cell.i_ovfl += 1;
                        let z_path = &mut self.z_path;
                        z_path.clone_from(&p.z_path);
                        let _ = write!(z_path, "{i_cell:03x}+{i_ovfl:06x}");
                        self.n_page += 1;
                        self.i_pageno = pgno;
                        self.size_and_offset(src);
                        if !last {
                            self.n_payload += n_usable - 4;
                        } else {
                            self.n_payload += n_last;
                            self.n_unused += n_usable - 4 - n_last;
                        }
                        if !self.is_agg {
                            self.z_name.clone_from(&self.rows[self.i_row - 1].0);
                            self.z_pagetype = "overflow";
                            self.has_path = true;
                            return Ok(());
                        }
                        continue;
                    }
                    if p.i_right_child_pg != 0 {
                        break;
                    }
                    p.i_cell += 1;
                }
                let p = &mut self.a_page[ip];
                if p.i_right_child_pg == 0 || p.i_cell > p.a_cell.len() {
                    p.clear();
                    self.i_page -= 1;
                    if self.is_agg && self.i_page < 0 {
                        // label-statNext-done
                        return Ok(());
                    }
                    continue;
                }
                if self.i_page + 1 >= 32 {
                    return Err(Error::Corrupt(String::from(
                        "database disk image is malformed",
                    )));
                }
                let child = if p.i_cell == p.a_cell.len() {
                    p.i_right_child_pg
                } else {
                    p.a_cell[p.i_cell].i_child_pg
                };
                let mut child_path = core::mem::take(&mut self.z_path);
                child_path.clear();
                if !self.is_agg {
                    let _ = write!(child_path, "{}{:03x}/", p.z_path, p.i_cell);
                }
                p.i_cell += 1;
                self.i_page += 1;
                let q = self.page(ip as i32 + 1);
                q.i_pgno = child;
                stat_get_page(src, child, q)?;
                q.i_cell = 0;
                self.z_path = core::mem::replace(&mut q.z_path, child_path);
                self.n_page += 1;
            }
            // Populate the cursor fields with the values to be returned.
            let ip = self.i_page as usize;
            self.z_name.clone_from(&self.rows[self.i_row - 1].0);
            self.i_pageno = self.a_page[ip].i_pgno;
            stat_decode_page(src, &mut self.a_page[ip])?;
            self.size_and_offset(src);
            let p = &self.a_page[ip];
            self.z_pagetype = match p.flags {
                0x05 | 0x02 => "internal",
                0x0D | 0x0A => "leaf",
                _ => "corrupted",
            };
            self.n_cell += p.a_cell.len() as i64;
            self.n_unused += p.n_unused;
            if p.n_mx_payload > self.n_mx_payload {
                self.n_mx_payload = p.n_mx_payload;
            }
            if !self.is_agg {
                self.z_path.clone_from(&p.z_path);
                self.has_path = true;
            }
            self.n_payload += p.a_cell.iter().map(|c| c.n_local).sum::<i64>();
            if !self.is_agg {
                return Ok(());
            }
        }
    }
}

impl VtabCursor for StatCursor {
    /// `statFilter`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        // statResetCsr
        self.a_page.clear();
        self.i_page = 0;
        self.has_path = false;
        self.is_eof = false;
        self.rows.clear();
        self.i_row = 0;
        let mut i_arg = 0;
        if idx_num & 0x01 != 0 {
            let z = crate::vm::vdbe::exec_vtab::mem_text(&argv[i_arg]).unwrap_or_default();
            i_arg += 1;
            match ctx.find_db_name(&z) {
                Some(i) => self.i_db = i,
                None => {
                    self.i_db = 0;
                    self.is_eof = true;
                    return Ok(());
                }
            }
        } else if let Some(z) = &self.z_db {
            match ctx.find_db_name(z) {
                Some(i) => self.i_db = i,
                None => {
                    self.i_db = 0;
                    return Err(Error::Error(format!("no such database: {z}")));
                }
            }
        } else {
            self.i_db = 0;
        }
        let z_name = if idx_num & 0x02 != 0 {
            let z = crate::vm::vdbe::exec_vtab::mem_text(&argv[i_arg]);
            i_arg += 1;
            z
        } else {
            None
        };
        self.is_agg = if idx_num & 0x04 != 0 {
            argv[i_arg].real_value() != 0.0
        } else {
            false
        };
        // SELECT * FROM (SELECT 'sqlite_schema' AS name,1 AS rootpage,
        // 'table' AS type UNION ALL SELECT name,rootpage,type FROM
        // "%w".sqlite_schema WHERE rootpage!=0) [WHERE name=%Q]
        // [ORDER BY name]
        let Some(src) = ctx.src(self.i_db) else {
            self.is_eof = true;
            return Ok(());
        };
        let schema = crate::schema::Schema::read(src)?;
        let mut rows: Vec<(String, u32)> = vec![(String::from("sqlite_schema"), 1)];
        rows.extend(
            schema
                .objects()
                .iter()
                .filter(|o| o.rootpage != 0)
                .map(|o| (o.name.clone(), o.rootpage)),
        );
        if z_name.is_none() && idx_num & 0x02 != 0 {
            // name=NULL matches nothing.
            rows.clear();
        }
        if let Some(z) = &z_name {
            rows.retain(|r| r.0 == *z);
        }
        if idx_num & 0x08 != 0 {
            rows.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        }
        self.rows = rows;
        self.i_page = -1;
        self.stat_next(src)
    }

    fn next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let Some(src) = ctx.src(self.i_db) else {
            self.is_eof = true;
            return Ok(());
        };
        self.stat_next(src)
    }

    fn eof(&self) -> bool {
        self.is_eof
    }

    /// `statColumn`.
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        match i {
            0 => out.set_str(self.z_name.as_bytes()),
            1 => {
                if !self.is_agg && self.has_path {
                    out.set_str(self.z_path.as_bytes());
                }
            }
            2 => out.set_int(if self.is_agg {
                self.n_page
            } else {
                i64::from(self.i_pageno)
            }),
            3 => {
                if !self.is_agg {
                    out.set_str(self.z_pagetype.as_bytes());
                }
            }
            4 => out.set_int(self.n_cell),
            5 => out.set_int(self.n_payload),
            6 => out.set_int(self.n_unused),
            7 => out.set_int(self.n_mx_payload),
            8 => {
                if !self.is_agg {
                    out.set_int(self.i_offset);
                }
            }
            9 => out.set_int(self.sz_page),
            10 => {
                let z = String::from(ctx.db_name(self.i_db));
                out.set_str(z.as_bytes());
            }
            _ => out.set_int(i64::from(self.is_agg)),
        }
        Ok(())
    }

    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(i64::from(self.i_pageno))
    }
}
