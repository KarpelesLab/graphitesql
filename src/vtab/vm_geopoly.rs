//! The `geopoly` module on the VM: a port of ext/rtree/geopoly.c.
//!
//! A geopoly table is an R-Tree of two dimensions (`RTREE_COORD_REAL32`)
//! that indexes the bounding box of the polygon held in its `_shape`
//! column; `_shape` and the other declared columns are the auxiliary
//! columns `a0`, `a1`, … of `%_rowid`. The node machinery (the node cache,
//! insertion, deletion, the priority-queue search) and the shadow tables
//! are the R-Tree port's (`vm_rtree`); this file holds what geopoly.c
//! defines itself: `geopolyInit` (the declared schema), `geopolyBestIndex`,
//! `geopolyFilter`, `geopolyColumn`, `geopolyUpdate`, `geopolyFindFunction`
//! (which makes `geopoly_overlap(_shape, ?)` and `geopoly_within(_shape, ?)`
//! index constraints, `SQLITE_INDEX_CONSTRAINT_FUNCTION` and `+1`), and the
//! SQL functions as `OP_Function` / `OP_AggStep` call them. The polygon
//! library (parsing, area, overlap, …) is `crate::geopoly`.
//!
//! The module is `iVersion` 3: it has no `xIntegrity`, so `PRAGMA
//! integrity_check` does not look into the shadow tables.

use super::vm_rtree::{
    self as rt, RCell, RTREE_GE, RTREE_LE, RTREE_MAX_AUX_COLUMN, Rtree, RtreeCursor, RtreeInfo,
    SQLITE_NULL, Tree, value_nochange,
};
use super::vm_shadow::{self as sh, corrupt_vtab};
use crate::error::{Error, Result};
use crate::geopoly::GeoPoly;
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::schema::OE_REPLACE;
use crate::vm::vdbe::mem::{MEM_BLOB, MEM_NULL, MEM_STR, Mem};
use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell as StdCell;

/// The `geopoly` module (`geopolyModule`).
pub(crate) const GEOPOLY_MODULE: VtabModuleDef = VtabModuleDef {
    name: "geopoly",
    x_connect: geopoly_connect,
    b_constraint: true,
    e_vtab_risk: SQLITE_VTABRISK_LOW,
};

fn err(z: &str) -> Error {
    Error::Error(String::from(z))
}

/// `geopolyInit` (the part that does not touch the database; the shadow
/// tables of `xCreate` are made by [`VtabModule::create`]).
fn geopoly_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    let argc = a.args.len() + 3;
    if argc >= RTREE_MAX_AUX_COLUMN + 4 {
        return Err(err("Too many columns for a geopoly table"));
    }
    let mut decl = String::from("CREATE TABLE x(_shape");
    let mut col_names = alloc::vec![String::from("_shape")];
    for z in a.args {
        let z = z.trim();
        decl.push(',');
        decl.push_str(z);
        col_names.push(String::from(z));
    }
    decl.push_str(");");
    let info = RtreeInfo {
        z_name: String::from(a.z_tab),
        i_db: a.i_db,
        e_int: false,
        n_dim: 2,
        n_dim2: 4,
        // One for _shape, plus the declared columns.
        n_aux: 1 + a.args.len(),
        n_bytes_per_cell: 8 + 4 * 4,
        col_names,
    };
    Ok(VtabConnect::new(
        decl,
        Box::new(Geopoly {
            rt: Rtree {
                info: Rc::new(info),
                n_row_est: 0,
                cache: Rc::new(StdCell::new(None)),
                shadow_changes: StdCell::new(0),
            },
        }),
    ))
}

/// A connected geopoly table: an [`Rtree`] with the geopoly methods.
#[derive(Debug)]
struct Geopoly {
    rt: Rtree,
}

/// `geopolyFuncParam`: the polygon of a value (a geopoly BLOB or JSON
/// text), or `None` (`*pRc` an error) when it is not a well-formed one.
/// JSON text ends at its first NUL, as for `sqlite3_value_text`.
fn func_param(m: &Mem) -> Option<GeoPoly> {
    if m.flags & MEM_NULL == 0 && m.flags & MEM_STR != 0 && m.flags & MEM_BLOB == 0 {
        let z = &m.z[..m.n()];
        let z = match z.iter().position(|&b| b == 0) {
            Some(i) => &z[..i],
            None => z,
        };
        let t = String::from_utf8_lossy(z).into_owned();
        return crate::geopoly::parse_value(&Value::Text(t.into()));
    }
    crate::geopoly::parse_value(&m.to_value())
}

/// `geopolyBBox(0, pPoly, aCoord, &rc)`: the bounding box `[minX, maxX,
/// minY, maxY]` of the polygon `m`, or `None` (`rc` an error).
fn bbox_of(m: &Mem) -> Option<[f32; 4]> {
    let p = func_param(m)?;
    let (mnx, mxx, mny, mxy) = p.bbox_coords();
    Some([mnx, mxx, mny, mxy])
}

impl Geopoly {
    /// The body of `geopolyUpdate` on the tree `t`.
    fn update_tree(&self, t: &mut Tree<'_>, on_conflict: u8, a_data: &mut [Mem]) -> Result<i64> {
        let n_data = a_data.len();
        let old_rowid_valid = a_data[0].value_type() != SQLITE_NULL;
        let old_rowid = if old_rowid_valid {
            a_data[0].int_value()
        } else {
            0
        };
        let new_rowid_valid = n_data > 1 && a_data[1].value_type() != SQLITE_NULL;
        let new_rowid = if new_rowid_valid {
            a_data[1].int_value()
        } else {
            0
        };
        let mut cell = RCell {
            i_rowid: new_rowid,
            ..RCell::default()
        };
        let mut coord_change = false;
        // pShape.
        let mut shape: Option<Mem> = None;
        if n_data > 1 {
            let mut p_shape = a_data[2].clone();
            if old_rowid_valid && old_rowid != new_rowid && value_nochange(&p_shape) {
                // The rowid changes but _shape does not: read the current
                // _shape (zReadAuxSql, column 2) for the bounding box of the
                // new entry and its %_rowid record.
                if let Some(cols) = sh::read_row(&*t.wp, t.sh.rowid, old_rowid)? {
                    p_shape = Mem::null();
                    if let Some(v) = cols.get(2) {
                        p_shape.set_value(v);
                    }
                }
            }
            shape = Some(p_shape);
        }
        if let Some(p_shape) = &shape
            && (!old_rowid_valid || !value_nochange(p_shape) || old_rowid != new_rowid)
        {
            let Some(bbox) = bbox_of(p_shape) else {
                return Err(err("_shape does not contain a valid polygon"));
            };
            for (c, f) in cell.a_coord.iter_mut().zip(bbox) {
                *c = f.to_bits();
            }
            coord_change = true;
            // A rowid that is already present: a constraint failure, or
            // (OR REPLACE) the old entry is deleted.
            if new_rowid_valid
                && (!old_rowid_valid || old_rowid != new_rowid)
                && t.read_rowid(cell.i_rowid)?.is_some()
            {
                if on_conflict == OE_REPLACE {
                    t.delete_rowid(cell.i_rowid)?;
                } else {
                    return Err(self.rt.constraint_error(0));
                }
            }
        }
        // aData[0] not NULL: the rowid of a record to delete.
        if n_data == 1 || (coord_change && old_rowid_valid) {
            t.delete_rowid(old_rowid)?;
        }
        // Insert the new record into the r-tree.
        if n_data > 1 && coord_change {
            if !new_rowid_valid {
                cell.i_rowid = t.rowid_write(None, None)?;
            }
            let leaf = t.choose_leaf(&cell, 0)?;
            let rc = t.insert_cell(leaf, &cell, 0);
            let rc2 = t.node_release(Some(leaf));
            rc?;
            rc2?;
        }
        // Change the data: pWriteAux,
        // UPDATE %_rowid SET a0=coalesce(?2,a0),a1=?3,… WHERE rowid=?1.
        if let Some(p_shape) = shape {
            let n_aux = self.rt.info.n_aux;
            let mut n_change = 0;
            let a0 = if value_nochange(&p_shape) {
                None
            } else {
                n_change = 1;
                if p_shape.value_type() == 3 {
                    match func_param(&p_shape) {
                        Some(p) => Some(Value::Blob(p.to_blob())),
                        None => return Err(err("SQL logic error")),
                    }
                } else {
                    Some(p_shape.to_value())
                }
            };
            let mut aux: Vec<Value> = Vec::new();
            for jj in 1..n_data.saturating_sub(2) {
                n_change += 1;
                aux.push(a_data[jj + 2].to_value());
            }
            if n_change > 0
                && let Some(mut cols) = sh::read_row(&*t.wp, t.sh.rowid, cell.i_rowid)?
            {
                cols.resize(2 + n_aux, Value::Null);
                // coalesce(?2, a0): a NULL keeps the stored _shape.
                if let Some(v) = a0
                    && !matches!(v, Value::Null)
                {
                    cols[2] = v;
                }
                for (jj, v) in aux.into_iter().enumerate() {
                    if let Some(c) = cols.get_mut(3 + jj) {
                        *c = v;
                    }
                }
                sh::write_row(t.wp, t.sh.rowid, cell.i_rowid, &cols)?;
                // The UPDATE of pWriteAux changes the row: it counts in
                // total_changes() like the other shadow-table writes.
                t.n_changes += 1;
            }
        }
        Ok(cell.i_rowid)
    }
}

/// `geopolyOverlapFunc` as the `xFindFunction` overload.
fn overlap_overload() -> VtabFuncImpl {
    Rc::new(|_ctx: &mut VtabCtx<'_, '_>, args: &[Mem], out: &mut Mem| overlap_func(args, out))
}

/// `geopolyWithinFunc` as the `xFindFunction` overload.
fn within_overload() -> VtabFuncImpl {
    Rc::new(|_ctx: &mut VtabCtx<'_, '_>, args: &[Mem], out: &mut Mem| within_func(args, out))
}

impl VtabModule for Geopoly {
    /// `geopolyBestIndex`: `1` / `"rowid"` for a rowid lookup, `2` / `3`
    /// and `"rtree"` for a `geopoly_overlap()` / `geopoly_within()` query,
    /// `4` / `"fullscan"` otherwise.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut i_rowid_term = None;
        let mut i_func_term = None;
        let mut idx_num = 0;
        for (ii, p) in info.a_constraint.iter().enumerate() {
            if !p.usable {
                continue;
            }
            if p.i_column < 0 && p.op == SQLITE_INDEX_CONSTRAINT_EQ {
                i_rowid_term = Some(ii);
                break;
            }
            if p.i_column == 0 && p.op >= SQLITE_INDEX_CONSTRAINT_FUNCTION {
                // FUNCTION for geopoly_overlap(), FUNCTION+1 for
                // geopoly_within() (geopolyFindFunction).
                i_func_term = Some(ii);
                idx_num = i32::from(p.op - SQLITE_INDEX_CONSTRAINT_FUNCTION) + 2;
            }
        }
        if let Some(ii) = i_rowid_term {
            info.idx_num = 1;
            info.idx_str = Some(String::from("rowid"));
            info.a_constraint_usage[ii].argv_index = 1;
            info.a_constraint_usage[ii].omit = true;
            info.estimated_cost = 30.0;
            info.estimated_rows = 1;
            info.idx_flags = SQLITE_INDEX_SCAN_UNIQUE;
            return Ok(BEST_INDEX_OK);
        }
        if let Some(ii) = i_func_term {
            info.idx_num = idx_num;
            info.idx_str = Some(String::from("rtree"));
            info.a_constraint_usage[ii].argv_index = 1;
            info.a_constraint_usage[ii].omit = false;
            info.estimated_cost = 300.0;
            info.estimated_rows = 10;
            return Ok(BEST_INDEX_OK);
        }
        info.idx_num = 4;
        info.idx_str = Some(String::from("fullscan"));
        info.estimated_cost = 3_000_000.0;
        info.estimated_rows = 100_000;
        Ok(BEST_INDEX_OK)
    }

    /// `rtreeOpen`.
    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(GeopolyCursor {
            c: self.rt.cursor(),
        }))
    }

    /// The `xCreate` half of `geopolyInit`: `getNodeSize` and the shadow
    /// tables of `rtreeSqlInit`, as for an R-Tree.
    fn create(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.rt.create(ctx)
    }

    /// `rtreeDestroy`.
    fn destroy(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.rt.destroy(ctx)
    }

    fn has_update(&self) -> bool {
        true
    }

    /// `geopolyUpdate`.
    fn update(&self, ctx: &mut VtabCtx<'_, '_>, argv: &mut [Mem]) -> Result<i64> {
        let on_conflict = ctx.on_conflict;
        self.rt
            .with_tree(ctx, |t| self.update_tree(t, on_conflict, argv))
    }

    fn has_rename(&self) -> bool {
        true
    }

    /// `rtreeRename`.
    fn rename(&self, ctx: &mut VtabCtx<'_, '_>, z_new: &str) -> Result<()> {
        self.rt.rename(ctx, z_new)
    }

    /// `geopolyFindFunction`: `geopoly_overlap` and `geopoly_within` (any
    /// case), usable by `xBestIndex`.
    fn take_shadow_changes(&self) -> i64 {
        self.rt.shadow_changes.replace(0)
    }
    fn find_function(&self, _n_arg: i32, z_name: &str) -> Option<VtabFunction> {
        if z_name.eq_ignore_ascii_case("geopoly_overlap") {
            return Some(VtabFunction {
                x_func: overlap_overload(),
                rc: i32::from(SQLITE_INDEX_CONSTRAINT_FUNCTION),
            });
        }
        if z_name.eq_ignore_ascii_case("geopoly_within") {
            return Some(VtabFunction {
                x_func: within_overload(),
                rc: i32::from(SQLITE_INDEX_CONSTRAINT_FUNCTION) + 1,
            });
        }
        None
    }
}

/// A geopoly cursor (`RtreeCursor` with `geopolyFilter` and
/// `geopolyColumn`).
struct GeopolyCursor {
    c: RtreeCursor,
}

impl VtabCursor for GeopolyCursor {
    /// `geopolyFilter`: `1` rowid lookup, `2` overlap and `3` within
    /// queries (the bounding box of the polygon `argv[0]` as constraints on
    /// the r-tree), `4` full scan.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        let c = &mut self.c;
        c.reset();
        let info = c.info.clone();
        let Some(src) = ctx.src(info.i_db) else {
            c.at_eof = true;
            return Ok(());
        };
        let s = rt::shadow_of(&info, &c.cache, src)?;
        c.sh = Some(s);
        if idx_num == 1 {
            return c.filter_rowid(src, s, argv);
        }
        let root = c.node(src, 1)?;
        let i_depth = rt::read_int16(&root);
        if idx_num <= 3 {
            let Some(bbox) = argv.first().and_then(bbox_of) else {
                return Err(err("SQL logic error"));
            };
            let k = |op, i_coord, f: f32| rt::Constraint {
                op,
                i_coord,
                r_value: f64::from(f),
            };
            c.constraints = if idx_num == 2 {
                // Overlap query.
                alloc::vec![
                    k(RTREE_LE, 0, bbox[1]),
                    k(RTREE_GE, 1, bbox[0]),
                    k(RTREE_LE, 2, bbox[3]),
                    k(RTREE_GE, 3, bbox[2]),
                ]
            } else {
                // Within query.
                alloc::vec![
                    k(RTREE_GE, 0, bbox[0]),
                    k(RTREE_LE, 1, bbox[1]),
                    k(RTREE_GE, 2, bbox[2]),
                    k(RTREE_LE, 3, bbox[3]),
                ]
            };
        }
        c.start_scan(src, i_depth)
    }

    /// `rtreeNext`.
    fn next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.c.next(ctx)
    }

    /// `rtreeEof`.
    fn eof(&self) -> bool {
        self.c.eof()
    }

    /// `geopolyColumn`: the auxiliary column `i` (`_shape` is column 0)
    /// from `%_rowid`; nothing for an unchanged `_shape` of an UPDATE.
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let info = self.c.info.clone();
        let Some(src) = ctx.src(info.i_db) else {
            return Ok(());
        };
        let Some((node, i_cell)) = self.c.current(src)? else {
            return Ok(());
        };
        if i == 0 && ctx.nochange {
            return Ok(());
        }
        if i >= 0 && i as usize <= info.n_aux {
            let s = self.c.sh.ok_or_else(corrupt_vtab)?;
            let rowid = info.get_rowid(&node, i_cell);
            if let Some(cols) = sh::read_row(src, s.rowid, rowid)?
                && let Some(v) = cols.get(i as usize + 2)
            {
                out.set_value(v);
            }
        }
        Ok(())
    }

    /// `rtreeRowid`.
    fn rowid(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        self.c.rowid(ctx)
    }
}

// ---------------------------------------------------------------------
// The SQL functions
// ---------------------------------------------------------------------

/// An `xSFunc` of a geopoly SQL function: the arguments and the result
/// (which arrives NULL).
pub(crate) type ScalarFn = fn(&[Mem], &mut Mem) -> Result<()>;

/// The implementation of the scalar geopoly function `z_name` (as
/// registered by `sqlite3_geopoly_init`), if it is one.
pub(crate) fn scalar_function(z_name: &str) -> Option<ScalarFn> {
    if !z_name.starts_with("geopoly_") {
        return None;
    }
    Some(match z_name {
        "geopoly_area" => area_func,
        "geopoly_blob" => blob_func,
        "geopoly_json" => json_func,
        "geopoly_svg" => svg_func,
        "geopoly_within" => within_func,
        "geopoly_contains_point" => contains_point_func,
        "geopoly_overlap" => overlap_func,
        "geopoly_debug" => debug_func,
        "geopoly_bbox" => bbox_func,
        "geopoly_xform" => xform_func,
        "geopoly_regular" => regular_func,
        "geopoly_ccw" => ccw_func,
        _ => return None,
    })
}

/// `geopolyBlobFunc`.
fn blob_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    if let Some(p) = func_param(&argv[0]) {
        out.set_blob(&p.to_blob());
    }
    Ok(())
}

/// `geopolyJsonFunc`.
fn json_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    if let Some(p) = func_param(&argv[0]) {
        out.set_str(p.to_json().as_bytes());
    }
    Ok(())
}

/// `geopolySvgFunc`.
fn svg_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    let Some(a0) = argv.first() else {
        return Ok(());
    };
    if let Some(p) = func_param(a0) {
        let extra: Vec<Option<String>> = argv[1..]
            .iter()
            .map(|m| {
                crate::vm::vdbe::exec_vtab::mem_text(m).map(|mut z| {
                    // `%s` stops at a NUL.
                    if let Some(i) = z.find('\0') {
                        z.truncate(i);
                    }
                    z
                })
            })
            .collect();
        out.set_str(p.to_svg(&extra).as_bytes());
    }
    Ok(())
}

/// `geopolyXformFunc`.
fn xform_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    let p = func_param(&argv[0]);
    let a: Vec<f64> = argv[1..7].iter().map(Mem::real_value).collect();
    if let Some(p) = p {
        out.set_blob(&p.xform(a[0], a[1], a[2], a[3], a[4], a[5]).to_blob());
    }
    Ok(())
}

/// `geopolyAreaFunc`.
fn area_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    if let Some(p) = func_param(&argv[0]) {
        out.set_real(p.area());
    }
    Ok(())
}

/// `geopolyCcwFunc`.
fn ccw_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    if let Some(p) = func_param(&argv[0]) {
        out.set_blob(&p.ccw().to_blob());
    }
    Ok(())
}

/// `geopolyRegularFunc`.
fn regular_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    let x = argv[0].real_value();
    let y = argv[1].real_value();
    let r = argv[2].real_value();
    let n = argv[3].int_value();
    if n < 3 || r <= 0.0 || r >= 1e300 {
        return Ok(());
    }
    if let Some(p) = crate::geopoly::regular(x, y, r, n) {
        out.set_blob(&p.to_blob());
    }
    Ok(())
}

/// `geopolyBBoxFunc`.
fn bbox_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    if let Some(p) = func_param(&argv[0]) {
        out.set_blob(&p.bbox().to_blob());
    }
    Ok(())
}

/// `geopolyBBoxStep` (the `geopoly_group_bbox` step): fold the bounding
/// box of a valid polygon into `acc`; other values are ignored.
pub(crate) fn bbox_step(acc: &mut Option<[f32; 4]>, arg: &Mem) {
    let Some(a) = bbox_of(arg) else {
        return;
    };
    match acc {
        None => *acc = Some(a),
        Some(b) => {
            if a[0] < b[0] {
                b[0] = a[0];
            }
            if a[1] > b[1] {
                b[1] = a[1];
            }
            if a[2] < b[2] {
                b[2] = a[2];
            }
            if a[3] > b[3] {
                b[3] = a[3];
            }
        }
    }
}

/// `geopolyBBoxFinal`: the bounding box as a polygon, NULL when no row
/// contributed.
pub(crate) fn bbox_final(acc: &Option<[f32; 4]>, out: &mut Mem) {
    match acc {
        Some(b) => out.set_blob(&GeoPoly::from_bbox(b[0], b[1], b[2], b[3]).to_blob()),
        None => out.set_null(),
    }
}

/// `geopolyContainsPointFunc`.
fn contains_point_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    let p1 = func_param(&argv[0]);
    let x0 = argv[1].real_value();
    let y0 = argv[2].real_value();
    if let Some(p1) = p1 {
        out.set_int(p1.contains_point(x0, y0));
    }
    Ok(())
}

/// `geopolyWithinFunc`.
fn within_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    if let (Some(p1), Some(p2)) = (func_param(&argv[0]), func_param(&argv[1])) {
        out.set_int(crate::geopoly::within(&p1, &p2));
    }
    Ok(())
}

/// `geopolyOverlapFunc`.
fn overlap_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    if let (Some(p1), Some(p2)) = (func_param(&argv[0]), func_param(&argv[1])) {
        out.set_int(crate::geopoly::overlap(&p1, &p2));
    }
    Ok(())
}

/// `geopolyDebugFunc` (without `GEOPOLY_ENABLE_DEBUG`: nothing).
fn debug_func(_argv: &[Mem], _out: &mut Mem) -> Result<()> {
    Ok(())
}
