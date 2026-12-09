//! The `sqlite_dbpage` virtual table on the VM: a port of dbpage.c.
//!
//! One row per page of a database file, `(pgno INTEGER PRIMARY KEY, data
//! BLOB, schema HIDDEN)`. The table is eponymous (and may also be created
//! with `CREATE VIRTUAL TABLE … USING sqlite_dbpage`), reads every schema
//! (`SQLITE_VTAB_USES_ALL_SCHEMAS`) and is writable: an UPDATE or INSERT
//! overwrites a page image, and `INSERT INTO sqlite_dbpage(pgno, data)
//! VALUES(N, NULL)` truncates the file to `N - 1` pages when the statement
//! ends (`xSync`).

use crate::error::{Error, Result};
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::{MEM_INT, Mem};
use alloc::boxed::Box;
use alloc::string::String;
use core::cell::Cell;

/// `DBPAGE_COLUMN_SCHEMA`.
const DBPAGE_COLUMN_SCHEMA: i32 = 2;
/// `PENDING_BYTE`.
const PENDING_BYTE: u64 = 0x4000_0000;

/// `DbpageTable`.
#[derive(Debug, Default)]
pub(crate) struct DbpageTable {
    /// `iDbTrunc`.
    i_db_trunc: Cell<i32>,
    /// `pgnoTrunc`: the size to truncate to at `xSync` (0: none).
    pgno_trunc: Cell<u32>,
}

/// `dbpageConnect`.
pub(crate) fn dbpage_connect(_a: &VtabArgs<'_>) -> Result<VtabConnect> {
    Ok(VtabConnect {
        decl: String::from("CREATE TABLE x(pgno INTEGER PRIMARY KEY, data BLOB, schema HIDDEN)"),
        module: Box::new(DbpageTable::default()),
        b_all_schemas: true,
    })
}

/// The module definition (`SQLITE_VTAB_DIRECTONLY`).
pub(crate) const DBPAGE_MODULE: VtabModuleDef = VtabModuleDef {
    name: "sqlite_dbpage",
    x_connect: dbpage_connect,
    b_constraint: false,
    e_vtab_risk: SQLITE_VTABRISK_HIGH,
};

fn fail(z: &str) -> Error {
    Error::Error(String::from(z))
}

impl VtabModule for DbpageTable {
    /// `dbpageBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut i_plan = 0;
        for i in 0..info.a_constraint.len() {
            let p = info.a_constraint[i];
            if p.i_column != DBPAGE_COLUMN_SCHEMA || p.op != SQLITE_INDEX_CONSTRAINT_EQ {
                continue;
            }
            let z_coll = info.a_coll.get(i).map_or("BINARY", String::as_str);
            if !z_coll.eq_ignore_ascii_case("BINARY") && !z_coll.eq_ignore_ascii_case("NOCASE") {
                continue;
            }
            if !p.usable {
                return Ok(BEST_INDEX_CONSTRAINT);
            }
            i_plan = 2;
            info.a_constraint_usage[i].argv_index = 1;
            info.a_constraint_usage[i].omit = true;
            break;
        }
        info.estimated_cost = 1.0e6;
        for i in 0..info.a_constraint.len() {
            let p = info.a_constraint[i];
            if p.usable && p.i_column <= 0 && p.op == SQLITE_INDEX_CONSTRAINT_EQ {
                info.estimated_rows = 1;
                info.idx_flags = SQLITE_INDEX_SCAN_UNIQUE;
                info.estimated_cost = 1.0;
                info.a_constraint_usage[i].argv_index = if i_plan != 0 { 2 } else { 1 };
                info.a_constraint_usage[i].omit = true;
                i_plan |= 1;
                break;
            }
        }
        info.idx_num = i_plan;
        if let Some(o) = info.a_order_by.first()
            && o.i_column <= 0
            && !o.desc
        {
            info.order_by_consumed = true;
        }
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(DbpageCursor::default()))
    }

    fn has_update(&self) -> bool {
        true
    }

    /// `dbpageUpdate`.
    fn update(&self, ctx: &mut VtabCtx<'_, '_>, argv: &mut [Mem]) -> Result<i64> {
        let r = self.update_inner(ctx, argv);
        if r.is_err() {
            self.pgno_trunc.set(0);
        }
        r.map(|()| 0)
    }

    /// `dbpageBegin`.
    fn begin(&self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.pgno_trunc.set(0);
        Ok(())
    }

    /// `dbpageSync`.
    fn sync(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let n = self.pgno_trunc.replace(0);
        if n > 0 {
            let w = ctx.writer(self.i_db_trunc.get())?;
            if n < crate::pager::PageSource::page_count(&*w) {
                w.truncate_image(n)?;
            }
        }
        Ok(())
    }
}

impl DbpageTable {
    fn update_inner(&self, ctx: &mut VtabCtx<'_, '_>, argv: &mut [Mem]) -> Result<()> {
        if ctx.db_flags & SQLITE_DEFENSIVE != 0 {
            return Err(fail("read-only"));
        }
        if argv.len() == 1 {
            return Err(fail("cannot delete"));
        }
        let (pgno64, is_insert) = if argv[0].value_type() == 5 {
            (argv[2].int_value(), true)
        } else {
            let pgno64 = argv[0].int_value() as u32 as i64;
            if argv[1].int_value() != pgno64 {
                return Err(fail("cannot insert"));
            }
            (pgno64, false)
        };
        let i_db = if argv[4].value_type() == 5 {
            0
        } else {
            let z = crate::vm::vdbe::exec_vtab::mem_text(&argv[4]).unwrap_or_default();
            match ctx.find_db_name(&z) {
                Some(i) => i,
                None => return Err(fail("no such schema")),
            }
        };
        if !(1..=4_294_967_294).contains(&pgno64) || !ctx.env.has_db(i_db) {
            return Err(fail("bad page number"));
        }
        let mut pgno = pgno64 as u32;
        let sz_page = ctx.src(i_db).map_or(0, |s| s.header().page_size as usize);
        let data = &argv[3];
        let mut image: Option<alloc::vec::Vec<u8>> = None;
        if data.value_type() != 4 || data.n() != sz_page {
            if data.value_type() == 5 && is_insert && pgno > 1 {
                // "INSERT INTO dbpage($PGNO,NULL)" deletes page $PGNO and
                // all the subsequent ones.
                self.i_db_trunc.set(i_db);
                self.pgno_trunc.set(pgno - 1);
                pgno = 1;
            } else {
                return Err(fail("bad page value"));
            }
        } else {
            let mut m = data.clone();
            m.expand_blob();
            image = Some(m.z[..sz_page].to_vec());
        }
        let w = ctx.writer(i_db)?;
        match image {
            Some(bytes) => {
                if pgno == 1 {
                    // The header fields the pager restamps at commit come
                    // from the new image.
                    *w.header_mut() = crate::format::header::DatabaseHeader::parse(&bytes)?;
                }
                w.write_page(pgno, bytes)?;
                self.pgno_trunc.set(0);
            }
            None => {
                // sqlite3PagerWrite of page 1 alone: the page joins the
                // transaction unchanged.
                let p = w.read_page(pgno)?;
                w.write_page(pgno, p)?;
            }
        }
        Ok(())
    }
}

/// `DbpageCursor`.
#[derive(Default)]
struct DbpageCursor {
    pgno: u32,
    mx_pgno: u32,
    i_db: i32,
    sz_page: usize,
}

impl VtabCursor for DbpageCursor {
    /// `dbpageFilter`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        self.pgno = 1;
        self.mx_pgno = 0;
        if idx_num & 2 != 0 {
            let z = crate::vm::vdbe::exec_vtab::mem_text(&argv[0]).unwrap_or_default();
            match ctx.find_db_name(&z) {
                Some(i) => self.i_db = i,
                None => return Ok(()),
            }
        } else {
            self.i_db = 0;
        }
        let Some(src) = ctx.src(self.i_db) else {
            return Ok(());
        };
        self.sz_page = src.header().page_size as usize;
        self.mx_pgno = src.page_count();
        if idx_num & 1 != 0 {
            let a = &mut argv[(idx_num >> 1) as usize];
            let i_pg = if a.numeric_type() == MEM_INT {
                a.int_value()
            } else {
                0
            };
            if i_pg < 1 || i_pg > i64::from(self.mx_pgno) {
                self.pgno = 1;
                self.mx_pgno = 0;
            } else {
                self.pgno = i_pg as u32;
                self.mx_pgno = self.pgno;
            }
        }
        Ok(())
    }

    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.pgno += 1;
        Ok(())
    }

    fn eof(&self) -> bool {
        self.pgno > self.mx_pgno
    }

    /// `dbpageColumn`.
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        match i {
            0 => out.set_int(i64::from(self.pgno)),
            1 => {
                if self.sz_page > 0
                    && u64::from(self.pgno) == PENDING_BYTE / self.sz_page as u64 + 1
                {
                    out.set_zero_blob(self.sz_page as i64);
                } else if let Some(src) = ctx.src(self.i_db) {
                    let page = src.page(self.pgno)?;
                    let d = page.data();
                    out.set_blob(&d[..self.sz_page.min(d.len())]);
                }
            }
            _ => {
                let z = String::from(ctx.db_name(self.i_db));
                out.set_str(z.as_bytes());
            }
        }
        Ok(())
    }

    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(i64::from(self.pgno))
    }
}
