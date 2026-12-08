//! SQLite's in-memory schema objects (`Table`, `Column`, `Index`, `KeyInfo`,
//! `CollSeq`, `FuncDef` of sqliteInt.h), built from graphitesql's catalog the
//! way build.c builds them while parsing `sqlite_schema` (`sqlite3InitCallback`
//! → `sqlite3StartTable`/`sqlite3AddColumn`/`sqlite3AddPrimaryKey`/
//! `sqlite3CreateIndex`/`sqlite3EndTable`).
//!
//! The code generator reads only these structures, never the legacy engine's
//! `TableMeta`. They are memoized per catalog ([`VmSchema::of`]), so building
//! them costs one pass per schema load, as in SQLite.

use crate::error::{Error, Result};
use crate::schema::{ObjectType, Schema};
use crate::sql::ast::{self, ColumnConstraint, OnConflict, Statement, TableConstraint};
use crate::value::Collation;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// `LogEst`: a logarithmic estimate (10*log2(x)).
pub type LogEst = i16;

/// `SQLITE_AFF_NONE` (`'@'`).
pub const SQLITE_AFF_NONE: u8 = 0x40;
/// `SQLITE_AFF_BLOB` (`'A'`).
pub const SQLITE_AFF_BLOB: u8 = 0x41;
/// `SQLITE_AFF_TEXT` (`'B'`).
pub const SQLITE_AFF_TEXT: u8 = 0x42;
/// `SQLITE_AFF_NUMERIC` (`'C'`).
pub const SQLITE_AFF_NUMERIC: u8 = 0x43;
/// `SQLITE_AFF_INTEGER` (`'D'`).
pub const SQLITE_AFF_INTEGER: u8 = 0x44;
/// `SQLITE_AFF_REAL` (`'E'`).
pub const SQLITE_AFF_REAL: u8 = 0x45;
/// `SQLITE_AFF_FLEXNUM` (`'F'`).
pub const SQLITE_AFF_FLEXNUM: u8 = 0x46;
/// `SQLITE_AFF_MASK`.
pub const SQLITE_AFF_MASK: u8 = 0x47;
/// `SQLITE_JUMPIFNULL`: comparison jumps if either operand is NULL.
pub const SQLITE_JUMPIFNULL: u8 = 0x10;
/// `SQLITE_NULLEQ`: NULL=NULL.
pub const SQLITE_NULLEQ: u8 = 0x80;
/// `SQLITE_NOTNULL`: operands are never NULL.
pub const SQLITE_NOTNULL: u8 = 0x90;
/// `SQLITE_KEEPNULL` (for `OP_Affinity`-like ops).
pub const SQLITE_KEEPNULL: u8 = 0x08;
/// `SQLITE_STOREP2`.
pub const SQLITE_STOREP2: u8 = 0x20;

/// `KEYINFO_ORDER_DESC`.
pub const KEYINFO_ORDER_DESC: u8 = 0x01;
/// `KEYINFO_ORDER_BIGNULL`.
pub const KEYINFO_ORDER_BIGNULL: u8 = 0x02;

/// `XN_ROWID`: index column is the rowid.
pub const XN_ROWID: i16 = -1;
/// `XN_EXPR`: index column is an expression.
pub const XN_EXPR: i16 = -2;

/// `OE_None`.
pub const OE_NONE: u8 = 0;
/// `OE_Rollback`.
pub const OE_ROLLBACK: u8 = 1;
/// `OE_Abort`.
pub const OE_ABORT: u8 = 2;
/// `OE_Fail`.
pub const OE_FAIL: u8 = 3;
/// `OE_Ignore`.
pub const OE_IGNORE: u8 = 4;
/// `OE_Replace`.
pub const OE_REPLACE: u8 = 5;
/// `OE_Update`.
pub const OE_UPDATE: u8 = 6;
/// `OE_Default`.
pub const OE_DEFAULT: u8 = 11;

/// `SQLITE_IDXTYPE_APPDEF`: created by `CREATE INDEX`.
pub const SQLITE_IDXTYPE_APPDEF: u8 = 0;
/// `SQLITE_IDXTYPE_UNIQUE`: a UNIQUE constraint.
pub const SQLITE_IDXTYPE_UNIQUE: u8 = 1;
/// `SQLITE_IDXTYPE_PRIMARYKEY`: a PRIMARY KEY constraint.
pub const SQLITE_IDXTYPE_PRIMARYKEY: u8 = 2;
/// `SQLITE_IDXTYPE_IPK`: the INTEGER PRIMARY KEY pseudo-index.
pub const SQLITE_IDXTYPE_IPK: u8 = 3;

/// `TF_WithoutRowid`.
pub const TF_WITHOUT_ROWID: u32 = 0x0000_0080;
/// `TF_HasPrimaryKey`.
pub const TF_HAS_PRIMARY_KEY: u32 = 0x0000_0004;
/// `TF_Autoincrement`.
pub const TF_AUTOINCREMENT: u32 = 0x0000_0008;
/// `TF_Strict`.
pub const TF_STRICT: u32 = 0x0001_0000;
/// `TF_HasGenerated` (virtual or stored generated columns).
pub const TF_HAS_GENERATED: u32 = 0x0000_0060;

/// `COLFLAG_PRIMKEY`.
pub const COLFLAG_PRIMKEY: u16 = 0x0001;
/// `COLFLAG_HIDDEN`.
pub const COLFLAG_HIDDEN: u16 = 0x0002;
/// `COLFLAG_HASTYPE`.
pub const COLFLAG_HASTYPE: u16 = 0x0004;
/// `COLFLAG_VIRTUAL`.
pub const COLFLAG_VIRTUAL: u16 = 0x0020;
/// `COLFLAG_STORED`.
pub const COLFLAG_STORED: u16 = 0x0040;
/// `COLFLAG_GENERATED`.
pub const COLFLAG_GENERATED: u16 = 0x0060;
/// `COLFLAG_HASCOLL`.
pub const COLFLAG_HASCOLL: u16 = 0x0200;

/// A collating sequence (`struct CollSeq`).
#[derive(Debug, Clone, PartialEq)]
pub struct CollSeq {
    /// `zName`: canonical name (`BINARY`, `NOCASE`, `RTRIM`, or as registered).
    pub name: String,
    /// `enc`: text encoding (`SQLITE_UTF8` = 1).
    pub enc: u8,
    /// The comparison graphitesql uses for it.
    pub coll: Collation,
}

impl CollSeq {
    /// The built-in `BINARY` collation (`db->pDfltColl`).
    pub fn binary() -> CollSeq {
        CollSeq {
            name: "BINARY".into(),
            enc: 1,
            coll: Collation::Binary,
        }
    }
}

/// `sqlite3LocateCollSeq` / `sqlite3FindCollSeq`: the collating sequence
/// named `name` (case-insensitive), or `None` if unknown.
pub fn sqlite3_locate_coll_seq(name: &str) -> Option<CollSeq> {
    let coll = crate::value::resolve_collation_name(name)?;
    Some(CollSeq {
        name: crate::value::collation_name(coll),
        enc: 1,
        coll,
    })
}

/// Key comparison description for an index or sorter (`struct KeyInfo`).
#[derive(Debug, Clone, PartialEq)]
pub struct KeyInfo {
    /// `enc`: text encoding.
    pub enc: u8,
    /// `nKeyField`: number of key columns.
    pub n_key_field: u16,
    /// `nAllField`: total columns, including the trailing key/rowid.
    pub n_all_field: u16,
    /// `aColl[]`: collation per field; `None` is BINARY.
    pub a_coll: Vec<Option<CollSeq>>,
    /// `aSortFlags[]`: `KEYINFO_ORDER_*` per field.
    pub a_sort_flags: Vec<u8>,
}

impl KeyInfo {
    /// `sqlite3KeyInfoAlloc(db, N, X)`.
    pub fn alloc(n: usize, x: usize) -> KeyInfo {
        KeyInfo {
            enc: 1,
            n_key_field: n as u16,
            n_all_field: (n + x) as u16,
            a_coll: vec![None; n + x],
            a_sort_flags: vec![0; n + x],
        }
    }
}

/// A function definition (`struct FuncDef`) as far as the VM needs it.
#[derive(Debug, Clone, PartialEq)]
pub struct FuncDef {
    /// `zName`.
    pub name: String,
    /// `nArg` (-1 = variadic).
    pub n_arg: i16,
    /// `funcFlags` (`SQLITE_FUNC_*`).
    pub func_flags: u32,
    // -- expressions/functions area (codegen::func) --
    /// `pUserData` as an integer (`SQLITE_INT_TO_PTR(iArg)`): the
    /// `INLINEFUNC_*` id of an inline function, the trim mask, ….
    pub i_arg: i32,
    /// `xFinalize != 0`: an aggregate (or window) function.
    pub x_finalize: bool,
    /// `xValue != 0`: usable as a window function.
    pub x_value: bool,
}

/// A table column (`struct Column`).
#[derive(Debug, Clone)]
pub struct Column {
    /// `zCnName`.
    pub name: String,
    /// Declared type text (`sqlite3ColumnType`), if any.
    pub z_type: Option<String>,
    /// `affinity` (`SQLITE_AFF_*`).
    pub affinity: u8,
    /// `szEst`: estimated size of the value, in units of 4 bytes.
    pub sz_est: u8,
    /// `notNull`: an `OE_*` code, `OE_NONE` if nullable.
    pub not_null: u8,
    /// `colFlags` (`COLFLAG_*`).
    pub col_flags: u16,
    /// `sqlite3ColumnColl`: declared collation name, if any.
    pub z_coll: Option<String>,
    /// `DEFAULT` expression (`sqlite3ColumnExpr`), as parsed.
    pub default: Option<ast::Expr>,
    /// Generated-column expression, as parsed.
    pub generated: Option<ast::Expr>,
    /// INSERT package: the verbatim DEFAULT text (the `TK_SPAN` token the
    /// transfer optimization compares).
    pub default_text: Option<String>,
}

/// A table (`struct Table`).
#[derive(Debug, Clone)]
pub struct Table {
    /// `zName`.
    pub name: String,
    /// `tnum`: root page.
    pub tnum: u32,
    /// `aCol[]`.
    pub a_col: Vec<Column>,
    /// `iPKey`: rowid-alias column, or -1.
    pub i_pkey: i16,
    /// `keyConf`: `ON CONFLICT` of the INTEGER PRIMARY KEY.
    pub key_conf: u8,
    /// `tabFlags` (`TF_*`).
    pub tab_flags: u32,
    /// `nRowLogEst`: estimated rows.
    pub n_row_log_est: LogEst,
    /// `szTabRow`: estimated row size.
    pub sz_tab_row: LogEst,
    /// `pIndex` list, in SQLite's list order.
    pub p_index: Vec<Rc<Index>>,
    /// `iDb`: 0 = main.
    pub i_db: i32,
    /// CHECK constraints (`pCheck`), as parsed.
    pub checks: Vec<ast::Expr>,
    /// Whether the table has foreign keys (`pFKey`).
    pub has_fkeys: bool,
    /// INSERT package: the `zEName` of each CHECK constraint (its name, or
    /// the expression's source text), parallel to `checks`.
    pub check_names: Vec<String>,
}

impl Table {
    /// `HasRowid(pTab)`.
    pub fn has_rowid(&self) -> bool {
        self.tab_flags & TF_WITHOUT_ROWID == 0
    }
    /// `pTab->nCol`.
    pub fn n_col(&self) -> i32 {
        self.a_col.len() as i32
    }
    /// `sqlite3TableColumnAffinity(pTab, iCol)`.
    pub fn column_affinity(&self, i_col: i32) -> u8 {
        if i_col < 0 || i_col >= self.n_col() {
            SQLITE_AFF_INTEGER
        } else {
            self.a_col[i_col as usize].affinity
        }
    }
    /// `sqlite3ColumnIndex`: the column named `z` (case-insensitive).
    pub fn column_index(&self, z: &str) -> Option<usize> {
        self.a_col
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(z))
    }
    /// `sqlite3TableAffinityStr`-style column-affinity string (`zColAff`),
    /// with trailing BLOB affinities kept (callers trim as the C code does).
    pub fn z_col_aff(&self) -> Vec<u8> {
        self.a_col
            .iter()
            .filter(|c| c.col_flags & COLFLAG_VIRTUAL == 0)
            .map(|c| c.affinity)
            .collect()
    }
}

/// An index (`struct Index`).
#[derive(Debug, Clone)]
pub struct Index {
    /// `zName`.
    pub name: String,
    /// The table this index is on (`pTable->zName`).
    pub table_name: String,
    /// `tnum`: root page.
    pub tnum: u32,
    /// `aiColumn[]`: table column per index column (`XN_ROWID`, `XN_EXPR`).
    pub ai_column: Vec<i16>,
    /// `azColl[]`: collation per column; `None` is `sqlite3StrBINARY`
    /// (the default pointer), `Some(name)` an explicit name.
    pub az_coll: Vec<Option<String>>,
    /// `aSortOrder[]`.
    pub a_sort_order: Vec<u8>,
    /// `aiRowLogEst[]`.
    pub ai_row_log_est: Vec<LogEst>,
    /// `nKeyCol`.
    pub n_key_col: u16,
    /// `nColumn`.
    pub n_column: u16,
    /// `onError` (`OE_None` for a non-unique index).
    pub on_error: u8,
    /// `idxType`.
    pub idx_type: u8,
    /// `uniqNotNull`.
    pub uniq_not_null: bool,
    /// `isCovering`.
    pub is_covering: bool,
    /// `szIdxRow`.
    pub sz_idx_row: LogEst,
    /// `pPartIdxWhere`, as parsed.
    pub p_part_idx_where: Option<ast::Expr>,
    /// `bHasExpr`: some key column is an expression.
    pub b_has_expr: bool,
    /// `aColExpr`: key expressions of an expression index, as parsed.
    pub a_col_expr: Vec<Option<ast::Expr>>,
    /// `hasStat1`.
    pub has_stat1: bool,
    /// `colNotIdxed` bitmask (`recomputeColumnsNotIndexed`).
    pub col_not_idxed: u64,
    // --- planner package (sqlite_stat1 options, analyze.c) ---
    /// `bUnordered`: the `unordered` stat1 option (use only for equality).
    pub b_unordered: bool,
    /// `noSkipScan`: the `noskipscan` stat1 option.
    pub no_skip_scan: bool,
}

impl Index {
    /// `IsUniqueIndex(pIdx)`.
    pub fn is_unique(&self) -> bool {
        self.on_error != OE_NONE
    }
    /// `IsPrimaryKeyIndex(pIdx)`.
    pub fn is_primary_key(&self) -> bool {
        self.idx_type == SQLITE_IDXTYPE_PRIMARYKEY
    }
    /// The collation name of column `i` (`pIdx->azColl[i]`).
    pub fn coll_name(&self, i: usize) -> &str {
        self.az_coll
            .get(i)
            .and_then(|c| c.as_deref())
            .unwrap_or("BINARY")
    }
    /// `sqlite3TableColumnToIndex(pIdx, iCol)`.
    pub fn table_column_to_index(&self, i_col: i16) -> i32 {
        self.ai_column
            .iter()
            .position(|&c| c == i_col)
            .map_or(-1, |p| p as i32)
    }
}

/// `sqlite3KeyInfoOfIndex`.
pub fn sqlite3_key_info_of_index(p_idx: &Index) -> Result<KeyInfo> {
    let n_col = p_idx.n_column as usize;
    let n_key = p_idx.n_key_col as usize;
    let mut k = if p_idx.uniq_not_null {
        KeyInfo::alloc(n_key, n_col - n_key)
    } else {
        KeyInfo::alloc(n_col, 0)
    };
    for i in 0..n_col {
        k.a_coll[i] = match &p_idx.az_coll[i] {
            None => None,
            Some(z) => Some(
                sqlite3_locate_coll_seq(z)
                    .ok_or_else(|| Error::Error(format!("no such collation sequence: {z}")))?,
            ),
        };
        k.a_sort_flags[i] = p_idx.a_sort_order[i];
    }
    Ok(k)
}

/// `sqlite3LogEst`: convert an integer into a LogEst.
pub fn sqlite3_log_est(mut x: u64) -> LogEst {
    const A: [LogEst; 8] = [0, 2, 3, 5, 6, 7, 8, 9];
    let mut y: LogEst = 40;
    if x < 8 {
        if x < 2 {
            return 0;
        }
        while x < 8 {
            y -= 10;
            x <<= 1;
        }
    } else {
        while x > 255 {
            y += 40;
            x >>= 4;
        }
        while x > 15 {
            y += 10;
            x >>= 1;
        }
    }
    A[(x & 7) as usize] + y - 10
}

/// `sqlite3AffinityType`: the affinity of a declared type, plus the `szEst`
/// estimate stored in the column.
pub fn sqlite3_affinity_type(z_in: &str) -> (u8, u8) {
    let b = z_in.as_bytes();
    let mut h: u32 = 0;
    let mut aff = SQLITE_AFF_NUMERIC;
    let mut z_char: Option<usize> = None;
    let mut i = 0;
    while i < b.len() {
        let x = b[i].to_ascii_lowercase();
        h = (h << 8).wrapping_add(x as u32);
        i += 1;
        let k = |s: &[u8; 4]| -> u32 {
            ((s[0] as u32) << 24) + ((s[1] as u32) << 16) + ((s[2] as u32) << 8) + s[3] as u32
        };
        if h == k(b"char") {
            aff = SQLITE_AFF_TEXT;
            z_char = Some(i);
        } else if h == k(b"clob") || h == k(b"text") {
            aff = SQLITE_AFF_TEXT;
        } else if h == k(b"blob") && (aff == SQLITE_AFF_NUMERIC || aff == SQLITE_AFF_REAL) {
            aff = SQLITE_AFF_BLOB;
            if b.get(i) == Some(&b'(') {
                z_char = Some(i);
            }
        } else if (h == k(b"real") || h == k(b"floa") || h == k(b"doub"))
            && aff == SQLITE_AFF_NUMERIC
        {
            aff = SQLITE_AFF_REAL;
        } else if (h & 0x00FF_FFFF) == ((b'i' as u32) << 16) + ((b'n' as u32) << 8) + b't' as u32 {
            aff = SQLITE_AFF_INTEGER;
            break;
        }
    }
    let mut v: i64 = 0;
    if aff < SQLITE_AFF_NUMERIC {
        match z_char {
            Some(mut p) => {
                while p < b.len() {
                    if b[p].is_ascii_digit() {
                        // sqlite3GetInt32
                        let mut n: i64 = 0;
                        while p < b.len() && b[p].is_ascii_digit() && n < 0x7fff_ffff {
                            n = n * 10 + (b[p] - b'0') as i64;
                            p += 1;
                        }
                        v = if n > i32::MAX as i64 { 0 } else { n };
                        break;
                    }
                    p += 1;
                }
            }
            None => v = 16,
        }
    }
    v = v / 4 + 1;
    if v > 255 {
        v = 255;
    }
    (aff, v as u8)
}

fn on_error_code(oc: OnConflict) -> u8 {
    match oc {
        OnConflict::Rollback => OE_ROLLBACK,
        OnConflict::Abort => OE_ABORT,
        OnConflict::Fail => OE_FAIL,
        OnConflict::Ignore => OE_IGNORE,
        OnConflict::Replace => OE_REPLACE,
    }
}

/// The VM's view of one database's schema: every table with its indexes,
/// built once per catalog.
#[derive(Debug, Default)]
pub struct VmSchema {
    /// Tables in `sqlite_schema` order (ordinary tables only; views and
    /// virtual tables are not represented yet).
    pub tables: Vec<Rc<Table>>,
    /// The schema cookie of the catalog.
    pub schema_cookie: u32,
    /// Lower-cased names of schema objects that exist but are not modelled
    /// (views, virtual tables, unsupported table shapes).
    pub unported: Vec<String>,
    /// `sqlite_stat1`/`sqlite_stat4` exist: the planner's statistics-driven
    /// paths are not ported, so planning refuses.
    pub has_stat: bool,
    // --- planner package ---
    /// The `sqlite_stat1` statistics are applied ([`VmSchema::with_stat1`]).
    pub stat1_loaded: bool,
}

impl VmSchema {
    /// The memoized VM schema of `schema`.
    pub fn of(schema: &Schema, cookie: u32) -> Result<Rc<VmSchema>> {
        // Keyed by the cookie too: the programs' OP_Transaction checks it
        // against the pager's header, which can move under an unchanged
        // catalog (a reload done at a read-transaction start, before the
        // header is refreshed by the next write lock).
        schema.memo(&alloc::format!("vm:schema:{cookie}"), || {
            build_schema(schema, cookie)
        })
    }

    /// `sqlite3FindTable` (main database only).
    pub fn find_table(&self, name: &str) -> Option<&Rc<Table>> {
        self.tables
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
    }

    /// Whether `name` is a schema object this port does not model yet.
    pub fn has_unported(&self, name: &str) -> bool {
        self.unported.iter().any(|n| n.eq_ignore_ascii_case(name))
    }
}

/// Build all tables of `schema` (the `sqlite3InitCallback` loop). A table or
/// index whose definition this port cannot model yet is recorded as
/// unsupported by omission: code generation then reports `Unsupported` for
/// statements that touch it.
fn build_schema(schema: &Schema, cookie: u32) -> Result<VmSchema> {
    let mut tables: Vec<Table> = Vec::new();
    let mut broken: Vec<String> = Vec::new();
    for obj in schema.objects() {
        match obj.obj_type {
            ObjectType::Table => {
                let Some(sql) = &obj.sql else { continue };
                let Ok(stmt) = schema.parse_sql(sql) else {
                    continue;
                };
                if let Statement::CreateTable(ct) = &*stmt {
                    match start_table(ct, obj.rootpage) {
                        Some(t) => tables.push(t),
                        None => broken.push(obj.name.to_ascii_lowercase()),
                    }
                }
            }
            ObjectType::Index => {
                let tname = obj.tbl_name.to_ascii_lowercase();
                let Some(t) = tables
                    .iter_mut()
                    .find(|t| t.name.eq_ignore_ascii_case(&tname))
                else {
                    continue;
                };
                match &obj.sql {
                    // An automatic index: assign the root page to the index
                    // created while parsing the CREATE TABLE.
                    None => {
                        if let Some(ix) = t
                            .p_index
                            .iter_mut()
                            .find(|i| i.name.eq_ignore_ascii_case(&obj.name))
                        {
                            Rc::make_mut(ix).tnum = obj.rootpage;
                        }
                    }
                    Some(sql) => {
                        let Ok(stmt) = schema.parse_sql(sql) else {
                            continue;
                        };
                        if let Statement::CreateIndex(ci) = &*stmt {
                            match create_index_from_ast(t, ci, obj.rootpage) {
                                Some(ix) => link_index(t, ix),
                                None => broken.push(tname.clone()),
                            }
                        }
                    }
                }
            }
            // Triggers are not ported: statements touching the table refuse.
            ObjectType::Trigger => broken.push(obj.tbl_name.to_ascii_lowercase()),
            ObjectType::View => broken.push(obj.name.to_ascii_lowercase()),
        }
    }
    tables.retain(|t| !broken.contains(&t.name.to_ascii_lowercase()));
    let has_stat = tables.iter().any(|t| {
        t.name.eq_ignore_ascii_case("sqlite_stat1") || t.name.eq_ignore_ascii_case("sqlite_stat4")
    });
    Ok(VmSchema {
        tables: tables.into_iter().map(Rc::new).collect(),
        schema_cookie: cookie,
        unported: broken,
        has_stat,
        stat1_loaded: false,
    })
}

/// Prepend `ix` to `t.pIndex`, then move REPLACE indexes to the end (the tail
/// of `sqlite3CreateIndex`).
fn link_index(t: &mut Table, ix: Index) {
    t.p_index.insert(0, Rc::new(ix));
    if let Some(pos) = t.p_index.iter().position(|i| i.on_error == OE_REPLACE) {
        let mut j = pos;
        while j + 1 < t.p_index.len() && t.p_index[j + 1].on_error != OE_REPLACE {
            t.p_index.swap(j, j + 1);
            j += 1;
        }
    }
}

/// `sqlite3StartTable` + `sqlite3AddColumn` + constraints + `sqlite3EndTable`
/// for a `CREATE TABLE` read from the schema. `None` for shapes not modelled
/// yet (WITHOUT ROWID, AS SELECT).
fn start_table(ct: &ast::CreateTable, tnum: u32) -> Option<Table> {
    if ct.without_rowid || ct.as_select.is_some() {
        return None;
    }
    let mut t = Table {
        name: ct.name.clone(),
        tnum,
        a_col: Vec::new(),
        i_pkey: -1,
        key_conf: OE_DEFAULT,
        tab_flags: if ct.strict { TF_STRICT } else { 0 },
        n_row_log_est: 200,
        sz_tab_row: 0,
        p_index: Vec::new(),
        i_db: 0,
        checks: Vec::new(),
        has_fkeys: false,
        check_names: Vec::new(),
    };
    // Pending UNIQUE/PRIMARY KEY indexes, in the order the parser meets them.
    enum Pending {
        Pk(Vec<(String, bool)>, OnConflict, bool),
        Unique(Vec<(String, bool)>, OnConflict),
    }
    let mut pending: Vec<Pending> = Vec::new();
    for cd in &ct.columns {
        let (aff, sz) = match &cd.type_name {
            Some(ty) => sqlite3_affinity_type(ty),
            None => (SQLITE_AFF_BLOB, 1),
        };
        let mut col = Column {
            name: cd.name.clone(),
            z_type: cd.type_name.clone(),
            affinity: aff,
            sz_est: sz,
            not_null: OE_NONE,
            col_flags: if cd.type_name.is_some() {
                COLFLAG_HASTYPE
            } else {
                0
            },
            z_coll: None,
            default: None,
            generated: None,
            default_text: None,
        };
        for c in &cd.constraints {
            match c {
                ColumnConstraint::PrimaryKey {
                    descending,
                    autoincrement,
                    on_conflict,
                } => {
                    pending.push(Pending::Pk(
                        vec![(cd.name.clone(), *descending)],
                        *on_conflict,
                        *autoincrement,
                    ));
                }
                ColumnConstraint::NotNull(oc) => col.not_null = on_error_code(*oc),
                ColumnConstraint::Unique(oc) => {
                    pending.push(Pending::Unique(vec![(cd.name.clone(), false)], *oc))
                }
                ColumnConstraint::Default(e, text) => {
                    col.default = Some(e.clone());
                    col.default_text = text.clone();
                }
                ColumnConstraint::Collate(z) => {
                    col.z_coll = Some(z.clone());
                    col.col_flags |= COLFLAG_HASCOLL;
                }
                ColumnConstraint::Check(e, label) => {
                    t.checks.push(e.clone());
                    t.check_names.push(label.clone().unwrap_or_default());
                }
                ColumnConstraint::References(_) => t.has_fkeys = true,
                ColumnConstraint::Generated { expr, stored } => {
                    col.generated = Some(expr.clone());
                    col.col_flags |= if *stored {
                        COLFLAG_STORED
                    } else {
                        COLFLAG_VIRTUAL
                    };
                    t.tab_flags |= TF_HAS_GENERATED;
                }
            }
        }
        t.a_col.push(col);
    }
    for c in &ct.constraints {
        match c {
            TableConstraint::PrimaryKey(cols, oc) => {
                pending.push(Pending::Pk(cols.clone(), *oc, false))
            }
            TableConstraint::Unique(cols, oc) => pending.push(Pending::Unique(cols.clone(), *oc)),
            TableConstraint::Check(e, label) => {
                t.checks.push(e.clone());
                t.check_names.push(label.clone().unwrap_or_default());
            }
            TableConstraint::ForeignKey(_) => t.has_fkeys = true,
        }
    }
    if t.tab_flags & TF_HAS_GENERATED != 0 {
        return None;
    }
    for p in pending {
        match p {
            Pending::Pk(cols, oc, autoinc) => {
                // sqlite3AddPrimaryKey
                if t.tab_flags & TF_HAS_PRIMARY_KEY != 0 {
                    return None;
                }
                t.tab_flags |= TF_HAS_PRIMARY_KEY;
                for (name, _) in &cols {
                    let i = t.column_index(name)?;
                    t.a_col[i].col_flags |= COLFLAG_PRIMKEY;
                }
                let ipk_col = if cols.len() == 1 {
                    t.column_index(&cols[0].0)
                } else {
                    None
                };
                let is_int = ipk_col.is_some_and(|i| {
                    t.a_col[i]
                        .z_type
                        .as_deref()
                        .is_some_and(|z| z.eq_ignore_ascii_case("INTEGER"))
                });
                if is_int && !cols[0].1 {
                    t.i_pkey = ipk_col? as i16;
                    t.key_conf = on_error_code(oc);
                    if autoinc {
                        t.tab_flags |= TF_AUTOINCREMENT;
                    }
                } else {
                    if autoinc || (is_int && cols[0].1) {
                        // "INTEGER PRIMARY KEY DESC" quirks: not modelled.
                        return None;
                    }
                    let ix = autoindex(&t, &cols, oc, SQLITE_IDXTYPE_PRIMARYKEY)?;
                    add_unique_index(&mut t, ix);
                }
            }
            Pending::Unique(cols, oc) => {
                let ix = autoindex(&t, &cols, oc, SQLITE_IDXTYPE_UNIQUE)?;
                add_unique_index(&mut t, ix);
            }
        }
    }
    // sqlite3EndTable for a STRICT table (insert package): ANY columns
    // take BLOB affinity, and non-IPK PRIMARY KEY columns become NOT NULL.
    if t.tab_flags & TF_STRICT != 0 {
        let ipk = t.i_pkey;
        for (ii, col) in t.a_col.iter_mut().enumerate() {
            if col
                .z_type
                .as_deref()
                .is_some_and(|z| z.eq_ignore_ascii_case("ANY"))
            {
                col.affinity = SQLITE_AFF_BLOB;
            }
            if col.col_flags & COLFLAG_PRIMKEY != 0 && ipk != ii as i16 && col.not_null == OE_NONE {
                col.not_null = OE_ABORT;
            }
        }
    }
    // estimateTableWidth
    let mut w: u64 = t.a_col.iter().map(|c| c.sz_est as u64).sum();
    if t.i_pkey < 0 {
        w += 1;
    }
    t.sz_tab_row = sqlite3_log_est(w * 4);
    // estimateIndexWidth for the automatic indexes (built while pNewTable set).
    let widths: Vec<LogEst> = t.p_index.iter().map(|ix| index_width(&t, ix)).collect();
    for (ix, w) in t.p_index.iter_mut().zip(widths) {
        Rc::make_mut(ix).sz_idx_row = w;
    }
    Some(t)
}

/// The duplicate-UNIQUE check of `sqlite3CreateIndex` for constraint indexes,
/// then link the index.
fn add_unique_index(t: &mut Table, ix: Index) {
    for existing in t.p_index.iter_mut() {
        if existing.n_key_col != ix.n_key_col {
            continue;
        }
        let same = (0..ix.n_key_col as usize).all(|k| {
            existing.ai_column[k] == ix.ai_column[k]
                && existing.coll_name(k).eq_ignore_ascii_case(ix.coll_name(k))
        });
        if same {
            let e = Rc::make_mut(existing);
            if e.on_error == OE_DEFAULT {
                e.on_error = ix.on_error;
            }
            if ix.idx_type == SQLITE_IDXTYPE_PRIMARYKEY {
                e.idx_type = ix.idx_type;
            }
            return;
        }
    }
    link_index(t, ix);
}

/// `estimateIndexWidth`.
fn index_width(t: &Table, ix: &Index) -> LogEst {
    let w: u64 = ix
        .ai_column
        .iter()
        .map(|&x| {
            if x < 0 {
                1
            } else {
                t.a_col[x as usize].sz_est as u64
            }
        })
        .sum();
    sqlite3_log_est(w * 4)
}

/// An automatic UNIQUE/PRIMARY KEY index (`sqlite3CreateIndex` with
/// `pTblName == 0`).
fn autoindex(t: &Table, cols: &[(String, bool)], oc: OnConflict, idx_type: u8) -> Option<Index> {
    let n = t.p_index.len() + 1;
    let terms: Vec<(i16, Option<String>, u8)> = cols
        .iter()
        .map(|(name, desc)| {
            let j = t.column_index(name)?;
            Some((j as i16, None, u8::from(*desc)))
        })
        .collect::<Option<_>>()?;
    let mut ix = new_index(
        t,
        format!("sqlite_autoindex_{}_{}", t.name, n),
        &terms,
        on_error_code(oc),
        idx_type,
        0,
    );
    ix.is_covering = false;
    Some(ix)
}

/// Shared core of `sqlite3CreateIndex` for plain column indexes: `terms` are
/// `(column, explicit COLLATE, sort order)`.
fn new_index(
    t: &Table,
    name: String,
    terms: &[(i16, Option<String>, u8)],
    on_error: u8,
    idx_type: u8,
    tnum: u32,
) -> Index {
    let mut ai_column = Vec::new();
    let mut az_coll = Vec::new();
    let mut a_sort_order = Vec::new();
    let mut uniq_not_null = on_error != OE_NONE;
    for (j, coll, so) in terms {
        let mut j = *j;
        if j < 0 {
            j = t.i_pkey;
        } else if t.a_col[j as usize].not_null == OE_NONE {
            uniq_not_null = false;
        }
        ai_column.push(j);
        az_coll.push(match coll {
            Some(z) => Some(z.clone()),
            None if j >= 0 => t.a_col[j as usize].z_coll.clone(),
            None => None,
        });
        a_sort_order.push(*so);
    }
    let n_key_col = ai_column.len() as u16;
    ai_column.push(XN_ROWID);
    az_coll.push(None);
    a_sort_order.push(0);
    let mut ix = Index {
        name,
        table_name: t.name.clone(),
        tnum,
        n_column: ai_column.len() as u16,
        ai_column,
        az_coll,
        a_sort_order,
        ai_row_log_est: Vec::new(),
        n_key_col,
        on_error,
        idx_type,
        uniq_not_null,
        is_covering: false,
        sz_idx_row: 0,
        p_part_idx_where: None,
        b_has_expr: false,
        a_col_expr: Vec::new(),
        has_stat1: false,
        col_not_idxed: 0,
        b_unordered: false,
        no_skip_scan: false,
    };
    sqlite3_default_row_est(&mut ix, t.n_row_log_est);
    // recomputeColumnsNotIndexed
    let mut m: u64 = 0;
    for &x in ix.ai_column.iter().rev() {
        if x >= 0 && t.a_col[x as usize].col_flags & COLFLAG_VIRTUAL == 0 && x < 63 {
            m |= 1u64 << x;
        }
    }
    ix.col_not_idxed = !m;
    if ix.n_column as usize >= t.a_col.len() {
        ix.is_covering = (0..t.a_col.len()).all(|j| ix.table_column_to_index(j as i16) >= 0);
    }
    ix
}

/// `sqlite3DefaultRowEst`.
pub fn sqlite3_default_row_est(ix: &mut Index, n_row_log_est: LogEst) {
    const A_VAL: [LogEst; 5] = [33, 32, 30, 28, 26];
    let n_key = ix.n_key_col as usize;
    let mut a = vec![0 as LogEst; n_key + 1];
    let mut x = n_row_log_est.max(99);
    if ix.p_part_idx_where.is_some() {
        x -= 10;
    }
    a[0] = x;
    let n_copy = A_VAL.len().min(n_key);
    a[1..=n_copy].copy_from_slice(&A_VAL[..n_copy]);
    for v in a.iter_mut().take(n_key + 1).skip(n_copy + 1) {
        *v = 23;
    }
    if ix.is_unique() {
        a[n_key] = 0;
    }
    ix.ai_row_log_est = a;
}

/// `CREATE INDEX` read from the schema. `None` for expression or partial
/// indexes (not modelled yet).
fn create_index_from_ast(t: &Table, ci: &ast::CreateIndex, tnum: u32) -> Option<Index> {
    if ci.where_clause.is_some() {
        return None;
    }
    let mut terms = Vec::new();
    for term in &ci.columns {
        let (e, coll) = match &term.expr {
            ast::Expr::Collate { expr, collation } => (&**expr, Some(collation.clone())),
            e => (e, None),
        };
        let name = match e {
            ast::Expr::Column {
                table: None,
                column,
                ..
            } => column,
            ast::Expr::Literal(ast::Literal::Str(s)) => s,
            _ => return None,
        };
        let j = match t.column_index(name) {
            Some(j) => j as i16,
            None if crate::vm::codegen::is_rowid_name(name) && t.i_pkey < 0 => return None,
            None => return None,
        };
        terms.push((j, coll, u8::from(term.descending)));
    }
    let on_error = if ci.unique { OE_ABORT } else { OE_NONE };
    let mut ix = new_index(
        t,
        ci.name.to_string(),
        &terms,
        on_error,
        SQLITE_IDXTYPE_APPDEF,
        tnum,
    );
    ix.sz_idx_row = index_width(t, &ix);
    Some(ix)
}

// --- planner package: sqlite_stat1 loading (analyze.c) ---

/// `TF_HasStat1`: `nRowLogEst` comes from `sqlite_stat1`.
pub const TF_HAS_STAT1: u32 = 0x0000_0010;

/// `sqlite3GetInt32` of the leading digits of `z` (0 when out of range).
fn atoi_prefix(z: &[u8]) -> i32 {
    let mut v: i64 = 0;
    for &c in z.iter().take_while(|c| c.is_ascii_digit()) {
        v = v * 10 + i64::from(c - b'0');
        if v > i64::from(i32::MAX) {
            return 0;
        }
    }
    v as i32
}

/// `decodeIntArray` without STAT4: fill `a_log` with the LogEst of the
/// leading integers of `z`, then apply the `unordered`, `sz=N` and
/// `noskipscan` options. Returns `(bUnordered, noSkipScan, szIdxRow)`.
fn decode_int_array(z: &[u8], a_log: &mut [LogEst], mut sz_row: LogEst) -> (bool, bool, LogEst) {
    let mut i = 0;
    let mut p = 0;
    while p < z.len() && i < a_log.len() {
        let mut v: u64 = 0;
        while p < z.len() && z[p].is_ascii_digit() {
            v = v.wrapping_mul(10).wrapping_add(u64::from(z[p] - b'0'));
            p += 1;
        }
        a_log[i] = sqlite3_log_est(v);
        if p < z.len() && z[p] == b' ' {
            p += 1;
        }
        i += 1;
    }
    let (mut unordered, mut no_skip) = (false, false);
    while p < z.len() {
        let rest = &z[p..];
        if rest.starts_with(b"unordered") {
            unordered = true;
        } else if rest.starts_with(b"sz=") && rest.get(3).is_some_and(u8::is_ascii_digit) {
            let sz = atoi_prefix(&rest[3..]).max(2);
            sz_row = sqlite3_log_est(sz as u64);
        } else if rest.starts_with(b"noskipscan") {
            no_skip = true;
        }
        while p < z.len() && z[p] != b' ' {
            p += 1;
        }
        while p < z.len() && z[p] == b' ' {
            p += 1;
        }
    }
    (unordered, no_skip, sz_row)
}

/// One `sqlite_stat1` row: `(tbl, idx, stat)`.
pub type Stat1Row = (Option<String>, Option<String>, Option<String>);

impl VmSchema {
    /// `sqlite3AnalysisLoad`: a copy of this schema with the statistics of
    /// the `sqlite_stat1` rows (in table order) applied. STAT4 is not
    /// compiled in the reference build, so `sqlite_stat4` is ignored.
    pub fn with_stat1(&self, rows: &[Stat1Row]) -> VmSchema {
        let mut tables: Vec<Table> = self.tables.iter().map(|t| (**t).clone()).collect();
        for t in &mut tables {
            t.tab_flags &= !TF_HAS_STAT1;
            for ix in &mut t.p_index {
                Rc::make_mut(ix).has_stat1 = false;
            }
        }
        for (tbl, idx, stat) in rows {
            let (Some(tbl), Some(stat)) = (tbl, stat) else {
                continue;
            };
            let Some(t) = tables.iter_mut().find(|t| t.name.eq_ignore_ascii_case(tbl)) else {
                continue;
            };
            let z = stat.as_bytes();
            match idx {
                None => {
                    let mut a = [t.n_row_log_est];
                    let (_, _, sz) = decode_int_array(z, &mut a, t.sz_tab_row);
                    t.n_row_log_est = a[0];
                    t.sz_tab_row = sz;
                    t.tab_flags |= TF_HAS_STAT1;
                }
                Some(iname) => {
                    // `sqlite3FindIndex` (a rowid table has no PRIMARY KEY
                    // index object to match `tbl == idx`).
                    let Some(ix) = t
                        .p_index
                        .iter_mut()
                        .find(|ix| ix.name.eq_ignore_ascii_case(iname))
                    else {
                        continue;
                    };
                    let ix = Rc::make_mut(ix);
                    let n_col = ix.n_key_col as usize + 1;
                    ix.ai_row_log_est.resize(n_col, 0);
                    let (u, n, sz) = decode_int_array(z, &mut ix.ai_row_log_est, ix.sz_idx_row);
                    ix.b_unordered = u;
                    ix.no_skip_scan = n;
                    ix.sz_idx_row = sz;
                    ix.has_stat1 = true;
                    if ix.p_part_idx_where.is_none() {
                        t.n_row_log_est = ix.ai_row_log_est[0];
                        t.tab_flags |= TF_HAS_STAT1;
                    }
                }
            }
        }
        for t in &mut tables {
            for i in 0..t.p_index.len() {
                if !t.p_index[i].has_stat1 {
                    // sqlite3DefaultRowEst raises the table estimate to 1000
                    // rows when part of the statistics are guessed.
                    t.n_row_log_est = t.n_row_log_est.max(99);
                    let n = t.n_row_log_est;
                    sqlite3_default_row_est(Rc::make_mut(&mut t.p_index[i]), n);
                }
            }
        }
        VmSchema {
            tables: tables.into_iter().map(Rc::new).collect(),
            schema_cookie: self.schema_cookie,
            unported: self.unported.clone(),
            has_stat: self.has_stat,
            stat1_loaded: true,
        }
    }
}
