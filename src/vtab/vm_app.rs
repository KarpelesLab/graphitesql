//! The connection's registered virtual-table modules
//! ([`crate::vtab::VTabModule`], `Connection::register_module`, and the
//! built-in `series`) as modules of the VM
//! (`crate::vm::codegen::vtab::VtabModule`): `db->aModule` beside the
//! modules the VM implements itself.
//!
//! The safe trait is narrower than `sqlite3_module`; the adapter maps it:
//!
//! * `xConnect` / `xCreate` — [`VTabModule::connect`](crate::vtab::VTabModule::connect)
//!   declares the columns (`sqlite3_declare_vtab` of
//!   `CREATE TABLE x(<columns>)`); `xCreate` of a
//!   [`persistent`](crate::vtab::VTabModule::persistent) module creates its
//!   `<table>_data` backing table, `xDestroy` drops it and `xRename`
//!   renames it.
//! * `xBestIndex` — the usable-or-not `=`, `>`, `<=`, `<`, `>=`, `MATCH`,
//!   `LIKE` and `GLOB` constraints on declared columns are offered; the plan's
//!   `argvIndex` / `omit` / `idxNum` / `idxStr` / cost / `orderByConsumed`
//!   come back.
//! * `xOpen` / `xFilter` / `xNext` / `xColumn` / `xRowid` — a persistent
//!   module's rows are its backing table's; any other module's come from its
//!   cursor, opened and filtered with the plan `xBestIndex` chose.
//! * `xUpdate` — [`VTabModule::update`](crate::vtab::VTabModule::update) with a
//!   [`VTabStore`] over the backing table.

use super::{DynCursor, DynRow, DynVTabModule, IndexPlan, VTabChange, VTabStore};
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::RefCell;

/// The connection's registered modules (`db->aModule` for the modules of
/// the safe trait), by lower-cased name.
#[derive(Clone, Default)]
pub struct AppModules {
    /// `(name, module)`.
    pub list: Vec<(String, Rc<dyn DynVTabModule>)>,
}

impl core::fmt::Debug for AppModules {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list()
            .entries(self.list.iter().map(|(n, _)| n))
            .finish()
    }
}

impl AppModules {
    /// The module registered under `z_name` (case-insensitive).
    pub fn find(&self, z_name: &str) -> Option<&Rc<dyn DynVTabModule>> {
        self.list
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(z_name))
            .map(|(_, m)| m)
    }
}

/// `sqlite3VtabCallConnect` of the virtual table `z_tab` (database `i_db`)
/// over the registered module `z_module`: `Ok(None)` when no such module is
/// registered.
pub(crate) fn app_vtab_connect(
    mods: &AppModules,
    z_tab: &str,
    z_module: &str,
    args: &[String],
    i_db: i32,
) -> Result<Option<crate::vm::schema::Table>> {
    let Some(m) = mods.find(z_module) else {
        return Ok(None);
    };
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let schema = m.dyn_connect(&refs)?;
    let mut decl = String::from("CREATE TABLE x(");
    for (i, c) in schema.columns.iter().enumerate() {
        if i > 0 {
            decl.push(',');
        }
        decl.push_str(&crate::sql::print::ident(c));
        if let Some(t) = schema.types.get(i).filter(|t| !t.is_empty()) {
            decl.push(' ');
            decl.push_str(t);
        }
    }
    decl.push(')');
    let mut tab = declare_vtab(z_tab, &decl)?;
    tab.i_db = i_db;
    let module = AppVtab {
        module: Rc::clone(m),
        z_tab: String::from(z_tab),
        args: args.to_vec(),
        n_col: schema.columns.len(),
        columns: schema.columns.clone(),
        persistent: m.dyn_persistent(),
        rowid_column: m.dyn_rowid_column(),
        i_db,
        plans: Rc::new(RefCell::new(Vec::new())),
    };
    tab.vtab = Some(Rc::new(VTable {
        z_mod_name: String::from(z_module),
        module: Box::new(module),
        b_all_schemas: false,
        b_constraint: false,
        e_vtab_risk: SQLITE_VTABRISK_NORMAL,
        i_db,
        z_tab_name: String::from(z_tab),
    }));
    Ok(Some(tab))
}

/// One connected table of a registered module.
struct AppVtab {
    module: Rc<dyn DynVTabModule>,
    z_tab: String,
    args: Vec<String>,
    n_col: usize,
    columns: Vec<String>,
    persistent: bool,
    rowid_column: Option<usize>,
    i_db: i32,
    /// The plans `xBestIndex` returned, for `xFilter` (which only sees
    /// `idxNum` / `idxStr`).
    plans: Rc<RefCell<Vec<IndexPlan>>>,
}

impl core::fmt::Debug for AppVtab {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("AppVtab")
            .field("z_tab", &self.z_tab)
            .field("args", &self.args)
            .finish()
    }
}

impl AppVtab {
    fn arg_refs(&self) -> Vec<&str> {
        self.args.iter().map(String::as_str).collect()
    }
    fn backing(&self) -> String {
        format!("{}_data", self.z_tab)
    }
}

/// The `<table>_data` backing table's root page in database `i_db`.
fn backing_root(ctx: &VtabCtx<'_, '_>, i_db: i32, z_backing: &str) -> Result<u32> {
    let src = ctx
        .src(i_db)
        .ok_or_else(|| Error::Error(format!("no such table: {z_backing}")))?;
    let rows = super::vm_shadow::master_rows(src)?;
    super::vm_shadow::table_root(&rows, z_backing)
        .ok_or_else(|| Error::Error(format!("no such table: {z_backing}")))
}

/// Every row of table `root`.
fn scan_rows(src: &dyn crate::pager::PageSource, root: u32) -> Result<Vec<(i64, Vec<Value>)>> {
    let enc = src.header().text_encoding;
    let mut out = Vec::new();
    let mut c = crate::btree::TableCursor::new(src, root);
    let mut ok = c.first()?;
    while ok {
        let rowid = c.rowid()?;
        let cols = crate::format::record::decode_record(&c.payload()?, enc)?;
        out.push((rowid, cols));
        ok = c.next()?;
    }
    Ok(out)
}

/// [`VTabStore`] over the backing table, inside `OP_VUpdate`.
struct ShadowStore<'c, 'a, 'e> {
    ctx: &'c mut VtabCtx<'a, 'e>,
    i_db: i32,
    root: u32,
}

impl VTabStore for ShadowStore<'_, '_, '_> {
    fn rows(&self) -> Result<Vec<(i64, Vec<Value>)>> {
        let src = self
            .ctx
            .src(self.i_db)
            .ok_or_else(super::vm_shadow::corrupt_vtab)?;
        scan_rows(src, self.root)
    }
    fn put(&mut self, rowid: i64, values: &[Value]) -> Result<()> {
        let wp = self.ctx.writer(self.i_db)?;
        super::vm_shadow::write_row(wp, self.root, rowid, values)
    }
    fn delete(&mut self, rowid: i64) -> Result<()> {
        let wp = self.ctx.writer(self.i_db)?;
        super::vm_shadow::delete_row(wp, self.root, rowid)
    }
}

/// A store for a module without a backing table: every access fails, as
/// the legacy engine's store does when `<table>_data` does not exist.
struct NoStore(String);

impl VTabStore for NoStore {
    fn rows(&self) -> Result<Vec<(i64, Vec<Value>)>> {
        Err(Error::Error(format!("no such table: {}", self.0)))
    }
    fn put(&mut self, _rowid: i64, _values: &[Value]) -> Result<()> {
        Err(Error::Error(format!("no such table: {}", self.0)))
    }
    fn delete(&mut self, _rowid: i64) -> Result<()> {
        Err(Error::Error(format!("no such table: {}", self.0)))
    }
}

/// The `SQLITE_INDEX_CONSTRAINT_*` code as the safe trait's operator.
fn constraint_op(op: u8) -> Option<super::ConstraintOp> {
    use super::ConstraintOp as C;
    Some(match op {
        SQLITE_INDEX_CONSTRAINT_EQ => C::Eq,
        SQLITE_INDEX_CONSTRAINT_GT => C::Gt,
        SQLITE_INDEX_CONSTRAINT_LE => C::Le,
        SQLITE_INDEX_CONSTRAINT_LT => C::Lt,
        SQLITE_INDEX_CONSTRAINT_GE => C::Ge,
        SQLITE_INDEX_CONSTRAINT_MATCH => C::Match,
        SQLITE_INDEX_CONSTRAINT_LIKE => C::Like,
        SQLITE_INDEX_CONSTRAINT_GLOB => C::Glob,
        _ => return None,
    })
}

impl VtabModule for AppVtab {
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut map: Vec<usize> = Vec::new();
        let mut cons: Vec<super::IndexConstraint> = Vec::new();
        for (i, c) in info.a_constraint.iter().enumerate() {
            let Some(op) = constraint_op(c.op) else {
                continue;
            };
            if c.i_column < 0 || c.i_column as usize >= self.n_col {
                continue;
            }
            cons.push(super::IndexConstraint {
                column: c.i_column as usize,
                op,
                usable: c.usable,
            });
            map.push(i);
        }
        let plan = self.module.dyn_best_index(&cons)?;
        for (k, &i) in map.iter().enumerate() {
            let a = plan.argv_index.get(k).copied().unwrap_or(0);
            if a > 0 && cons[k].usable {
                info.a_constraint_usage[i].argv_index = a as i32;
                info.a_constraint_usage[i].omit = plan.omit.get(k).copied().unwrap_or(false);
            }
        }
        info.idx_num = plan.idx_num;
        info.idx_str = plan.idx_str.clone();
        info.estimated_cost = plan.estimated_cost;
        info.order_by_consumed = plan.order_by_consumed;
        let mut plans = self.plans.borrow_mut();
        if !plans.contains(&plan) {
            plans.push(plan);
        }
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(AppCursor {
            module: Rc::clone(&self.module),
            args: self.args.clone(),
            persistent: self.persistent,
            i_db: self.i_db,
            backing: self.backing(),
            plans: Rc::clone(&self.plans),
            stored: Vec::new(),
            pos: 0,
            cursor: None,
            row: None,
        }))
    }

    fn create(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if !self.persistent {
            return Ok(());
        }
        let coldefs = self
            .columns
            .iter()
            .map(|c| crate::sql::print::ident(c))
            .collect::<Vec<_>>()
            .join(", ");
        let z_backing = self.backing();
        let sql = format!(
            "CREATE TABLE {}({coldefs})",
            crate::sql::print::ident(&z_backing)
        );
        let wp = ctx.writer(self.i_db)?;
        super::vm_shadow::create_table(wp, &z_backing, &sql).map(|_| ())
    }

    fn destroy(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if !self.persistent {
            return Ok(());
        }
        let z_backing = self.backing();
        if backing_root(ctx, self.i_db, &z_backing).is_err() {
            return Ok(());
        }
        let wp = ctx.writer(self.i_db)?;
        super::vm_shadow::drop_table(wp, &z_backing)
    }

    fn has_update(&self) -> bool {
        true
    }

    fn update(&self, ctx: &mut VtabCtx<'_, '_>, argv: &mut [Mem]) -> Result<i64> {
        let int = |m: &Mem| match m.to_value() {
            Value::Integer(i) => Some(i),
            _ => None,
        };
        let values: Vec<Value> = argv.iter().skip(2).map(Mem::to_value).collect();
        let change = if argv.len() == 1 {
            VTabChange::Delete {
                rowid: int(&argv[0]).unwrap_or(0),
            }
        } else if argv[0].to_value() == Value::Null {
            let rowid = int(&argv[1]).or_else(|| {
                self.rowid_column.and_then(|c| match values.get(c) {
                    Some(Value::Integer(i)) => Some(*i),
                    _ => None,
                })
            });
            VTabChange::Insert {
                rowid,
                values: &values,
            }
        } else {
            let rowid = int(&argv[0]).unwrap_or(0);
            VTabChange::Update {
                rowid,
                new_rowid: int(&argv[1]).unwrap_or(rowid),
                values: &values,
            }
        };
        let args = self.arg_refs();
        if self.persistent {
            let z_backing = self.backing();
            match backing_root(ctx, self.i_db, &z_backing) {
                Ok(root) => {
                    let mut store = ShadowStore {
                        ctx,
                        i_db: self.i_db,
                        root,
                    };
                    return self.module.dyn_update(&args, change, &mut store);
                }
                Err(_) => {
                    return self
                        .module
                        .dyn_update(&args, change, &mut NoStore(z_backing));
                }
            }
        }
        self.module
            .dyn_update(&args, change, &mut NoStore(self.backing()))
    }

    fn has_rename(&self) -> bool {
        self.persistent
    }

    fn rename(&self, ctx: &mut VtabCtx<'_, '_>, z_new: &str) -> Result<()> {
        let z_backing = self.backing();
        if backing_root(ctx, self.i_db, &z_backing).is_err() {
            return Ok(());
        }
        let wp = ctx.writer(self.i_db)?;
        super::vm_shadow::rename_table(wp, &z_backing, &format!("{z_new}_data"))
    }
}

/// An open cursor of an [`AppVtab`].
struct AppCursor {
    module: Rc<dyn DynVTabModule>,
    args: Vec<String>,
    persistent: bool,
    i_db: i32,
    backing: String,
    plans: Rc<RefCell<Vec<IndexPlan>>>,
    /// A persistent module's rows (its backing table's).
    stored: Vec<(i64, Vec<Value>)>,
    pos: usize,
    /// Any other module's cursor and current row.
    cursor: Option<Box<dyn DynCursor>>,
    row: Option<Box<dyn DynRow>>,
}

impl VtabCursor for AppCursor {
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        if self.persistent {
            let root = backing_root(ctx, self.i_db, &self.backing)?;
            let src = ctx
                .src(self.i_db)
                .ok_or_else(super::vm_shadow::corrupt_vtab)?;
            self.stored = scan_rows(src, root)?;
            self.pos = 0;
            return Ok(());
        }
        let plan = self
            .plans
            .borrow()
            .iter()
            .find(|p| p.idx_num == idx_num && p.idx_str.as_deref() == idx_str)
            .cloned()
            .unwrap_or_else(|| IndexPlan {
                idx_num,
                idx_str: idx_str.map(String::from),
                ..IndexPlan::default()
            });
        let values: Vec<Value> = argv.iter().map(Mem::to_value).collect();
        let args: Vec<&str> = self.args.iter().map(String::as_str).collect();
        let mut cursor = self.module.dyn_open(&args, &plan, &values)?;
        self.row = cursor.dyn_next()?;
        self.cursor = Some(cursor);
        Ok(())
    }

    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if self.persistent {
            self.pos += 1;
            return Ok(());
        }
        self.row = match self.cursor.as_mut() {
            Some(c) => c.dyn_next()?,
            None => None,
        };
        Ok(())
    }

    fn eof(&self) -> bool {
        if self.persistent {
            self.pos >= self.stored.len()
        } else {
            self.row.is_none()
        }
    }

    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let v = if self.persistent {
            self.stored
                .get(self.pos)
                .and_then(|(_, cols)| cols.get(i as usize).cloned())
                .unwrap_or(Value::Null)
        } else {
            self.row
                .as_ref()
                .map_or(Value::Null, |r| r.dyn_column(i as usize))
        };
        out.set_value(&v);
        Ok(())
    }

    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(if self.persistent {
            self.stored.get(self.pos).map_or(0, |(r, _)| *r)
        } else {
            self.row.as_ref().map_or(0, |r| r.dyn_rowid())
        })
    }
}
