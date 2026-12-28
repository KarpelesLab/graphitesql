//! The R-Tree module (`rtree`, `rtree_i32`) on the VM: a port of
//! ext/rtree/rtree.c.
//!
//! The tree lives in the shadow tables `%_node` (one blob per node),
//! `%_rowid` (entry → leaf node, plus the auxiliary columns `a0`…) and
//! `%_parent` (node → parent node), byte-for-byte SQLite's format; the
//! node cache, the R*-tree insertion (`ChooseLeaf`, `SplitNode` with the
//! "star" split, `AdjustTree`), the deletion with reinsertion, the
//! priority-queue search and the integrity check follow the C code step
//! by step so the shadow tables written here are identical to SQLite's.
//! The shadow-table statements of the C code (`pWriteNode`, `pReadRowid`,
//! …) are the equivalent b-tree reads and writes (see `vm_shadow`).
//!
//! The `pub(super)` items are shared with the geopoly port (`vm_geopoly`),
//! an R-Tree of two dimensions whose `_shape` is an auxiliary column.

use super::vm_shadow::{self as sh, corrupt_vtab, quote_w};
use crate::error::{Error, Result};
use crate::pager::{PageSource, WritePager};
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::schema::OE_REPLACE;
use crate::vm::vdbe::mem::{MEM_NULL, MEM_ZERO, Mem};
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell as StdCell;

const RTREE_MAX_DIMENSIONS: usize = 5;
pub(super) const RTREE_MAX_AUX_COLUMN: usize = 100;
const RTREE_MAXCELLS: usize = 51;
const RTREE_MAX_DEPTH: i32 = 40;
const RTREE_DEFAULT_ROWEST: i64 = 1_048_576;
/// `RTREE_MIN_ROWEST`.
const RTREE_MIN_ROWEST: i64 = 100;

const RTREE_EQ: u8 = 0x41;
pub(super) const RTREE_LE: u8 = 0x42;
const RTREE_LT: u8 = 0x43;
pub(super) const RTREE_GE: u8 = 0x44;
const RTREE_GT: u8 = 0x45;
const RTREE_MATCH: u8 = 0x46;
const RTREE_TRUE: u8 = 0x3f;
const RTREE_FALSE: u8 = 0x40;

const NOT_WITHIN: u8 = 0;
const PARTLY_WITHIN: u8 = 1;
const FULLY_WITHIN: u8 = 2;

/// `sqlite3_value_type` codes.
const SQLITE_INTEGER: i32 = 1;
const SQLITE_FLOAT: i32 = 2;
pub(super) const SQLITE_NULL: i32 = 5;

/// What does not change for a connected table (`Rtree`'s settings).
#[derive(Debug, Clone)]
pub(super) struct RtreeInfo {
    /// `zName`.
    pub(super) z_name: String,
    /// The database of the table.
    pub(super) i_db: i32,
    /// `eCoordType == RTREE_COORD_INT32`.
    pub(super) e_int: bool,
    /// `nDim`.
    pub(super) n_dim: usize,
    /// `nDim2`.
    pub(super) n_dim2: usize,
    /// `nAux`.
    pub(super) n_aux: usize,
    /// `nBytesPerCell`.
    pub(super) n_bytes_per_cell: usize,
    /// The declared column names (`sqlite3_column_name` of `SELECT *`).
    pub(super) col_names: Vec<String>,
}

/// The shadow tables of the table as of a schema cookie: their roots and
/// `iNodeSize`.
#[derive(Debug, Clone, Copy)]
pub(super) struct Shadow {
    cookie: u32,
    node: u32,
    pub(super) rowid: u32,
    parent: u32,
    node_size: usize,
}

/// `Rtree`: a connected R-Tree.
#[derive(Debug)]
pub(crate) struct Rtree {
    pub(super) info: Rc<RtreeInfo>,
    /// `nRowEst`.
    pub(super) n_row_est: i64,
    pub(super) cache: Rc<StdCell<Option<Shadow>>>,
    /// Rows the shadow-table statements of the last `xCreate` / `xUpdate`
    /// changed: `rtree.c` runs them as statements, which count in
    /// `sqlite3_total_changes()`.
    pub(super) shadow_changes: StdCell<i64>,
}

/// The module definitions.
pub(crate) const RTREE_MODULE: VtabModuleDef = VtabModuleDef {
    name: "rtree",
    x_connect: rtree_connect,
    b_constraint: true,
    e_vtab_risk: SQLITE_VTABRISK_LOW,
};
/// `rtree_i32`.
pub(crate) const RTREE_I32_MODULE: VtabModuleDef = VtabModuleDef {
    name: "rtree_i32",
    x_connect: rtree_connect,
    b_constraint: true,
    e_vtab_risk: SQLITE_VTABRISK_LOW,
};

fn err(z: &str) -> Error {
    Error::Error(String::from(z))
}

/// `rtreeInit` (the part that does not touch the database).
pub(crate) fn rtree_connect(a: &VtabArgs<'_>) -> Result<VtabConnect> {
    let e_int = a.z_module.eq_ignore_ascii_case("rtree_i32");
    let argc = a.args.len() + 3;
    if !(6..=RTREE_MAX_AUX_COLUMN + 3).contains(&argc) {
        return Err(err(if argc >= 6 {
            "Too many columns for an rtree table"
        } else {
            "Too few columns for an rtree table"
        }));
    }
    let args: Vec<&str> = a.args.iter().map(|z| z.trim()).collect();
    let mut decl = String::from("CREATE TABLE x(");
    let tok = |z: &str| String::from(&z[..sh::token_len(z)]);
    let mut col_names = Vec::new();
    let t0 = tok(args[0]);
    decl.push_str(&t0);
    decl.push_str(" INT");
    col_names.push(super::vm_dbstat::sqlite3_dequote(&t0));
    let mut n_aux = 0;
    let mut n_dim2 = 0;
    let mut ii = 1;
    while ii < args.len() {
        let z = args[ii];
        if let Some(rest) = z.strip_prefix('+') {
            n_aux += 1;
            let t = tok(rest);
            decl.push(',');
            decl.push_str(&t);
            col_names.push(super::vm_dbstat::sqlite3_dequote(&t));
        } else if n_aux > 0 {
            break;
        } else {
            n_dim2 += 1;
            let t = tok(z);
            decl.push(',');
            decl.push_str(&t);
            decl.push_str(if e_int { " INT" } else { " REAL" });
            col_names.push(super::vm_dbstat::sqlite3_dequote(&t));
        }
        ii += 1;
    }
    decl.push_str(");");
    if ii < args.len() {
        return Err(err("Auxiliary rtree columns must be last"));
    }
    // sqlite3_declare_vtab: a declaration that does not parse (`rtree(+id,
    // …)` declares `+id INT`) fails with the parser's message.
    if let Err(Error::Parse(m) | Error::ParseAt(m, _)) = crate::sql::parse_one(&decl) {
        return Err(Error::Error(m));
    }
    let n_dim = n_dim2 / 2;
    if n_dim < 1 {
        return Err(err("Too few columns for an rtree table"));
    } else if n_dim2 > RTREE_MAX_DIMENSIONS * 2 {
        return Err(err("Too many columns for an rtree table"));
    } else if n_dim2 % 2 != 0 {
        return Err(err("Wrong number of columns for an rtree table"));
    }
    let info = RtreeInfo {
        z_name: String::from(a.z_tab),
        i_db: a.i_db,
        e_int,
        n_dim,
        n_dim2,
        n_aux,
        n_bytes_per_cell: 8 + n_dim2 * 4,
        col_names,
    };
    Ok(VtabConnect::new(
        decl,
        Box::new(Rtree {
            info: Rc::new(info),
            n_row_est: RTREE_DEFAULT_ROWEST,
            cache: Rc::new(StdCell::new(None)),
            shadow_changes: StdCell::new(0),
        }),
    ))
}

/// The shadow tables of `info` in `src` (cached by schema cookie);
/// `getNodeSize` for a connected table.
pub(super) fn shadow_of(
    info: &RtreeInfo,
    cache: &StdCell<Option<Shadow>>,
    src: &dyn PageSource,
) -> Result<Shadow> {
    let cookie = src.header().schema_cookie;
    if let Some(s) = cache.get()
        && s.cookie == cookie
    {
        return Ok(s);
    }
    let rows = sh::master_rows(src)?;
    let root = |suffix: &str| {
        let z = alloc::format!("{}{}", info.z_name, suffix);
        sh::table_root(&rows, &z).ok_or_else(|| Error::Error(alloc::format!("no such table: {z}")))
    };
    let node = root("_node")?;
    let rowid = root("_rowid")?;
    let parent = root("_parent")?;
    let node_size = match sh::read_row(src, node, 1)? {
        Some(cols) => match cols.get(1) {
            Some(Value::Blob(b)) => b.len(),
            Some(Value::Text(t)) => t.as_bytes().len(),
            _ => 0,
        },
        None => 0,
    };
    if node_size < 512 - 64 {
        return Err(Error::CorruptCode(
            alloc::format!(
                "undersize RTree blobs in \"{}_node\"",
                info.z_name.replace('\'', "''")
            ),
            crate::error::SQLITE_CORRUPT_VTAB,
        ));
    }
    let s = Shadow {
        cookie,
        node,
        rowid,
        parent,
        node_size,
    };
    cache.set(Some(s));
    Ok(s)
}

// ---------------------------------------------------------------------
// Node and cell helpers
// ---------------------------------------------------------------------

pub(super) fn read_int16(p: &[u8]) -> i32 {
    i32::from(u16::from_be_bytes([p[0], p[1]]))
}
fn write_int16(p: &mut [u8], i: i32) {
    p[..2].copy_from_slice(&(i as u16).to_be_bytes());
}
fn read_int64(p: &[u8]) -> i64 {
    i64::from_be_bytes(p[..8].try_into().unwrap_or([0; 8]))
}
fn read_coord(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[..4].try_into().unwrap_or([0; 4]))
}
fn ncell(data: &[u8]) -> usize {
    read_int16(&data[2..]) as usize
}

/// `RtreeCell`: the rowid and the raw (f32 or i32) coordinates.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct RCell {
    pub(super) i_rowid: i64,
    pub(super) a_coord: [u32; RTREE_MAX_DIMENSIONS * 2],
}

impl RtreeInfo {
    /// `RTREE_DECODE_COORD` / `DCOORD`.
    fn dcoord(&self, c: u32) -> f64 {
        if self.e_int {
            f64::from(c as i32)
        } else {
            f64::from(f32::from_bits(c))
        }
    }
    /// `RTREE_MINCELLS`.
    fn min_cells(&self, node_size: usize) -> usize {
        ((node_size - 4) / self.n_bytes_per_cell) / 3
    }
    fn get_cell(&self, data: &[u8], i_cell: usize) -> RCell {
        let off = 4 + self.n_bytes_per_cell * i_cell;
        let mut c = RCell {
            i_rowid: read_int64(&data[off..]),
            ..RCell::default()
        };
        for ii in 0..self.n_dim2 {
            c.a_coord[ii] = read_coord(&data[off + 8 + 4 * ii..]);
        }
        c
    }
    pub(super) fn get_rowid(&self, data: &[u8], i_cell: usize) -> i64 {
        read_int64(&data[4 + self.n_bytes_per_cell * i_cell..])
    }
    fn overwrite_cell(&self, data: &mut [u8], c: &RCell, i_cell: usize) {
        let off = 4 + self.n_bytes_per_cell * i_cell;
        data[off..off + 8].copy_from_slice(&c.i_rowid.to_be_bytes());
        for (ii, v) in c.a_coord[..self.n_dim2].iter().enumerate() {
            let o = off + 8 + 4 * ii;
            data[o..o + 4].copy_from_slice(&v.to_be_bytes());
        }
    }
    /// `cellArea`.
    fn cell_area(&self, p: &RCell) -> f64 {
        let mut area = 1.0f64;
        for d in (0..self.n_dim).rev() {
            let diff = if self.e_int {
                (i64::from(p.a_coord[d * 2 + 1] as i32) - i64::from(p.a_coord[d * 2] as i32)) as f64
            } else {
                f64::from(f32::from_bits(p.a_coord[d * 2 + 1]) - f32::from_bits(p.a_coord[d * 2]))
            };
            if d == 4 {
                area = diff;
            } else {
                area *= diff;
            }
        }
        area
    }
    /// `cellMargin`.
    fn cell_margin(&self, p: &RCell) -> f64 {
        let mut margin = 0.0;
        let mut ii = self.n_dim2 as isize - 2;
        loop {
            let i = ii as usize;
            margin += self.dcoord(p.a_coord[i + 1]) - self.dcoord(p.a_coord[i]);
            ii -= 2;
            if ii < 0 {
                break;
            }
        }
        margin
    }
    /// `cellUnion`.
    fn cell_union(&self, p1: &mut RCell, p2: &RCell) {
        let mut ii = 0;
        while ii < self.n_dim2 {
            if self.e_int {
                let (a0, b0) = (p1.a_coord[ii] as i32, p2.a_coord[ii] as i32);
                let (a1, b1) = (p1.a_coord[ii + 1] as i32, p2.a_coord[ii + 1] as i32);
                p1.a_coord[ii] = (if a0 < b0 { a0 } else { b0 }) as u32;
                p1.a_coord[ii + 1] = (if a1 > b1 { a1 } else { b1 }) as u32;
            } else {
                let (a0, b0) = (
                    f32::from_bits(p1.a_coord[ii]),
                    f32::from_bits(p2.a_coord[ii]),
                );
                let (a1, b1) = (
                    f32::from_bits(p1.a_coord[ii + 1]),
                    f32::from_bits(p2.a_coord[ii + 1]),
                );
                p1.a_coord[ii] = (if a0 < b0 { a0 } else { b0 }).to_bits();
                p1.a_coord[ii + 1] = (if a1 > b1 { a1 } else { b1 }).to_bits();
            }
            ii += 2;
        }
    }
    /// `cellContains`.
    fn cell_contains(&self, p1: &RCell, p2: &RCell) -> bool {
        let mut ii = 0;
        while ii < self.n_dim2 {
            if self.e_int {
                if (p2.a_coord[ii] as i32) < (p1.a_coord[ii] as i32)
                    || (p2.a_coord[ii + 1] as i32) > (p1.a_coord[ii + 1] as i32)
                {
                    return false;
                }
            } else if f32::from_bits(p2.a_coord[ii]) < f32::from_bits(p1.a_coord[ii])
                || f32::from_bits(p2.a_coord[ii + 1]) > f32::from_bits(p1.a_coord[ii + 1])
            {
                return false;
            }
            ii += 2;
        }
        true
    }
    /// `cellOverlap` with a single other cell.
    fn cell_overlap(&self, p: &RCell, a: &RCell) -> f64 {
        let mut o = 1.0f64;
        let mut jj = 0;
        while jj < self.n_dim2 {
            let x1 = fmax(self.dcoord(p.a_coord[jj]), self.dcoord(a.a_coord[jj]));
            let x2 = fmin(
                self.dcoord(p.a_coord[jj + 1]),
                self.dcoord(a.a_coord[jj + 1]),
            );
            if x2 < x1 {
                o = 0.0;
                break;
            }
            o *= x2 - x1;
            jj += 2;
        }
        0.0 + o
    }
}

/// `MAX(x,y)` / `MIN(x,y)` (the C macros).
fn fmax(x: f64, y: f64) -> f64 {
    if x > y { x } else { y }
}
fn fmin(x: f64, y: f64) -> f64 {
    if x < y { x } else { y }
}

/// `sqlite3_value_numeric_type`.
fn numeric_type(m: &mut Mem) -> i32 {
    if m.value_type() == 3 {
        m.apply_numeric_affinity(false);
    }
    m.value_type()
}

/// `sqlite3_value_nochange`.
pub(super) fn value_nochange(m: &Mem) -> bool {
    m.flags & (MEM_NULL | MEM_ZERO) == (MEM_NULL | MEM_ZERO)
}

/// `rtreeValueDown`.
fn rtree_value_down(m: &Mem) -> f32 {
    let d = m.real_value();
    let mut f = d as f32;
    if f64::from(f) > d {
        let x = f.to_bits();
        let x = if x & 0x8000_0000 != 0 {
            x.wrapping_add(1)
        } else {
            x.wrapping_sub(1)
        };
        f = f32::from_bits(x);
    }
    f
}

/// `rtreeValueUp`.
fn rtree_value_up(m: &Mem) -> f32 {
    let d = m.real_value();
    let mut f = d as f32;
    if f64::from(f) < d {
        let x = f.to_bits();
        let x = if x & 0x8000_0000 != 0 {
            x.wrapping_sub(1)
        } else {
            x.wrapping_add(1)
        };
        f = f32::from_bits(x);
    }
    f
}

/// `rtreeValueInt32`.
fn rtree_value_int32(m: &Mem) -> i32 {
    m.int_value()
        .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// `sqlite3IntFloatCompare`.
fn int_float_compare(i: i64, r: f64) -> i32 {
    if r.is_nan() {
        return 1;
    }
    if r < -9_223_372_036_854_775_808.0 {
        return 1;
    }
    if r >= 9_223_372_036_854_775_808.0 {
        return -1;
    }
    let y = r as i64;
    if i < y {
        return -1;
    }
    if i > y {
        return 1;
    }
    let s = i as f64;
    if s < r {
        -1
    } else if s > r {
        1
    } else {
        0
    }
}

// ---------------------------------------------------------------------
// The node cache and the tree algorithms (one per xUpdate)
// ---------------------------------------------------------------------

/// `RtreeNode`.
struct Node {
    /// `iNode` (0 for a node not yet written).
    i_node: i64,
    n_ref: i32,
    /// `pParent` (an index into `Tree::nodes`).
    parent: Option<usize>,
    is_dirty: bool,
    data: Vec<u8>,
}

/// The `Rtree` state while one `xUpdate` runs: the node cache over the
/// shadow tables of `wp`.
pub(super) struct Tree<'a> {
    info: &'a RtreeInfo,
    pub(super) sh: Shadow,
    pub(super) wp: &'a mut WritePager,
    nodes: Vec<Option<Node>>,
    /// `aHash`.
    hash: BTreeMap<i64, usize>,
    /// `pDeleted`.
    deleted: Vec<usize>,
    /// `iDepth`.
    i_depth: i32,
    /// The rowid of the last shadow-table INSERT (`db->lastRowid`).
    last_rowid: Option<i64>,
    /// Rows changed by the shadow-table statements (`nTotalChange`).
    pub(super) n_changes: i64,
}

impl Tree<'_> {
    fn n(&self, i: usize) -> &Node {
        self.nodes[i].as_ref().expect("live rtree node")
    }
    fn nm(&mut self, i: usize) -> &mut Node {
        self.nodes[i].as_mut().expect("live rtree node")
    }
    fn ncell(&self, i: usize) -> usize {
        ncell(&self.n(i).data)
    }
    fn get_cell(&self, i: usize, i_cell: usize) -> RCell {
        self.info.get_cell(&self.n(i).data, i_cell)
    }
    fn get_rowid(&self, i: usize, i_cell: usize) -> i64 {
        self.info.get_rowid(&self.n(i).data, i_cell)
    }
    fn min_cells(&self) -> usize {
        self.info.min_cells(self.sh.node_size)
    }

    // -- the shadow-table statements --

    /// `pReadRowid`.
    pub(super) fn read_rowid(&self, i_rowid: i64) -> Result<Option<i64>> {
        Ok(
            sh::read_row(&*self.wp, self.sh.rowid, i_rowid)?.map(|c| match c.get(1) {
                Some(Value::Integer(i)) => *i,
                Some(Value::Real(r)) => *r as i64,
                _ => 0,
            }),
        )
    }
    /// `pReadParent`.
    fn read_parent(&self, i_node: i64) -> Result<Option<i64>> {
        Ok(
            sh::read_row(&*self.wp, self.sh.parent, i_node)?.map(|c| match c.get(1) {
                Some(Value::Integer(i)) => *i,
                Some(Value::Real(r)) => *r as i64,
                _ => 0,
            }),
        )
    }
    /// An `INSERT OR REPLACE` of `cols` at `key` (a new rowid if `None`).
    fn insert(&mut self, root: u32, key: Option<i64>, cols: &[Value]) -> Result<i64> {
        let key = match key {
            Some(k) => k,
            None => sh::new_rowid(&*self.wp, root)?,
        };
        sh::write_row(self.wp, root, key, cols)?;
        self.last_rowid = Some(key);
        self.n_changes += 1;
        Ok(key)
    }
    /// A `DELETE … WHERE rowid = ?` of a shadow table (one change when the
    /// row existed).
    fn delete(&mut self, root: u32, rowid: i64) -> Result<()> {
        if crate::btree::delete_table(self.wp, root, rowid)? {
            self.n_changes += 1;
        }
        Ok(())
    }
    /// `rowidWrite` (`pWriteRowid`, the upsert form with auxiliary
    /// columns). `None` binds NULL.
    pub(super) fn rowid_write(&mut self, i_rowid: Option<i64>, i_node: Option<i64>) -> Result<i64> {
        let nodeno = i_node.map_or(Value::Null, Value::Integer);
        if self.info.n_aux == 0 {
            return self.insert(self.sh.rowid, i_rowid, &[Value::Null, nodeno]);
        }
        if let Some(r) = i_rowid
            && let Some(mut cols) = sh::read_row(&*self.wp, self.sh.rowid, r)?
        {
            // ON CONFLICT(rowid) DO UPDATE SET nodeno=excluded.nodeno
            cols.resize(2 + self.info.n_aux, Value::Null);
            cols[1] = nodeno;
            sh::write_row(self.wp, self.sh.rowid, r, &cols)?;
            self.n_changes += 1;
            return Ok(r);
        }
        let mut cols = vec![Value::Null; 2 + self.info.n_aux];
        cols[1] = nodeno;
        self.insert(self.sh.rowid, i_rowid, &cols)
    }
    /// `parentWrite`.
    fn parent_write(&mut self, i_node: i64, i_par: i64) -> Result<()> {
        self.insert(
            self.sh.parent,
            Some(i_node),
            &[Value::Null, Value::Integer(i_par)],
        )
        .map(|_| ())
    }

    // -- the node cache --

    /// `nodeReference`.
    fn node_reference(&mut self, p: Option<usize>) {
        if let Some(i) = p {
            self.nm(i).n_ref += 1;
        }
    }

    /// `nodeNew`.
    fn node_new(&mut self, parent: Option<usize>) -> usize {
        self.nodes.push(Some(Node {
            i_node: 0,
            n_ref: 1,
            parent,
            is_dirty: true,
            data: vec![0; self.sh.node_size],
        }));
        self.node_reference(parent);
        self.nodes.len() - 1
    }

    /// `nodeAcquire`.
    fn node_acquire(&mut self, i_node: i64, parent: Option<usize>) -> Result<usize> {
        if let Some(&i) = self.hash.get(&i_node) {
            if parent.is_some() && parent != self.n(i).parent {
                return Err(corrupt_vtab());
            }
            self.nm(i).n_ref += 1;
            return Ok(i);
        }
        if i_node <= 0 {
            return Err(corrupt_vtab());
        }
        let data = match sh::read_row(&*self.wp, self.sh.node, i_node)? {
            Some(mut c) if c.len() > 1 => match c.swap_remove(1) {
                Value::Blob(b) => b,
                Value::Text(t) => t.into_bytes(),
                _ => return Err(corrupt_vtab()),
            },
            _ => return Err(corrupt_vtab()),
        };
        if data.len() != self.sh.node_size {
            return Err(corrupt_vtab());
        }
        if i_node == 1 {
            self.i_depth = read_int16(&data);
            if self.i_depth >= RTREE_MAX_DEPTH {
                return Err(corrupt_vtab());
            }
        }
        if ncell(&data) > (self.sh.node_size - 4) / self.info.n_bytes_per_cell {
            return Err(corrupt_vtab());
        }
        self.node_reference(parent);
        self.nodes.push(Some(Node {
            i_node,
            n_ref: 1,
            parent,
            is_dirty: false,
            data,
        }));
        let i = self.nodes.len() - 1;
        self.hash.insert(i_node, i);
        Ok(i)
    }

    /// `nodeWrite`.
    fn node_write(&mut self, i: usize) -> Result<()> {
        if !self.n(i).is_dirty {
            return Ok(());
        }
        let key = match self.n(i).i_node {
            0 => None,
            k => Some(k),
        };
        let data = self.n(i).data.clone();
        let k = self.insert(self.sh.node, key, &[Value::Null, Value::Blob(data)])?;
        let n = self.nm(i);
        n.is_dirty = false;
        if n.i_node == 0 {
            n.i_node = k;
            self.hash.insert(k, i);
        }
        Ok(())
    }

    /// `nodeHashDelete`.
    fn node_hash_delete(&mut self, i: usize) {
        let k = self.n(i).i_node;
        if k != 0 && self.hash.get(&k) == Some(&i) {
            self.hash.remove(&k);
        }
    }

    /// `nodeRelease`.
    pub(super) fn node_release(&mut self, p: Option<usize>) -> Result<()> {
        let Some(i) = p else {
            return Ok(());
        };
        let Some(node) = self.nodes[i].as_mut() else {
            return Ok(());
        };
        node.n_ref -= 1;
        if node.n_ref == 0 {
            if node.i_node == 1 {
                self.i_depth = -1;
            }
            let parent = node.parent;
            if parent.is_some() {
                self.node_release(parent)?;
            }
            self.node_write(i)?;
            self.node_hash_delete(i);
            self.nodes[i] = None;
        }
        Ok(())
    }

    /// `nodeOverwriteCell`.
    fn node_overwrite_cell(&mut self, i: usize, c: &RCell, i_cell: usize) {
        let info = self.info;
        let n = self.nm(i);
        info.overwrite_cell(&mut n.data, c, i_cell);
        n.is_dirty = true;
    }

    /// `nodeDeleteCell`.
    fn node_delete_cell(&mut self, i: usize, i_cell: usize) {
        let nb = self.info.n_bytes_per_cell;
        let n = self.nm(i);
        let nc = ncell(&n.data);
        let dst = 4 + nb * i_cell;
        let len = (nc - i_cell - 1) * nb;
        n.data.copy_within(dst + nb..dst + nb + len, dst);
        write_int16(&mut n.data[2..], nc as i32 - 1);
        n.is_dirty = true;
    }

    /// `nodeInsertCell`: whether the node is full (and the cell was not
    /// inserted).
    fn node_insert_cell(&mut self, i: usize, c: &RCell) -> bool {
        let n_max = (self.sh.node_size - 4) / self.info.n_bytes_per_cell;
        let nc = self.ncell(i);
        if nc < n_max {
            self.node_overwrite_cell(i, c, nc);
            let n = self.nm(i);
            write_int16(&mut n.data[2..], nc as i32 + 1);
            n.is_dirty = true;
        }
        nc == n_max
    }

    /// `nodeZero`.
    fn node_zero(&mut self, i: usize) {
        let n = self.nm(i);
        for b in &mut n.data[2..] {
            *b = 0;
        }
        n.is_dirty = true;
    }

    /// `nodeRowidIndex`.
    fn node_rowid_index(&self, i: usize, i_rowid: i64) -> Result<usize> {
        let nc = self.ncell(i);
        (0..nc)
            .find(|&ii| self.get_rowid(i, ii) == i_rowid)
            .ok_or_else(corrupt_vtab)
    }

    /// `nodeParentIndex`.
    fn node_parent_index(&self, i: usize) -> Result<Option<usize>> {
        match self.n(i).parent {
            Some(p) => Ok(Some(self.node_rowid_index(p, self.n(i).i_node)?)),
            None => Ok(None),
        }
    }

    // -- insertion --

    /// `ChooseLeaf`.
    pub(super) fn choose_leaf(&mut self, p_cell: &RCell, i_height: i32) -> Result<usize> {
        let info = self.info;
        let mut node = self.node_acquire(1, None)?;
        let mut ii = 0;
        while ii < self.i_depth - i_height {
            let mut i_best = 0i64;
            let mut b_found = false;
            let mut f_min_growth = 0.0f64;
            let mut f_min_area = 0.0f64;
            let nc = self.ncell(node);
            for i_cell in 0..nc {
                let cell = self.get_cell(node, i_cell);
                if info.cell_contains(&cell, p_cell) {
                    let area = info.cell_area(&cell);
                    if !b_found || area < f_min_area {
                        i_best = cell.i_rowid;
                        f_min_area = area;
                        b_found = true;
                    }
                }
            }
            if !b_found {
                for i_cell in 0..nc {
                    let mut cell = self.get_cell(node, i_cell);
                    let area = info.cell_area(&cell);
                    info.cell_union(&mut cell, p_cell);
                    let growth = info.cell_area(&cell) - area;
                    if i_cell == 0
                        || growth < f_min_growth
                        || (growth == f_min_growth && area < f_min_area)
                    {
                        f_min_growth = growth;
                        f_min_area = area;
                        i_best = cell.i_rowid;
                    }
                }
            }
            let child = self.node_acquire(i_best, Some(node));
            self.node_release(Some(node))?;
            node = child?;
            ii += 1;
        }
        Ok(node)
    }

    /// `AdjustTree`.
    fn adjust_tree(&mut self, node: usize, p_cell: &RCell) -> Result<()> {
        let info = self.info;
        let mut p = node;
        let mut cnt = 0;
        while let Some(parent) = self.n(p).parent {
            cnt += 1;
            if cnt > 100 {
                return Err(corrupt_vtab());
            }
            let Some(i_cell) = self.node_parent_index(p)? else {
                return Err(corrupt_vtab());
            };
            let mut cell = self.get_cell(parent, i_cell);
            if !info.cell_contains(&cell, p_cell) {
                info.cell_union(&mut cell, p_cell);
                self.node_overwrite_cell(parent, &cell, i_cell);
            }
            p = parent;
        }
        Ok(())
    }

    /// The re-parenting of `rtreeInsertCell` / `updateMapping` for a cell
    /// that is a node (`iHeight > 0`).
    fn reparent_child(&mut self, node: usize, i_child: i64) -> Result<()> {
        if let Some(&child) = self.hash.get(&i_child) {
            let mut p = Some(node);
            while let Some(x) = p {
                if x == child {
                    return Err(corrupt_vtab());
                }
                p = self.n(x).parent;
            }
            let old = self.n(child).parent;
            self.node_release(old)?;
            self.node_reference(Some(node));
            self.nm(child).parent = Some(node);
        }
        Ok(())
    }

    /// `updateMapping`.
    fn update_mapping(&mut self, i_rowid: i64, node: usize, i_height: i32) -> Result<()> {
        if i_height > 0 {
            self.reparent_child(node, i_rowid)?;
        }
        let i_node = self.n(node).i_node;
        if i_height == 0 {
            self.rowid_write(Some(i_rowid), Some(i_node)).map(|_| ())
        } else {
            self.parent_write(i_rowid, i_node)
        }
    }

    /// `rtreeInsertCell`.
    pub(super) fn insert_cell(&mut self, node: usize, p_cell: &RCell, i_height: i32) -> Result<()> {
        if i_height > 0 {
            self.reparent_child(node, p_cell.i_rowid)?;
        }
        if self.node_insert_cell(node, p_cell) {
            self.split_node(node, p_cell, i_height)
        } else {
            self.adjust_tree(node, p_cell)?;
            let i_node = self.n(node).i_node;
            if i_height == 0 {
                self.rowid_write(Some(p_cell.i_rowid), Some(i_node))
                    .map(|_| ())
            } else {
                self.parent_write(p_cell.i_rowid, i_node)
            }
        }
    }

    /// `SortByDimension` (a merge sort of cell indexes).
    fn sort_by_dimension(&self, a_idx: &mut [usize], i_dim: usize, a_cell: &[RCell]) {
        let n_idx = a_idx.len();
        if n_idx <= 1 {
            return;
        }
        let n_left = n_idx / 2;
        let n_right = n_idx - n_left;
        self.sort_by_dimension(&mut a_idx[..n_left], i_dim, a_cell);
        self.sort_by_dimension(&mut a_idx[n_left..], i_dim, a_cell);
        let a_left: Vec<usize> = a_idx[..n_left].to_vec();
        let a_right: Vec<usize> = a_idx[n_left..].to_vec();
        let (mut i_left, mut i_right) = (0, 0);
        let dc = |c: usize, k: usize| self.info.dcoord(a_cell[c].a_coord[k]);
        while i_left < n_left || i_right < n_right {
            let take_left = if i_left == n_left {
                false
            } else if i_right == n_right {
                true
            } else {
                let xleft1 = dc(a_left[i_left], i_dim * 2);
                let xleft2 = dc(a_left[i_left], i_dim * 2 + 1);
                let xright1 = dc(a_right[i_right], i_dim * 2);
                let xright2 = dc(a_right[i_right], i_dim * 2 + 1);
                xleft1 < xright1 || (xleft1 == xright1 && xleft2 < xright2)
            };
            if take_left {
                a_idx[i_left + i_right] = a_left[i_left];
                i_left += 1;
            } else {
                a_idx[i_left + i_right] = a_right[i_right];
                i_right += 1;
            }
        }
    }

    /// `splitNodeStartree`: the bounding boxes of the two halves.
    fn split_node_startree(
        &mut self,
        a_cell: &[RCell],
        left: usize,
        right: usize,
    ) -> (RCell, RCell) {
        let info = self.info;
        let n_cell = a_cell.len();
        let min_cells = self.min_cells();
        let mut aa_sorted: Vec<Vec<usize>> = Vec::with_capacity(info.n_dim);
        for ii in 0..info.n_dim {
            let mut v: Vec<usize> = (0..n_cell).collect();
            self.sort_by_dimension(&mut v, ii, a_cell);
            aa_sorted.push(v);
        }
        let mut i_best_dim = 0;
        let mut i_best_split = 0;
        let mut f_best_margin = 0.0f64;
        for ii in 0..info.n_dim {
            let mut margin = 0.0f64;
            let mut f_best_overlap = 0.0f64;
            let mut f_best_area = 0.0f64;
            let mut i_best_left = 0;
            let mut n_left = min_cells;
            while n_left <= n_cell - min_cells {
                let mut l = a_cell[aa_sorted[ii][0]];
                let mut r = a_cell[aa_sorted[ii][n_cell - 1]];
                for kk in 1..n_cell - 1 {
                    if kk < n_left {
                        info.cell_union(&mut l, &a_cell[aa_sorted[ii][kk]]);
                    } else {
                        info.cell_union(&mut r, &a_cell[aa_sorted[ii][kk]]);
                    }
                }
                margin += info.cell_margin(&l);
                margin += info.cell_margin(&r);
                let overlap = info.cell_overlap(&l, &r);
                let area = info.cell_area(&l) + info.cell_area(&r);
                if n_left == min_cells
                    || overlap < f_best_overlap
                    || (overlap == f_best_overlap && area < f_best_area)
                {
                    i_best_left = n_left;
                    f_best_overlap = overlap;
                    f_best_area = area;
                }
                n_left += 1;
            }
            if ii == 0 || margin < f_best_margin {
                i_best_dim = ii;
                f_best_margin = margin;
                i_best_split = i_best_left;
            }
        }
        let mut bbox_left = a_cell[aa_sorted[i_best_dim][0]];
        let mut bbox_right = a_cell[aa_sorted[i_best_dim][i_best_split]];
        for ii in 0..n_cell {
            let c = a_cell[aa_sorted[i_best_dim][ii]];
            if ii < i_best_split {
                self.node_insert_cell(left, &c);
                info.cell_union(&mut bbox_left, &c);
            } else {
                self.node_insert_cell(right, &c);
                info.cell_union(&mut bbox_right, &c);
            }
        }
        (bbox_left, bbox_right)
    }

    /// `SplitNode`.
    fn split_node(&mut self, node: usize, p_cell: &RCell, i_height: i32) -> Result<()> {
        let nc = self.ncell(node);
        let mut a_cell: Vec<RCell> = (0..nc).map(|i| self.get_cell(node, i)).collect();
        self.node_zero(node);
        a_cell.push(*p_cell);
        let is_root = self.n(node).i_node == 1;
        let (left, right);
        if is_root {
            right = self.node_new(Some(node));
            left = self.node_new(Some(node));
            self.i_depth += 1;
            let d = self.i_depth;
            let n = self.nm(node);
            n.is_dirty = true;
            write_int16(&mut n.data, d);
        } else {
            left = node;
            let lp = self.n(left).parent;
            right = self.node_new(lp);
            self.nm(left).n_ref += 1;
        }
        let r = self.split_node_body(node, left, right, &a_cell, p_cell, i_height, is_root);
        let r2 = self.node_release(Some(right));
        let r3 = self.node_release(Some(left));
        r?;
        r2?;
        r3
    }

    #[allow(clippy::too_many_arguments)]
    fn split_node_body(
        &mut self,
        node: usize,
        left: usize,
        right: usize,
        a_cell: &[RCell],
        p_cell: &RCell,
        i_height: i32,
        is_root: bool,
    ) -> Result<()> {
        for x in [left, right] {
            self.nm(x).data.fill(0);
        }
        let (mut leftbbox, mut rightbbox) = self.split_node_startree(a_cell, left, right);
        self.node_write(right)?;
        if self.n(left).i_node == 0 {
            self.node_write(left)?;
        }
        rightbbox.i_rowid = self.n(right).i_node;
        leftbbox.i_rowid = self.n(left).i_node;
        if is_root {
            let lp = self.n(left).parent.ok_or_else(corrupt_vtab)?;
            self.insert_cell(lp, &leftbbox, i_height + 1)?;
        } else {
            let parent = self.n(left).parent.ok_or_else(corrupt_vtab)?;
            let i_cell = self.node_parent_index(left)?.ok_or_else(corrupt_vtab)?;
            self.node_overwrite_cell(parent, &leftbbox, i_cell);
            self.adjust_tree(parent, &leftbbox)?;
        }
        let rp = self.n(right).parent.ok_or_else(corrupt_vtab)?;
        self.insert_cell(rp, &rightbbox, i_height + 1)?;
        let mut new_cell_is_right = false;
        let mut i = 0;
        while i < self.ncell(right) {
            let i_rowid = self.get_rowid(right, i);
            self.update_mapping(i_rowid, right, i_height)?;
            if i_rowid == p_cell.i_rowid {
                new_cell_is_right = true;
            }
            i += 1;
        }
        let _ = node;
        if is_root {
            let mut i = 0;
            while i < self.ncell(left) {
                let i_rowid = self.get_rowid(left, i);
                self.update_mapping(i_rowid, left, i_height)?;
                i += 1;
            }
        } else if !new_cell_is_right {
            self.update_mapping(p_cell.i_rowid, left, i_height)?;
        }
        Ok(())
    }

    // -- deletion --

    /// `fixLeafParent`.
    fn fix_leaf_parent(&mut self, leaf: usize) -> Result<()> {
        let mut child = leaf;
        while self.n(child).i_node != 1 && self.n(child).parent.is_none() {
            if let Some(i_node) = self.read_parent(self.n(child).i_node)? {
                let mut n = 0;
                let mut test = Some(leaf);
                while let Some(t) = test {
                    if self.n(t).i_node == i_node {
                        break;
                    }
                    n += 1;
                    test = self.n(t).parent;
                }
                if test.is_none() && n <= self.i_depth {
                    let p = self.node_acquire(i_node, None)?;
                    self.nm(child).parent = Some(p);
                }
            }
            match self.n(child).parent {
                Some(p) => child = p,
                None => return Err(corrupt_vtab()),
            }
        }
        Ok(())
    }

    /// `removeNode`.
    fn remove_node(&mut self, node: usize, i_height: i32) -> Result<()> {
        let i_cell = self.node_parent_index(node)?;
        let parent = self.n(node).parent;
        self.nm(node).parent = None;
        let rc = match (parent, i_cell) {
            (Some(p), Some(c)) => self.delete_cell(p, c, i_height + 1),
            _ => Err(corrupt_vtab()),
        };
        let rc2 = self.node_release(parent);
        rc?;
        rc2?;
        let i_node = self.n(node).i_node;
        self.delete(self.sh.node, i_node)?;
        self.delete(self.sh.parent, i_node)?;
        self.node_hash_delete(node);
        let n = self.nm(node);
        n.i_node = i64::from(i_height);
        n.n_ref += 1;
        self.deleted.push(node);
        Ok(())
    }

    /// `fixBoundingBox`.
    fn fix_bounding_box(&mut self, node: usize) -> Result<()> {
        let info = self.info;
        let Some(parent) = self.n(node).parent else {
            return Ok(());
        };
        let nc = self.ncell(node);
        let mut bx = self.get_cell(node, 0);
        for ii in 1..nc {
            let c = self.get_cell(node, ii);
            info.cell_union(&mut bx, &c);
        }
        bx.i_rowid = self.n(node).i_node;
        let ii = self.node_parent_index(node)?.ok_or_else(corrupt_vtab)?;
        self.node_overwrite_cell(parent, &bx, ii);
        self.fix_bounding_box(parent)
    }

    /// `deleteCell`.
    fn delete_cell(&mut self, node: usize, i_cell: usize, i_height: i32) -> Result<()> {
        self.fix_leaf_parent(node)?;
        self.node_delete_cell(node, i_cell);
        if self.n(node).parent.is_some() {
            if self.ncell(node) < self.min_cells() {
                self.remove_node(node, i_height)
            } else {
                self.fix_bounding_box(node)
            }
        } else {
            Ok(())
        }
    }

    /// `reinsertNodeContent`.
    fn reinsert_node_content(&mut self, node: usize) -> Result<()> {
        let nc = self.ncell(node);
        let h = self.n(node).i_node as i32;
        for ii in 0..nc {
            let cell = self.get_cell(node, ii);
            let ins = self.choose_leaf(&cell, h)?;
            let rc = self.insert_cell(ins, &cell, h);
            let rc2 = self.node_release(Some(ins));
            rc?;
            rc2?;
        }
        Ok(())
    }

    /// `findLeafNode`.
    fn find_leaf_node(&mut self, i_rowid: i64) -> Result<Option<usize>> {
        match self.read_rowid(i_rowid)? {
            Some(i_node) => Ok(Some(self.node_acquire(i_node, None)?)),
            None => Ok(None),
        }
    }

    /// `rtreeDeleteRowid`.
    pub(super) fn delete_rowid(&mut self, i_delete: i64) -> Result<()> {
        let root = self.node_acquire(1, None)?;
        let r = self.delete_rowid_body(root, i_delete);
        // Free the removed nodes (pDeleted) whatever happened.
        if r.is_err() {
            for d in core::mem::take(&mut self.deleted) {
                self.nodes[d] = None;
            }
        }
        let r2 = self.node_release(Some(root));
        r?;
        r2
    }

    fn delete_rowid_body(&mut self, root: usize, i_delete: i64) -> Result<()> {
        if let Some(leaf) = self.find_leaf_node(i_delete)? {
            let rc = self
                .node_rowid_index(leaf, i_delete)
                .and_then(|i_cell| self.delete_cell(leaf, i_cell, 0));
            let rc2 = self.node_release(Some(leaf));
            rc?;
            rc2?;
        }
        self.delete(self.sh.rowid, i_delete)?;
        if self.i_depth > 0 && self.ncell(root) == 1 {
            let i_child = self.get_rowid(root, 0);
            let child = self.node_acquire(i_child, Some(root))?;
            let d = self.i_depth - 1;
            let rc = self.remove_node(child, d);
            let rc2 = self.node_release(Some(child));
            rc?;
            rc2?;
            self.i_depth -= 1;
            let depth = self.i_depth;
            let n = self.nm(root);
            write_int16(&mut n.data, depth);
            n.is_dirty = true;
        }
        while let Some(&leaf) = self.deleted.last() {
            let k = self.deleted.len() - 1;
            self.reinsert_node_content(leaf)?;
            self.deleted.truncate(k);
            self.nodes[leaf] = None;
        }
        Ok(())
    }
}

impl Rtree {
    fn shadow(&self, src: &dyn PageSource) -> Result<Shadow> {
        shadow_of(&self.info, &self.cache, src)
    }

    /// Run the body `f` of an `xUpdate` (`rtreeUpdate`, `geopolyUpdate`)
    /// over the node cache of the table's shadow tables; the rowid of the
    /// last shadow-table INSERT becomes `db->lastRowid`.
    pub(super) fn with_tree<R>(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        f: impl FnOnce(&mut Tree<'_>) -> Result<R>,
    ) -> Result<R> {
        let src = ctx.src(self.info.i_db).ok_or_else(corrupt_vtab)?;
        let shadow = self.shadow(src)?;
        let wp = ctx.writer(self.info.i_db)?;
        let mut t = Tree {
            info: &self.info,
            sh: shadow,
            wp,
            nodes: Vec::new(),
            hash: BTreeMap::new(),
            deleted: Vec::new(),
            i_depth: -1,
            last_rowid: None,
            n_changes: 0,
        };
        let r = f(&mut t);
        let last = t.last_rowid;
        self.shadow_changes.set(t.n_changes);
        drop(t);
        if let Some(l) = last {
            ctx.env.last_insert_rowid.set(l);
        }
        r
    }

    /// A cursor of the table (`rtreeOpen`), as its concrete type.
    pub(super) fn cursor(&self) -> RtreeCursor {
        RtreeCursor {
            info: self.info.clone(),
            cache: self.cache.clone(),
            ..RtreeCursor::default()
        }
    }

    /// `rtreeConstraintError`.
    pub(super) fn constraint_error(&self, i_col: usize) -> Error {
        let name = |i: usize| self.info.col_names.get(i).cloned().unwrap_or_default();
        if i_col == 0 {
            Error::Constraint(alloc::format!(
                "UNIQUE constraint failed: {}.{}",
                self.info.z_name,
                name(0)
            ))
        } else {
            Error::Constraint(alloc::format!(
                "rtree constraint failed: {}.({}<={})",
                self.info.z_name,
                name(i_col),
                name(i_col + 1)
            ))
        }
    }

    /// The body of `rtreeUpdate` on the tree `t`.
    fn update_tree(&self, t: &mut Tree<'_>, on_conflict: u8, a_data: &mut [Mem]) -> Result<i64> {
        let info = &*self.info;
        let n_data = a_data.len();
        let mut cell = RCell::default();
        let mut b_have_rowid = false;
        if n_data > 1 {
            let nn = (n_data.saturating_sub(4)).min(info.n_dim2);
            let mut ii = 0;
            while ii < nn {
                if info.e_int {
                    let lo = rtree_value_int32(&a_data[ii + 3]);
                    let hi = rtree_value_int32(&a_data[ii + 4]);
                    cell.a_coord[ii] = lo as u32;
                    cell.a_coord[ii + 1] = hi as u32;
                    if lo > hi {
                        return Err(self.constraint_error(ii + 1));
                    }
                } else {
                    let lo = rtree_value_down(&a_data[ii + 3]);
                    let hi = rtree_value_up(&a_data[ii + 4]);
                    cell.a_coord[ii] = lo.to_bits();
                    cell.a_coord[ii + 1] = hi.to_bits();
                    if lo > hi {
                        return Err(self.constraint_error(ii + 1));
                    }
                }
                ii += 2;
            }
            let mut i_new = 2;
            if value_nochange(&a_data[2])
                || (a_data[0].value_type() == SQLITE_NULL && a_data[2].value_type() == SQLITE_NULL)
            {
                i_new = 1;
            }
            if a_data[i_new].value_type() != SQLITE_NULL {
                cell.i_rowid = a_data[i_new].int_value();
                if (a_data[0].value_type() == SQLITE_NULL || a_data[0].int_value() != cell.i_rowid)
                    && t.read_rowid(cell.i_rowid)?.is_some()
                {
                    if on_conflict == OE_REPLACE {
                        t.delete_rowid(cell.i_rowid)?;
                    } else {
                        return Err(self.constraint_error(0));
                    }
                }
                b_have_rowid = true;
            }
        }
        if a_data[0].value_type() != SQLITE_NULL {
            t.delete_rowid(a_data[0].int_value())?;
        }
        if n_data > 1 {
            if !b_have_rowid {
                cell.i_rowid = t.rowid_write(None, None)?;
            }
            let leaf = t.choose_leaf(&cell, 0)?;
            let rc = t.insert_cell(leaf, &cell, 0);
            let rc2 = t.node_release(Some(leaf));
            rc?;
            rc2?;
            if info.n_aux > 0 {
                // UPDATE %_rowid SET a0=?2,… WHERE rowid=?1
                if let Some(mut cols) = sh::read_row(&*t.wp, t.sh.rowid, cell.i_rowid)? {
                    cols.resize(2 + info.n_aux, Value::Null);
                    for jj in 0..info.n_aux {
                        cols[2 + jj] = a_data
                            .get(info.n_dim2 + 3 + jj)
                            .map_or(Value::Null, Mem::to_value);
                    }
                    sh::write_row(t.wp, t.sh.rowid, cell.i_rowid, &cols)?;
                    t.n_changes += 1;
                }
            }
        }
        Ok(cell.i_rowid)
    }
}

impl VtabModule for Rtree {
    /// `rtreeBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let n = info.a_constraint.len();
        let b_match = info
            .a_constraint
            .iter()
            .any(|c| c.op == SQLITE_INDEX_CONSTRAINT_MATCH);
        let mut z_idx_str: Vec<u8> = Vec::new();
        let mut ii = 0;
        while ii < n && z_idx_str.len() < RTREE_MAX_DIMENSIONS * 8 {
            let p = info.a_constraint[ii];
            if !b_match && p.usable && p.i_column <= 0 && p.op == SQLITE_INDEX_CONSTRAINT_EQ {
                for u in &mut info.a_constraint_usage[..ii] {
                    u.argv_index = 0;
                    u.omit = false;
                }
                info.idx_num = 1;
                info.a_constraint_usage[ii].argv_index = 1;
                info.a_constraint_usage[ii].omit = true;
                info.estimated_cost = 30.0;
                info.estimated_rows = 1;
                info.idx_flags = SQLITE_INDEX_SCAN_UNIQUE;
                return Ok(BEST_INDEX_OK);
            }
            if p.usable
                && ((p.i_column > 0 && p.i_column as usize <= self.info.n_dim2)
                    || p.op == SQLITE_INDEX_CONSTRAINT_MATCH)
            {
                let (op, do_omit) = match p.op {
                    SQLITE_INDEX_CONSTRAINT_EQ => (RTREE_EQ, false),
                    SQLITE_INDEX_CONSTRAINT_GT => (RTREE_GT, false),
                    SQLITE_INDEX_CONSTRAINT_LE => (RTREE_LE, false),
                    SQLITE_INDEX_CONSTRAINT_LT => (RTREE_LT, false),
                    SQLITE_INDEX_CONSTRAINT_GE => (RTREE_GE, false),
                    SQLITE_INDEX_CONSTRAINT_MATCH => (RTREE_MATCH, true),
                    _ => (0, true),
                };
                if op != 0 {
                    z_idx_str.push(op);
                    z_idx_str.push((p.i_column - 1 + i32::from(b'0')) as u8);
                    info.a_constraint_usage[ii].argv_index = (z_idx_str.len() / 2) as i32;
                    info.a_constraint_usage[ii].omit = do_omit;
                }
            }
            ii += 1;
        }
        info.idx_num = 2;
        if !z_idx_str.is_empty() {
            info.idx_str = Some(z_idx_str.iter().map(|&b| char::from(b)).collect());
        }
        let n_row = self.n_row_est >> (z_idx_str.len() / 2);
        info.estimated_cost = 6.0 * n_row as f64;
        info.estimated_rows = n_row;
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(self.cursor()))
    }

    /// The `xCreate` half of `rtreeInit`: `getNodeSize` and the shadow
    /// tables of `rtreeSqlInit`.
    fn create(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let info = &*self.info;
        let wp = ctx.writer(info.i_db)?;
        let page_size = wp.header().page_size as usize;
        let mut node_size = page_size - 64;
        if 4 + info.n_bytes_per_cell * RTREE_MAXCELLS < node_size {
            node_size = 4 + info.n_bytes_per_cell * RTREE_MAXCELLS;
        }
        let w = quote_w(&info.z_name);
        let mut z_rowid =
            alloc::format!("CREATE TABLE \"{w}_rowid\"(rowid INTEGER PRIMARY KEY,nodeno");
        for ii in 0..info.n_aux {
            z_rowid.push_str(&alloc::format!(",a{ii}"));
        }
        z_rowid.push(')');
        let p = &info.z_name;
        sh::create_table(wp, &alloc::format!("{p}_rowid"), &z_rowid)?;
        let node = sh::create_table(
            wp,
            &alloc::format!("{p}_node"),
            &alloc::format!("CREATE TABLE \"{w}_node\"(nodeno INTEGER PRIMARY KEY,data)"),
        )?;
        sh::create_table(
            wp,
            &alloc::format!("{p}_parent"),
            &alloc::format!("CREATE TABLE \"{w}_parent\"(nodeno INTEGER PRIMARY KEY,parentnode)"),
        )?;
        sh::write_row(wp, node, 1, &[Value::Null, Value::Blob(vec![0; node_size])])?;
        self.shadow_changes.set(1);
        ctx.env.last_insert_rowid.set(1);
        Ok(())
    }

    /// `rtreeDestroy`.
    fn destroy(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        let p = &self.info.z_name;
        let wp = ctx.writer(self.info.i_db)?;
        for s in ["_node", "_rowid", "_parent"] {
            sh::drop_table(wp, &alloc::format!("{p}{s}"))?;
        }
        Ok(())
    }

    fn has_update(&self) -> bool {
        true
    }

    /// `rtreeUpdate`.
    fn update(&self, ctx: &mut VtabCtx<'_, '_>, argv: &mut [Mem]) -> Result<i64> {
        let on_conflict = ctx.on_conflict;
        self.with_tree(ctx, |t| self.update_tree(t, on_conflict, argv))
    }

    fn take_shadow_changes(&self) -> i64 {
        self.shadow_changes.replace(0)
    }

    /// `rtreeQueryStat1`: with a `sqlite_stat1` table, the row estimate is
    /// the leading integer of the `stat` of the first row for
    /// `<name>_rowid` (`sqlite3_column_int64`), at least
    /// `RTREE_MIN_ROWEST`, and `RTREE_MIN_ROWEST` without such a row.
    fn with_stat1(&self, rows: &[crate::vm::schema::Stat1Row]) -> Option<Box<dyn VtabModule>> {
        let z_rowid = alloc::format!("{}_rowid", self.info.z_name);
        let n_row = rows
            .iter()
            .find(|(tbl, _, _)| tbl.as_deref() == Some(z_rowid.as_str()))
            .map_or(RTREE_MIN_ROWEST, |(_, _, stat)| {
                let z = stat.as_deref().unwrap_or("").trim_start();
                let lead: &str = &z[..z.bytes().take_while(u8::is_ascii_digit).count()];
                lead.parse::<i64>().unwrap_or(0)
            });
        Some(Box::new(Rtree {
            info: self.info.clone(),
            n_row_est: n_row.max(RTREE_MIN_ROWEST),
            cache: self.cache.clone(),
            shadow_changes: StdCell::new(0),
        }))
    }

    fn has_rename(&self) -> bool {
        true
    }

    /// `rtreeRename`.
    fn rename(&self, ctx: &mut VtabCtx<'_, '_>, z_new: &str) -> Result<()> {
        let p = &self.info.z_name;
        let wp = ctx.writer(self.info.i_db)?;
        for s in ["_node", "_parent", "_rowid"] {
            sh::rename_table(wp, &alloc::format!("{p}{s}"), &alloc::format!("{z_new}{s}"))?;
        }
        Ok(())
    }

    fn has_integrity(&self) -> bool {
        true
    }

    /// `rtreeIntegrity`.
    fn integrity(
        &self,
        ctx: &mut VtabCtx<'_, '_>,
        _z_schema: &str,
        _z_tab: &str,
        _is_quick: bool,
    ) -> Result<Option<String>> {
        let z_db = String::from(ctx.db_name(self.info.i_db));
        let Some(src) = ctx.src(self.info.i_db) else {
            return Ok(None);
        };
        let mut check = RtreeCheck {
            info: &self.info,
            src,
            rows: sh::master_rows(src)?,
            n_leaf: 0,
            n_non_leaf: 0,
            report: Vec::new(),
            n_err: 0,
        };
        check.check_table()?;
        if check.report.is_empty() {
            return Ok(None);
        }
        Ok(Some(alloc::format!(
            "In RTree {}.{}:\n{}",
            z_db,
            self.info.z_name,
            check.report.join("\n")
        )))
    }
}

// ---------------------------------------------------------------------
// The cursor
// ---------------------------------------------------------------------

/// `RtreeSearchPoint`.
#[derive(Debug, Clone, Copy, Default)]
struct SearchPoint {
    r_score: f64,
    id: i64,
    i_level: u8,
    e_within: u8,
    i_cell: u8,
}

/// A search point of the cursor: `sPoint` or `aPoint[i]`.
#[derive(Debug, Clone, Copy)]
enum Pt {
    S,
    H(usize),
}

/// `RtreeConstraint`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Constraint {
    pub(super) op: u8,
    pub(super) i_coord: i32,
    pub(super) r_value: f64,
}

/// `rtreeSearchPointCompare`.
fn sp_compare(a: &SearchPoint, b: &SearchPoint) -> i32 {
    if a.r_score < b.r_score {
        return -1;
    }
    if a.r_score > b.r_score {
        return 1;
    }
    if a.i_level < b.i_level {
        return -1;
    }
    if a.i_level > b.i_level {
        return 1;
    }
    0
}

/// `RtreeCursor`.
#[derive(Default)]
pub(super) struct RtreeCursor {
    pub(super) info: Rc<RtreeInfo>,
    pub(super) cache: Rc<StdCell<Option<Shadow>>>,
    pub(super) sh: Option<Shadow>,
    pub(super) at_eof: bool,
    b_point: bool,
    s_point: SearchPoint,
    a_point: Vec<SearchPoint>,
    pub(super) constraints: Vec<Constraint>,
    /// The nodes read by this scan.
    nodes: BTreeMap<i64, Rc<Vec<u8>>>,
}

impl Default for RtreeInfo {
    fn default() -> Self {
        RtreeInfo {
            z_name: String::new(),
            i_db: 0,
            e_int: false,
            n_dim: 1,
            n_dim2: 2,
            n_aux: 0,
            n_bytes_per_cell: 16,
            col_names: Vec::new(),
        }
    }
}

/// `rtreeNonleafConstraint`.
fn nonleaf_constraint(p: &Constraint, info: &RtreeInfo, cell: &[u8], pe_within: &mut u8) {
    let base = 8 + 4 * (p.i_coord & 0xfe) as usize;
    let at = |o: usize| info.dcoord(read_coord(&cell[o..]));
    match p.op {
        RTREE_TRUE => return,
        RTREE_FALSE => {}
        RTREE_EQ => {
            if p.r_value >= at(base) && p.r_value <= at(base + 4) {
                return;
            }
        }
        RTREE_LE | RTREE_LT => {
            if p.r_value >= at(base) {
                return;
            }
        }
        _ => {
            if p.r_value <= at(base + 4) {
                return;
            }
        }
    }
    *pe_within = NOT_WITHIN;
}

/// `rtreeLeafConstraint`.
fn leaf_constraint(p: &Constraint, info: &RtreeInfo, cell: &[u8], pe_within: &mut u8) {
    let x_n = info.dcoord(read_coord(&cell[8 + p.i_coord as usize * 4..]));
    let ok = match p.op {
        RTREE_TRUE => true,
        RTREE_FALSE => false,
        RTREE_LE => x_n <= p.r_value,
        RTREE_LT => x_n < p.r_value,
        RTREE_GE => x_n >= p.r_value,
        RTREE_GT => x_n > p.r_value,
        _ => x_n == p.r_value,
    };
    if !ok {
        *pe_within = NOT_WITHIN;
    }
}

/// Read node `i_node` of the tree.
fn read_node(info: &RtreeInfo, s: &Shadow, src: &dyn PageSource, i_node: i64) -> Result<Vec<u8>> {
    if i_node <= 0 {
        return Err(corrupt_vtab());
    }
    let data = match sh::read_row(src, s.node, i_node)? {
        Some(mut c) if c.len() > 1 => match c.swap_remove(1) {
            Value::Blob(b) => b,
            Value::Text(t) => t.into_bytes(),
            _ => return Err(corrupt_vtab()),
        },
        _ => return Err(corrupt_vtab()),
    };
    if data.len() != s.node_size
        || (i_node == 1 && read_int16(&data) >= RTREE_MAX_DEPTH)
        || ncell(&data) > (s.node_size - 4) / info.n_bytes_per_cell
    {
        return Err(corrupt_vtab());
    }
    Ok(data)
}

impl RtreeCursor {
    fn pt(&mut self, p: Pt) -> &mut SearchPoint {
        match p {
            Pt::S => &mut self.s_point,
            Pt::H(i) => &mut self.a_point[i],
        }
    }
    /// `rtreeSearchPointFirst`.
    fn first(&self) -> Option<Pt> {
        if self.b_point {
            Some(Pt::S)
        } else if !self.a_point.is_empty() {
            Some(Pt::H(0))
        } else {
            None
        }
    }
    pub(super) fn node(&mut self, src: &dyn PageSource, id: i64) -> Result<Rc<Vec<u8>>> {
        if let Some(n) = self.nodes.get(&id) {
            return Ok(n.clone());
        }
        let s = self.sh.ok_or_else(corrupt_vtab)?;
        let n = Rc::new(read_node(&self.info, &s, src, id)?);
        self.nodes.insert(id, n.clone());
        Ok(n)
    }
    /// `rtreeEnqueue`.
    fn enqueue(&mut self, r_score: f64, i_level: u8) -> usize {
        let mut i = self.a_point.len();
        self.a_point.push(SearchPoint {
            r_score,
            i_level,
            ..SearchPoint::default()
        });
        while i > 0 {
            let j = (i - 1) / 2;
            if sp_compare(&self.a_point[i], &self.a_point[j]) >= 0 {
                break;
            }
            self.a_point.swap(i, j);
            i = j;
        }
        i
    }
    /// `rtreeSearchPointNew`.
    fn search_point_new(&mut self, r_score: f64, i_level: u8) -> Pt {
        let first = self.first().map(|p| *self.pt(p));
        let front = match first {
            None => true,
            Some(f) => f.r_score > r_score || (f.r_score == r_score && f.i_level > i_level),
        };
        if front {
            if self.b_point {
                let ii = self.enqueue(r_score, i_level);
                self.a_point[ii] = self.s_point;
            }
            self.s_point.r_score = r_score;
            self.s_point.i_level = i_level;
            self.b_point = true;
            Pt::S
        } else {
            Pt::H(self.enqueue(r_score, i_level))
        }
    }
    /// `rtreeSearchPointPop`.
    fn pop(&mut self) {
        if self.b_point {
            self.b_point = false;
        } else if let Some(last) = self.a_point.pop() {
            let n = self.a_point.len();
            if n == 0 {
                return;
            }
            self.a_point[0] = last;
            let mut i = 0;
            loop {
                let j = i * 2 + 1;
                if j >= n {
                    break;
                }
                let k = j + 1;
                if k < n && sp_compare(&self.a_point[k], &self.a_point[j]) < 0 {
                    if sp_compare(&self.a_point[k], &self.a_point[i]) < 0 {
                        self.a_point.swap(i, k);
                        i = k;
                    } else {
                        break;
                    }
                } else if sp_compare(&self.a_point[j], &self.a_point[i]) < 0 {
                    self.a_point.swap(i, j);
                    i = j;
                } else {
                    break;
                }
            }
        }
    }
    /// `rtreeStepToLeaf`.
    fn step_to_leaf(&mut self, src: &dyn PageSource) -> Result<()> {
        let info = self.info.clone();
        let nb = info.n_bytes_per_cell;
        while let Some(mut p) = self.first() {
            if self.pt(p).i_level == 0 {
                break;
            }
            let id = self.pt(p).id;
            let node = self.node(src, id)?;
            let n_cell = ncell(&node);
            if n_cell > RTREE_MAXCELLS {
                return Err(corrupt_vtab());
            }
            while (self.pt(p).i_cell as usize) < n_cell {
                let off = 4 + nb * self.pt(p).i_cell as usize;
                let cell = &node[off..];
                let level = self.pt(p).i_level;
                let mut e_within = FULLY_WITHIN;
                for c in &self.constraints {
                    if c.op >= RTREE_MATCH {
                        return Err(err("SQL logic error"));
                    } else if level == 1 {
                        leaf_constraint(c, &info, cell, &mut e_within);
                    } else {
                        nonleaf_constraint(c, &info, cell, &mut e_within);
                    }
                    if e_within == NOT_WITHIN {
                        break;
                    }
                }
                if e_within == NOT_WITHIN {
                    self.pt(p).i_cell += 1;
                    continue;
                }
                self.pt(p).i_cell += 1;
                let x_level = level - 1;
                let (x_id, x_cell) = if x_level > 0 {
                    let x_id = read_int64(cell);
                    if self.a_point.iter().any(|a| a.id == x_id) {
                        return Err(corrupt_vtab());
                    }
                    (x_id, 0u8)
                } else {
                    (self.pt(p).id, self.pt(p).i_cell - 1)
                };
                if self.pt(p).i_cell as usize >= n_cell {
                    self.pop();
                }
                let np = self.search_point_new(0.0, x_level);
                let sp = self.pt(np);
                sp.e_within = e_within;
                sp.id = x_id;
                sp.i_cell = x_cell;
                p = np;
                break;
            }
            if self.pt(p).i_cell as usize >= n_cell {
                self.pop();
            }
        }
        self.at_eof = self.first().is_none();
        Ok(())
    }
    /// `resetCursor`.
    pub(super) fn reset(&mut self) {
        self.at_eof = false;
        self.b_point = false;
        self.s_point = SearchPoint::default();
        self.a_point.clear();
        self.constraints.clear();
        self.nodes.clear();
    }
    /// The `idxNum==1` case of `rtreeFilter` (and `geopolyFilter`): the
    /// lookup of the rowid `argv[0]` (`rtreeRowidEqValue` + `findLeafNode`).
    pub(super) fn filter_rowid(
        &mut self,
        src: &dyn PageSource,
        s: Shadow,
        argv: &mut [Mem],
    ) -> Result<()> {
        let info = self.info.clone();
        let mut leaf = None;
        if let Some(a) = argv.first_mut() {
            let e_type = numeric_type(a);
            let i_rowid = a.int_value();
            let eq = e_type == SQLITE_INTEGER
                || (e_type == SQLITE_FLOAT && int_float_compare(i_rowid, a.real_value()) == 0);
            if eq && let Some(cols) = sh::read_row(src, s.rowid, i_rowid)? {
                let i_node = match cols.get(1) {
                    Some(Value::Integer(i)) => *i,
                    _ => 0,
                };
                let node = self.node(src, i_node)?;
                leaf = Some((i_node, node, i_rowid));
            }
        }
        if let Some((i_node, node, i_rowid)) = leaf {
            let p = self.search_point_new(0.0, 0);
            let i_cell = (0..ncell(&node))
                .find(|&ii| info.get_rowid(&node, ii) == i_rowid)
                .ok_or_else(corrupt_vtab)?;
            let sp = self.pt(p);
            sp.id = i_node;
            sp.e_within = PARTLY_WITHIN;
            sp.i_cell = i_cell as u8;
        } else {
            self.at_eof = true;
        }
        Ok(())
    }
    /// The end of `rtreeFilter` / `geopolyFilter`: push the root
    /// (`rtreeSearchPointNew` at level `iDepth+1`) and step to the first
    /// leaf cell that satisfies the constraints.
    pub(super) fn start_scan(&mut self, src: &dyn PageSource, i_depth: i32) -> Result<()> {
        let p = self.search_point_new(0.0, (i_depth + 1) as u8);
        let sp = self.pt(p);
        sp.id = 1;
        sp.i_cell = 0;
        sp.e_within = PARTLY_WITHIN;
        self.step_to_leaf(src)
    }
    /// The node and cell of the current row.
    pub(super) fn current(&mut self, src: &dyn PageSource) -> Result<Option<(Rc<Vec<u8>>, usize)>> {
        let Some(p) = self.first() else {
            return Ok(None);
        };
        let sp = *self.pt(p);
        let node = self.node(src, sp.id)?;
        if sp.i_cell as usize >= ncell(&node) {
            return Err(Error::Abort(String::from("query aborted")));
        }
        Ok(Some((node, sp.i_cell as usize)))
    }
}

impl VtabCursor for RtreeCursor {
    /// `rtreeFilter`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        self.reset();
        let info = self.info.clone();
        let Some(src) = ctx.src(info.i_db) else {
            self.at_eof = true;
            return Ok(());
        };
        let s = shadow_of(&info, &self.cache, src)?;
        self.sh = Some(s);
        if idx_num == 1 {
            return self.filter_rowid(src, s, argv);
        }
        let root = self.node(src, 1)?;
        let i_depth = read_int16(&root);
        if !argv.is_empty() {
            let z: Vec<u8> = idx_str
                .unwrap_or("")
                .chars()
                .map(|c| c as u32 as u8)
                .collect();
            for (ii, a) in argv.iter_mut().enumerate() {
                let mut p = Constraint {
                    op: z.get(ii * 2).copied().unwrap_or(0),
                    i_coord: i32::from(z.get(ii * 2 + 1).copied().unwrap_or(b'0'))
                        - i32::from(b'0'),
                    r_value: 0.0,
                };
                let e_type = numeric_type(a);
                if p.op >= RTREE_MATCH {
                    // deserializeGeometry: no geometry callback produced
                    // the value.
                    return Err(err("SQL logic error"));
                } else if e_type == SQLITE_INTEGER {
                    let i_val = a.int_value();
                    p.r_value = i_val as f64;
                    if i_val >= 1i64 << 48 || i_val <= -(1i64 << 48) {
                        if p.op == RTREE_LT {
                            p.op = RTREE_LE;
                        }
                        if p.op == RTREE_GT {
                            p.op = RTREE_GE;
                        }
                    }
                } else if e_type == SQLITE_FLOAT {
                    p.r_value = a.real_value();
                } else {
                    p.r_value = 0.0;
                    p.op = if e_type == SQLITE_NULL {
                        RTREE_FALSE
                    } else if p.op == RTREE_LT || p.op == RTREE_LE {
                        RTREE_TRUE
                    } else {
                        RTREE_FALSE
                    };
                }
                self.constraints.push(p);
            }
        }
        self.start_scan(src, i_depth)
    }

    /// `rtreeNext`.
    fn next(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.pop();
        let Some(src) = ctx.src(self.info.i_db) else {
            self.at_eof = true;
            return Ok(());
        };
        self.step_to_leaf(src)
    }

    /// `rtreeEof`.
    fn eof(&self) -> bool {
        self.at_eof
    }

    /// `rtreeColumn`.
    fn column(&mut self, ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let info = self.info.clone();
        let Some(src) = ctx.src(info.i_db) else {
            return Ok(());
        };
        let Some((node, i_cell)) = self.current(src)? else {
            return Ok(());
        };
        let i = i as usize;
        if i == 0 {
            if ctx.nochange {
                return Ok(());
            }
            out.set_int(info.get_rowid(&node, i_cell));
        } else if i <= info.n_dim2 {
            let c = read_coord(&node[12 + info.n_bytes_per_cell * i_cell + 4 * (i - 1)..]);
            if info.e_int {
                out.set_int(i64::from(c as i32));
            } else {
                out.set_real(f64::from(f32::from_bits(c)));
            }
        } else {
            let s = self.sh.ok_or_else(corrupt_vtab)?;
            let rowid = info.get_rowid(&node, i_cell);
            if let Some(cols) = sh::read_row(src, s.rowid, rowid)?
                && let Some(v) = cols.get(i - info.n_dim2 + 1)
            {
                out.set_value(v);
            }
        }
        Ok(())
    }

    /// `rtreeRowid`.
    fn rowid(&mut self, ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        let Some(src) = ctx.src(self.info.i_db) else {
            return Ok(0);
        };
        match self.current(src)? {
            Some((node, i_cell)) => Ok(self.info.get_rowid(&node, i_cell)),
            None => Ok(0),
        }
    }
}

// ---------------------------------------------------------------------
// rtreecheck
// ---------------------------------------------------------------------

/// `RtreeCheck`.
struct RtreeCheck<'a> {
    info: &'a RtreeInfo,
    src: &'a dyn PageSource,
    rows: Vec<sh::MasterRow>,
    n_leaf: i64,
    n_non_leaf: i64,
    report: Vec<String>,
    n_err: usize,
}

impl RtreeCheck<'_> {
    /// `rtreeCheckAppendMsg`.
    fn msg(&mut self, z: String) {
        if self.n_err < 100 {
            self.report.push(z);
        }
        self.n_err += 1;
    }
    fn root(&self, suffix: &str) -> Option<u32> {
        sh::table_root(
            &self.rows,
            &alloc::format!("{}{}", self.info.z_name, suffix),
        )
    }
    /// `rtreeCheckGetNode`.
    fn get_node(&mut self, i_node: i64) -> Result<Option<Vec<u8>>> {
        let Some(root) = self.root("_node") else {
            return Err(Error::Error(alloc::format!(
                "no such table: {}_node",
                self.info.z_name
            )));
        };
        let r = sh::read_row(self.src, root, i_node)?.map(|mut c| {
            if c.len() < 2 {
                return Vec::new();
            }
            match c.swap_remove(1) {
                Value::Blob(b) => b,
                Value::Text(t) => t.into_bytes(),
                _ => Vec::new(),
            }
        });
        if r.is_none() {
            self.msg(alloc::format!("Node {i_node} missing from database"));
        }
        Ok(r)
    }
    /// `rtreeCheckMapping`.
    fn mapping(&mut self, b_leaf: bool, i_key: i64, i_val: i64) -> Result<()> {
        let tbl = if b_leaf { "%_rowid" } else { "%_parent" };
        let Some(root) = self.root(if b_leaf { "_rowid" } else { "_parent" }) else {
            return Err(Error::Error(alloc::format!("no such table: {}", tbl)));
        };
        match sh::read_row(self.src, root, i_key)? {
            None => self.msg(alloc::format!(
                "Mapping ({i_key} -> {i_val}) missing from {tbl} table"
            )),
            Some(c) => {
                let ii = match c.get(1) {
                    Some(Value::Integer(i)) => *i,
                    Some(Value::Real(r)) => *r as i64,
                    _ => 0,
                };
                if ii != i_val {
                    self.msg(alloc::format!(
                        "Found ({i_key} -> {ii}) in {tbl} table, expected ({i_key} -> {i_val})"
                    ));
                }
            }
        }
        Ok(())
    }
    /// `rtreeCheckCellCoord`.
    fn cell_coord(&mut self, i_node: i64, i_cell: usize, cell: &[u8], parent: Option<&[u8]>) {
        let b_int = self.info.e_int;
        let lt = |a: u32, b: u32| {
            if b_int {
                (a as i32) < (b as i32)
            } else {
                f32::from_bits(a) < f32::from_bits(b)
            }
        };
        for i in 0..self.info.n_dim {
            let c1 = read_coord(&cell[8 * i..]);
            let c2 = read_coord(&cell[4 * (2 * i + 1)..]);
            if lt(c2, c1) {
                self.msg(alloc::format!(
                    "Dimension {i} of cell {i_cell} on node {i_node} is corrupt"
                ));
            }
            if let Some(p) = parent {
                let p1 = read_coord(&p[8 * i..]);
                let p2 = read_coord(&p[4 * (2 * i + 1)..]);
                if lt(c1, p1) || lt(p2, c2) {
                    self.msg(alloc::format!(
                        "Dimension {i} of cell {i_cell} on node {i_node} is corrupt relative to parent"
                    ));
                }
            }
        }
    }
    /// `rtreeCheckNode`.
    fn check_node(&mut self, mut i_depth: i32, parent: Option<&[u8]>, i_node: i64) -> Result<()> {
        let Some(a_node) = self.get_node(i_node)? else {
            return Ok(());
        };
        let n_node = a_node.len();
        if n_node < 4 {
            self.msg(alloc::format!(
                "Node {i_node} is too small ({n_node} bytes)"
            ));
            return Ok(());
        }
        if parent.is_none() {
            i_depth = read_int16(&a_node);
            if i_depth > RTREE_MAX_DEPTH {
                self.msg(alloc::format!("Rtree depth out of range ({i_depth})"));
                return Ok(());
            }
        }
        let n_cell = read_int16(&a_node[2..]) as usize;
        let sz = 8 + self.info.n_dim * 2 * 4;
        if 4 + n_cell * sz > n_node {
            self.msg(alloc::format!(
                "Node {i_node} is too small for cell count of {n_cell} ({n_node} bytes)"
            ));
            return Ok(());
        }
        for i in 0..n_cell {
            let cell = &a_node[4 + i * sz..4 + (i + 1) * sz];
            let i_val = read_int64(cell);
            self.cell_coord(i_node, i, &cell[8..], parent);
            if i_depth > 0 {
                self.mapping(false, i_val, i_node)?;
                self.check_node(i_depth - 1, Some(&cell[8..]), i_val)?;
                self.n_non_leaf += 1;
            } else {
                self.mapping(true, i_val, i_node)?;
                self.n_leaf += 1;
            }
        }
        Ok(())
    }
    /// `rtreeCheckCount`.
    fn count(&mut self, suffix: &str, n_expect: i64) -> Result<()> {
        let Some(root) = self.root(suffix) else {
            return Err(Error::Error(alloc::format!(
                "no such table: {}{}",
                self.info.z_name,
                suffix
            )));
        };
        let n_actual = sh::count_rows(self.src, root)?;
        if n_actual != n_expect {
            self.msg(alloc::format!(
                "Wrong number of entries in %{suffix} table - expected {n_expect}, actual {n_actual}"
            ));
        }
        Ok(())
    }
    /// `rtreeCheckTable`.
    fn check_table(&mut self) -> Result<()> {
        self.check_node(0, None, 1)?;
        let n_leaf = self.n_leaf;
        let n_non_leaf = self.n_non_leaf;
        self.count("_rowid", n_leaf)?;
        self.count("_parent", n_non_leaf)
    }
}

// ---------------------------------------------------------------------
// The SQL functions rtreenode(), rtreedepth() and rtreecheck()
// ---------------------------------------------------------------------

/// `sqlite3_value_blob` / `sqlite3_value_bytes`: the bytes of a value
/// (`None` for NULL and for an empty value, whose pointer is NULL).
fn value_bytes(m: &Mem) -> Option<Vec<u8>> {
    use crate::vm::vdbe::mem::{MEM_BLOB, MEM_STR};
    if m.flags & MEM_NULL != 0 {
        return None;
    }
    let mut c = m.clone();
    if c.flags & (MEM_STR | MEM_BLOB) == 0 {
        c.stringify(true);
    }
    c.expand_blob();
    if c.z.is_empty() { None } else { Some(c.z) }
}

/// `sqlite3_value_text`: the text of a value (`None` for NULL).
fn value_text(m: &Mem) -> Option<String> {
    if m.flags & MEM_NULL != 0 {
        return None;
    }
    let b = value_bytes(m).unwrap_or_default();
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    Some(String::from_utf8_lossy(&b[..end]).into_owned())
}

/// The rtree.c SQL functions without a connection: `rtreenode()` and
/// `rtreedepth()`.
pub(crate) fn scalar_function(name: &str) -> Option<super::vm_geopoly::ScalarFn> {
    Some(match name {
        "rtreenode" => rtreenode_func,
        "rtreedepth" => rtreedepth_func,
        _ => return None,
    })
}

/// `rtreenode(nDim, node)`: the cells of an r-tree node blob, as text.
fn rtreenode_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    let n_dim = argv[0].int_value();
    if !(1..=5).contains(&n_dim) {
        return Ok(());
    }
    let n_dim2 = n_dim as usize * 2;
    let n_bytes_per_cell = 8 + 8 * n_dim as usize;
    let Some(data) = value_bytes(&argv[1]) else {
        return Ok(());
    };
    if data.len() < 4 {
        return Ok(());
    }
    let n_cell = ncell(&data);
    if data.len() < 4 + n_cell * n_bytes_per_cell {
        return Ok(());
    }
    let mut s = String::new();
    for ii in 0..n_cell {
        let cell = &data[4 + ii * n_bytes_per_cell..];
        if ii > 0 {
            s.push(' ');
        }
        s.push_str(&alloc::format!("{{{}", read_int64(cell)));
        for jj in 0..n_dim2 {
            let f = f32::from_bits(read_coord(&cell[8 + 4 * jj..]));
            s.push(' ');
            s.push_str(&crate::util::fpdecode::format(
                f64::from(f),
                6,
                crate::util::fpdecode::XType::Generic,
                false,
                false,
            ));
        }
        s.push('}');
    }
    out.set_str(s.as_bytes());
    Ok(())
}

/// `rtreedepth(node)`: the depth stored at the front of a root node blob.
fn rtreedepth_func(argv: &[Mem], out: &mut Mem) -> Result<()> {
    let invalid = || Error::Error(String::from("Invalid argument to rtreedepth()"));
    let m = &argv[0];
    if m.value_type() != 4 {
        return Err(invalid());
    }
    let mut c = m.clone();
    c.expand_blob();
    if c.z.len() < 2 {
        return Err(invalid());
    }
    out.set_int(i64::from(read_int16(&c.z)));
    Ok(())
}

/// `sqlite3_result_error_code(ctx, rc)` of rtreecheck: the error of a
/// failed statement, reported as its code's message.
fn check_error(e: Error) -> Error {
    match e {
        Error::Error(_) | Error::ErrorAt(..) => Error::Error(String::from("SQL logic error")),
        e => e,
    }
}

/// `rtreecheck([schema,] table)`: the integrity check of an r-tree table,
/// `ok` or the report.
pub(crate) fn rtreecheck_func(
    ctx: &mut VtabCtx<'_, '_>,
    argv: &[Mem],
    out: &mut Mem,
) -> Result<()> {
    if argv.len() != 1 && argv.len() != 2 {
        return Err(Error::Error(String::from(
            "wrong number of arguments to function rtreecheck()",
        )));
    }
    let (z_db, z_tab) = if argv.len() == 1 {
        (Some(String::from("main")), value_text(&argv[0]))
    } else {
        (value_text(&argv[0]), value_text(&argv[1]))
    };
    // A NULL name (`%Q` renders NULL) or an unknown database fails to
    // prepare.
    let (Some(z_db), Some(z_tab)) = (z_db, z_tab) else {
        return Err(check_error(Error::Error(String::new())));
    };
    let Some(i_db) = ctx.find_db_name(&z_db) else {
        return Err(check_error(Error::Error(String::new())));
    };
    match rtree_check_table(ctx, i_db, &z_tab).map_err(check_error)? {
        Some(report) => out.set_str(report.as_bytes()),
        None => out.set_str(b"ok"),
    }
    Ok(())
}

/// `SELECT * FROM "z_tab"` on database `i_db`: the number of result
/// columns and the type of column 1 of the first row (if any).
fn select_star_shape(
    ctx: &mut VtabCtx<'_, '_>,
    i_db: i32,
    z_tab: &str,
) -> Result<(usize, Option<i32>)> {
    let Some(src) = ctx.src(i_db) else {
        return Err(Error::Error(alloc::format!("no such table: {z_tab}")));
    };
    let sql = alloc::format!("SELECT * FROM \"{}\"", quote_w(z_tab));
    let prog = sqlite3_vtab_nested_prepare(src, &sql)?;
    let n_col = prog.a_col_name.len();
    // rtreeCheckTable ignores an SQLITE_CORRUPT from the scan (a damaged
    // tree): there is then no first row.
    let rows = match sqlite3_vtab_nested_run(ctx, i_db, &prog, &[], Some(1)) {
        Err(e) if e.is_corrupt() => Vec::new(),
        r => r?,
    };
    let t = rows.first().and_then(|r| r.get(1)).map(|v| match v {
        Value::Null => SQLITE_NULL,
        Value::Integer(_) => SQLITE_INTEGER,
        Value::Real(_) => SQLITE_FLOAT,
        Value::Text(_) => 3,
        Value::Blob(_) => 4,
    });
    Ok((n_col, t))
}

/// `rtreeCheckTable`: `None` when the table is fine, the report otherwise.
fn rtree_check_table(ctx: &mut VtabCtx<'_, '_>, i_db: i32, z_tab: &str) -> Result<Option<String>> {
    // The number of auxiliary columns (a failure here is ignored).
    let n_aux = match select_star_shape(ctx, i_db, &alloc::format!("{z_tab}_rowid")) {
        Ok((n, _)) => n as i64 - 2,
        Err(_) => 0,
    };
    // The number of dimensions, and whether the coordinates are integers
    // (the type of the first row's first coordinate).
    let (n_col, t1) = select_star_shape(ctx, i_db, z_tab)?;
    let n_dim = (n_col as i64 - 1 - n_aux) / 2;
    if n_dim < 1 {
        return Ok(Some(String::from("Schema corrupt or not an rtree")));
    }
    let n_dim = n_dim as usize;
    let Some(src) = ctx.src(i_db) else {
        return Err(Error::Error(String::new()));
    };
    let info = RtreeInfo {
        z_name: String::from(z_tab),
        i_db,
        e_int: t1 == Some(SQLITE_INTEGER),
        n_dim,
        n_dim2: n_dim * 2,
        n_aux: 0,
        n_bytes_per_cell: 8 + 8 * n_dim,
        col_names: Vec::new(),
    };
    let mut check = RtreeCheck {
        info: &info,
        src,
        rows: sh::master_rows(src)?,
        n_leaf: 0,
        n_non_leaf: 0,
        report: Vec::new(),
        n_err: 0,
    };
    check.check_table()?;
    if check.report.is_empty() {
        Ok(None)
    } else {
        Ok(Some(check.report.join("\n")))
    }
}
