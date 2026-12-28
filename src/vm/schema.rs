//! SQLite's in-memory schema objects (`Table`, `Column`, `Index`, `KeyInfo`,
//! `CollSeq`, `FuncDef` of sqliteInt.h), built from graphitesql's catalog the
//! way build.c builds them while parsing `sqlite_schema` (`sqlite3InitCallback`
//! → `sqlite3StartTable`/`sqlite3AddColumn`/`sqlite3AddPrimaryKey`/
//! `sqlite3CreateIndex`/`sqlite3EndTable`).
//!
//! The code generator reads only these structures. They are memoized per catalog ([`VmSchema::of`]), so building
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
/// `TF_HasVirtual`: one or more VIRTUAL generated columns.
pub const TF_HAS_VIRTUAL: u32 = 0x0000_0020;
/// `TF_HasStored`: one or more STORED generated columns.
pub const TF_HAS_STORED: u32 = 0x0000_0040;
/// `TF_NoVisibleRowid`: no user-visible "rowid" column.
pub const TF_NO_VISIBLE_ROWID: u32 = 0x0000_0200;
/// `TF_HasNotNull`: contains NOT NULL constraints.
pub const TF_HAS_NOT_NULL: u32 = 0x0000_0800;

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
/// `COLFLAG_NOTAVAIL`: STORED column not yet calculated.
pub const COLFLAG_NOTAVAIL: u16 = 0x0080;
/// `COLFLAG_BUSY`: blocks recursion on GENERATED columns.
pub const COLFLAG_BUSY: u16 = 0x0100;
/// `COLFLAG_NOEXPAND`: omit this column when expanding `*`.
pub const COLFLAG_NOEXPAND: u16 = 0x0400;
/// `COLFLAG_NOINSERT`: `_HIDDEN`, `_STORED`, `_VIRTUAL`.
pub const COLFLAG_NOINSERT: u16 = 0x0062;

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

/// `sqlite3LocateCollSeq` / `sqlite3GetCollSeq`: the collating sequence
/// named `name` (case-insensitive) of a connection whose registry is
/// `colls` and whose database encoding is `enc`, or `None` if unknown
/// (after the collation-needed callback had its chance). The result
/// carries the comparator; its `enc` is the encoding the comparator works
/// in (`synthCollSeq` keeps the substitute's), UTF-8 for the built-ins
/// (`apply_enc` moves BINARY to the database encoding).
pub fn sqlite3_locate_coll_seq(
    colls: Option<&crate::collation::Collations>,
    enc: u8,
    name: &str,
) -> Option<CollSeq> {
    let coll = crate::collation::locate(colls, name, enc)?;
    Some(CollSeq {
        name: String::from(coll.name()),
        enc: match &coll {
            Collation::Custom(c) => c.enc(),
            _ => 1,
        },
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
    /// The `xSFunc` / `pUserData` that a virtual table's `xFindFunction`
    /// substituted (`sqlite3VtabOverloadFunction`: this definition is then
    /// an `SQLITE_FUNC_EPHEM` copy of the built-in one); `None` otherwise.
    pub vtab_func: Option<crate::vm::codegen::vtab::VtabFuncRef>,
    /// The built-in body (`xSFunc`) the VM calls for this definition,
    /// resolved from `name` when the definition is found
    /// (`crate::func::Fid::Other`: none).
    pub fid: crate::func::Fid,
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
    // -- triggers/foreign-keys area (fkey.c) --
    /// `pFKey`: the foreign keys of this (child) table, in `pFKey` list
    /// order (the reverse of declaration order).
    pub p_fkey: Vec<Rc<FKey>>,
    // -- virtual-table area (vtab.c) --
    /// `eTabType == TABTYP_VTAB`: the virtual table (`u.vtab`) — its
    /// module and connected instance. `None` for every other table.
    pub vtab: Option<Rc<crate::vm::codegen::vtab::VTable>>,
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
    /// `pTab->nNVCol`: the number of non-VIRTUAL columns (the columns that
    /// are stored in the record).
    pub fn n_nv_col(&self) -> i32 {
        self.a_col
            .iter()
            .filter(|c| c.col_flags & COLFLAG_VIRTUAL == 0)
            .count() as i32
    }
    /// `sqlite3TableColumnToStorage`: the record field of column `i_col`
    /// (VIRTUAL columns are numbered after all stored ones).
    pub fn column_to_storage(&self, i_col: i16) -> i16 {
        if self.tab_flags & TF_HAS_VIRTUAL == 0 || i_col < 0 {
            return i_col;
        }
        let mut n: i16 = 0;
        for c in &self.a_col[..i_col as usize] {
            if c.col_flags & COLFLAG_VIRTUAL == 0 {
                n += 1;
            }
        }
        if self.a_col[i_col as usize].col_flags & COLFLAG_VIRTUAL != 0 {
            self.n_nv_col() as i16 + i_col - n
        } else {
            n
        }
    }
    /// `sqlite3StorageColumnToTable`: the inverse of
    /// [`Table::column_to_storage`] for stored columns.
    pub fn storage_column_to_table(&self, mut i_col: i16) -> i16 {
        if self.tab_flags & TF_HAS_VIRTUAL != 0 {
            let mut i = 0;
            while i <= i_col as usize && i < self.a_col.len() {
                if self.a_col[i].col_flags & COLFLAG_VIRTUAL != 0 {
                    i_col += 1;
                }
                i += 1;
            }
        }
        i_col
    }
    /// `sqlite3PrimaryKeyIndex`: the PRIMARY KEY index (a WITHOUT ROWID
    /// table always has one).
    pub fn pk_index(&self) -> Option<&Rc<Index>> {
        self.p_index.iter().find(|i| i.is_primary_key())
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
    // -- collations (lazy resolution) --
    /// `bNoQuery`: the index names a collating sequence the connection does
    /// not have, so the planner no longer uses it (set by
    /// [`sqlite3_key_info_of_index`] on the catalog's copy; cleared only by a
    /// schema reload, i.e. a fresh catalog).
    pub b_no_query: core::cell::Cell<bool>,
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

/// `sqlite3KeyInfoOfIndex`. A collating sequence the connection does not
/// have deactivates the index (`bNoQuery`), so that the prepare retries
/// without it (`SQLITE_ERROR_RETRY`, see `codegen::sqlite3_prepare_ctx`);
/// a statement that still needs the index then fails with the error.
pub fn sqlite3_key_info_of_index(p: &crate::vm::codegen::Parse, p_idx: &Index) -> Result<KeyInfo> {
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
            Some(z) => Some(p.locate_coll_seq(z).ok_or_else(|| {
                p_idx.b_no_query.set(true);
                Error::Error(format!("no such collation sequence: {z}"))
            })?),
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
#[derive(Debug, Default, Clone)]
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
    // -- triggers/foreign-keys area (trigger.c) --
    /// Every trigger of the schema on a modelled table, in `sqlite_schema`
    /// order (`sqlite3TriggerList` walks it backwards: each trigger loaded
    /// is prepended to `pTab->pTrigger`).
    pub triggers: Vec<Rc<Trigger>>,
    /// Lower-cased names of the parent tables of foreign keys declared on
    /// tables this port does not model (`sqlite3FkReferences` would miss
    /// them, so FK code generation declines for those parents).
    pub fk_unmodelled_parents: Vec<String>,
    /// Subqueries area: the views of the schema (`TABTYP_VIEW` tables),
    /// whose names are also listed in `unported` so that statements other
    /// than SELECT keep refusing them.
    pub views: Vec<VmView>,
    // -- schema-shapes area (attached / TEMP databases) --
    /// The database index of this schema (`sqlite3SchemaToIndex`): 0 main,
    /// 1 TEMP, 2.. the attached databases. Every table carries it too.
    pub i_db: i32,
    /// The names of every trigger of this (TEMP) schema, in
    /// `sqlite_temp_schema` order: the insertion order of its `trigHash`,
    /// whose iteration order `sqlite3TriggerList` merges the TEMP triggers
    /// on a table of another database in.
    pub cross_triggers: Vec<String>,
    // -- virtual-table area (vtab.c) --
    /// The virtual tables of the schema whose module the VM implements,
    /// connected (`sqlite3VtabCallConnect`). Their names are also listed in
    /// `unported`, so that only the statements that handle virtual tables
    /// find them ([`crate::vm::codegen::vtab::sqlite3_locate_vtab`]).
    pub vtabs: Vec<Rc<Table>>,
    // -- text encoding (field appended at the end) --
    /// `ENC(db)` (`SQLITE_UTF8` = 1, `SQLITE_UTF16LE` = 2,
    /// `SQLITE_UTF16BE` = 3): the main database's text encoding, which
    /// every attached database shares.
    pub enc: u8,
    /// `iGeneration`: how many times the connection reloaded this schema
    /// from scratch (an ALTER TABLE, a VACUUM), the P4 of the programs'
    /// `OP_Transaction`. Stamped by the connection ([`with_generation`]).
    ///
    /// [`with_generation`]: VmSchema::with_generation
    pub generation: u32,
    // -- registered modules (field appended at the end) --
    /// The virtual tables of the schema the VM could not connect at load
    /// time: their module is none of the VM's own (it may be registered on
    /// the connection, `VmSchema::with_app_vtabs`), or its constructor
    /// failed.
    pub vtab_unconnected: Vec<UnconnectedVtab>,
    // -- corrupt schema text (fields appended at the end) --
    /// `corruptSchema`: the error of the first `sqlite_schema` row (in
    /// rowid order) whose SQL text does not prepare — `malformed database
    /// schema (NAME) - near "X": syntax error`. Every statement that reads
    /// the schema fails with it ([`VmSchema::check_loaded`]) unless
    /// `SQLITE_NoSchemaError` is set.
    pub corrupt: Option<String>,
    /// Lower-cased names of the objects left out of this schema because
    /// their SQL text does not prepare (the partial schema
    /// `SQLITE_NoSchemaError` loads lacks them).
    pub corrupt_objects: Vec<String>,
    /// The corrupt schema was loaded anyway under `SQLITE_NoSchemaError`
    /// (`DB_SchemaLoaded`): it stands until the next reload, whatever the
    /// flag says afterwards.
    pub corrupt_accepted: core::cell::Cell<bool>,
}

/// A virtual table of the schema without a connected instance.
#[derive(Debug, Clone)]
pub struct UnconnectedVtab {
    /// `zName`.
    pub name: String,
    /// `azArg[0]`: the module name.
    pub module: String,
    /// The module arguments.
    pub args: Vec<String>,
    /// The constructor's error, when the module exists but failed.
    pub err: Option<String>,
}

impl VmSchema {
    /// The unconnected virtual table `name`, if it is one.
    pub fn unconnected_vtab(&self, name: &str) -> Option<&UnconnectedVtab> {
        self.vtab_unconnected
            .iter()
            .find(|v| v.name.eq_ignore_ascii_case(name))
    }

    /// The error `sqlite3VtabCallConnect` reports for the unconnected
    /// virtual table `v`: `no such module: %s`, or the constructor's.
    pub fn vtab_connect_error(v: &UnconnectedVtab) -> String {
        match &v.err {
            Some(e) => e.clone(),
            None => alloc::format!("no such module: {}", v.module),
        }
    }

    /// This schema with the virtual tables of the modules registered on the
    /// connection (`mods`, `db->aModule`) connected.
    pub(crate) fn with_app_vtabs(
        self: &Rc<Self>,
        mods: &crate::vtab::vm_app::AppModules,
    ) -> Rc<VmSchema> {
        if !self
            .vtab_unconnected
            .iter()
            .any(|v| v.err.is_none() && mods.find(&v.module).is_some())
        {
            return Rc::clone(self);
        }
        let mut s = (**self).clone();
        let i_db = self.i_db;
        let mut left = Vec::new();
        for mut v in core::mem::take(&mut s.vtab_unconnected) {
            if v.err.is_some() {
                left.push(v);
                continue;
            }
            match crate::vtab::vm_app::app_vtab_connect(mods, &v.name, &v.module, &v.args, i_db) {
                Ok(Some(t)) => s.vtabs.push(Rc::new(t)),
                Ok(None) => left.push(v),
                Err(e) => {
                    v.err = Some(crate::vm::codegen::vtab::constructor_error(&v.name, e));
                    left.push(v);
                }
            }
        }
        s.vtab_unconnected = left;
        Rc::new(s)
    }

    /// This schema at generation `g` (`iGeneration`).
    pub fn with_generation(self: &Rc<Self>, g: u32) -> Rc<VmSchema> {
        if self.generation == g {
            return Rc::clone(self);
        }
        let mut s = (**self).clone();
        s.generation = g;
        Rc::new(s)
    }
}

/// A view (`Table` with `eTabType == TABTYP_VIEW`, `u.view.pSelect`),
/// subqueries area.
#[derive(Debug, Clone)]
pub struct VmView {
    /// `zName`.
    pub name: String,
    /// The `CREATE VIEW name(cols)` column list (`pCheck` of a view).
    pub columns: Vec<String>,
    /// `u.view.pSelect`, as parsed.
    pub select: Rc<ast::Select>,
    // DML on views (appended field):
    /// A trigger of this schema is attached to the view (`pTab->pTrigger`):
    /// an INSTEAD OF trigger may make it writable.
    pub has_triggers: bool,
}

impl VmSchema {
    /// The view named `name` (subqueries area).
    pub fn find_view(&self, name: &str) -> Option<&VmView> {
        self.views
            .iter()
            .find(|v| v.name.eq_ignore_ascii_case(name))
    }
}

impl VmSchema {
    /// The memoized VM schema of `schema`.
    pub fn of(schema: &Schema, cookie: u32) -> Result<Rc<VmSchema>> {
        // Keyed by the cookie too: the programs' OP_Transaction checks it
        // against the pager's header, which can move under an unchanged
        // catalog (a reload done at a read-transaction start, before the
        // header is refreshed by the next write lock).
        schema.memo(&alloc::format!("vm:schema:{cookie}"), || {
            let s = build_schema(schema, cookie, 0)?;
            s.restore_no_query(schema);
            Ok(s)
        })
    }

    /// The memo key of the indexes deactivated for a missing collating
    /// sequence that outlive a [`Schema::clear_memo`] (see
    /// [`carry_no_query`](Self::carry_no_query)).
    const NO_QUERY: &'static str = "vm:noquery";

    /// Keep the `bNoQuery` marks of the memoized VM schemas of `schema`
    /// across the [`Schema::clear_memo`] the caller is about to make: in
    /// SQLite only a schema reload re-activates an index deactivated for a
    /// missing collating sequence (sqlite3KeyInfoOfIndex), registering the
    /// sequence later does not. Returns the marks for
    /// [`set_no_query`](Self::set_no_query).
    pub fn carry_no_query(schema: &Schema) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = schema
            .memo_get::<Vec<(String, String)>>(Self::NO_QUERY)
            .map(|v| (*v).clone())
            .unwrap_or_default();
        for s in schema.memo_values::<VmSchema>("vm:schema:") {
            for t in &s.tables {
                for ix in t.p_index.iter().filter(|ix| ix.b_no_query.get()) {
                    let k = (t.name.clone(), ix.name.clone());
                    if !out.contains(&k) {
                        out.push(k);
                    }
                }
            }
        }
        out
    }

    /// Record the marks [`carry_no_query`](Self::carry_no_query) returned
    /// on the (cleared) memo of `schema`, for the next VM schema built.
    pub fn set_no_query(schema: &Schema, marks: Vec<(String, String)>) {
        if !marks.is_empty() {
            let _ = schema.memo(Self::NO_QUERY, || Ok(marks));
        }
    }

    /// Re-apply the carried `bNoQuery` marks of `schema` to this freshly
    /// built VM schema.
    fn restore_no_query(&self, schema: &Schema) {
        let Some(marks) = schema.memo_get::<Vec<(String, String)>>(Self::NO_QUERY) else {
            return;
        };
        for t in &self.tables {
            for ix in &t.p_index {
                if marks.iter().any(|(tn, xn)| {
                    tn.eq_ignore_ascii_case(&t.name) && xn.eq_ignore_ascii_case(&ix.name)
                }) {
                    ix.b_no_query.set(true);
                }
            }
        }
    }

    /// [`of`](Self::of) for database `i_db` (`db->aDb[i_db].pSchema`): every
    /// table carries `i_db`.
    pub fn of_db(schema: &Schema, cookie: u32, i_db: i32) -> Result<Rc<VmSchema>> {
        if i_db == 0 {
            return Self::of(schema, cookie);
        }
        schema.memo(&alloc::format!("vm:schema:{cookie}:{i_db}"), || {
            let mut s = build_schema(schema, cookie, i_db)?;
            s.i_db = i_db;
            for t in &mut s.tables {
                Rc::make_mut(t).i_db = i_db;
            }
            // Trigger identities are unique across the databases.
            for t in &mut s.triggers {
                let t = Rc::make_mut(t);
                t.i_db = i_db;
                t.token += (i_db as usize) << 20;
            }
            // The TEMP trigger hash's keys, in insertion order.
            if i_db == 1 {
                s.cross_triggers = schema
                    .objects()
                    .iter()
                    .filter(|o| o.obj_type == ObjectType::Trigger)
                    .map(|o| o.name.clone())
                    .collect();
            }
            s.restore_no_query(schema);
            Ok(s)
        })
    }

    /// An empty schema for database `i_db` (an unopened TEMP database).
    pub fn empty(i_db: i32) -> Rc<VmSchema> {
        Rc::new(VmSchema {
            i_db,
            ..VmSchema::default()
        })
    }

    /// The virtual table named `name` (virtual-table area).
    pub fn find_vtab(&self, name: &str) -> Option<&Rc<Table>> {
        self.vtabs
            .iter()
            .find(|t| t.name.eq_ignore_ascii_case(name))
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

/// The memo key of the virtual tables a reload carried over
/// ([`VmSchema::carry_vtabs`]).
const CARRIED_VTABS: &str = "vm:carried-vtabs";

/// The memo key of a catalog's [`LiveVtabs`].
const LIVE_VTABS: &str = "vm:live-vtabs";

/// The connected virtual tables of a database as the connection runs them
/// (the `VTable` of each `Table` in `db->aDb[i].pSchema`), for a module
/// that addresses another table's live instance (`fts5vocab` finds its
/// FTS5 table through `sqlite3Fts5TableFromCsrid`): the instances the
/// latest [`VmSchema`] build of the catalog connected or carried over,
/// held weakly. Shared by a catalog and the re-reads it is carried to.
#[derive(Debug, Default, Clone)]
pub struct LiveVtabs(Rc<core::cell::RefCell<Vec<LiveVtab>>>);

/// One entry of [`LiveVtabs`]: `(i_db, name, table)`.
type LiveVtab = (i32, String, alloc::rc::Weak<Table>);

impl LiveVtabs {
    /// The live virtual tables of catalog `schema`.
    pub fn of(schema: &Schema) -> LiveVtabs {
        schema
            .memo(LIVE_VTABS, || Ok(LiveVtabs::default()))
            .map(|l| (*l).clone())
            .unwrap_or_default()
    }

    /// Record `t` as the live instance of its table.
    fn set(&self, t: &Rc<Table>) {
        let mut v = self.0.borrow_mut();
        v.retain(|(d, n, w)| {
            w.strong_count() > 0 && !(*d == t.i_db && n.eq_ignore_ascii_case(&t.name))
        });
        v.push((t.i_db, t.name.clone(), Rc::downgrade(t)));
    }

    /// The live instance of virtual table `name` of database `i_db`.
    pub fn find(&self, i_db: i32, name: &str) -> Option<Rc<Table>> {
        self.0
            .borrow()
            .iter()
            .find(|(d, n, _)| *d == i_db && n.eq_ignore_ascii_case(name))
            .and_then(|(_, _, w)| w.upgrade())
    }
}

/// The connected virtual tables of a catalog a statement of the connection
/// replaced, by database: `(i_db, name, CREATE VIRTUAL TABLE text, table)`.
#[derive(Debug, Default)]
struct CarriedVtabs(Vec<(i32, String, String, Rc<Table>)>);

impl VmSchema {
    /// `fresh`, a re-read of `old` at a transaction boundary (a COMMIT):
    /// when it is the very catalog, its virtual tables stay connected
    /// ([`carry_vtabs`](Self::carry_vtabs)).
    pub fn reread(old: &Schema, fresh: Schema) -> Schema {
        if fresh.objects() == old.objects() {
            Self::carry_vtabs(old, &fresh);
        }
        fresh
    }

    /// Carry the connected virtual tables of `old` over to `new`, the
    /// catalog a schema change of this connection re-read: SQLite keeps a
    /// table's `VTable` list across DDL that leaves the table alone (it is
    /// disconnected only when the table itself is dropped or the whole
    /// schema is reset), so a table whose `CREATE VIRTUAL TABLE` text is
    /// unchanged keeps its instance — and what it learned when it connected
    /// (an FTS4 table's content-table columns) — instead of reconnecting.
    pub fn carry_vtabs(old: &Schema, new: &Schema) {
        let sql_of = |name: &str| {
            old.objects()
                .iter()
                .find(|o| o.obj_type == ObjectType::Table && o.name.eq_ignore_ascii_case(name))
                .and_then(|o| o.sql.clone())
        };
        let mut out: Vec<(i32, String, String, Rc<Table>)> = Vec::new();
        for s in old.memo_values::<VmSchema>("vm:schema:") {
            for t in &s.vtabs {
                if out
                    .iter()
                    .any(|(d, n, _, _)| *d == t.i_db && n.eq_ignore_ascii_case(&t.name))
                {
                    continue;
                }
                if let Some(sql) = sql_of(&t.name) {
                    out.push((t.i_db, t.name.clone(), sql, Rc::clone(t)));
                }
            }
        }
        // A catalog no statement compiled against passes its own carry on.
        if let Some(c) = old.memo_get::<CarriedVtabs>(CARRIED_VTABS) {
            for (d, n, sql, t) in &c.0 {
                if !out
                    .iter()
                    .any(|(d2, n2, _, _)| d2 == d && n2.eq_ignore_ascii_case(n))
                {
                    out.push((*d, n.clone(), sql.clone(), Rc::clone(t)));
                }
            }
        }
        if !out.is_empty() {
            let _ = new.memo(CARRIED_VTABS, || Ok(CarriedVtabs(out)));
        }
        if let Some(l) = old.memo_get::<LiveVtabs>(LIVE_VTABS) {
            let _ = new.memo(LIVE_VTABS, || Ok((*l).clone()));
        }
        // An index deactivated for a missing collating sequence stays so
        // across DDL that leaves it alone (SQLite parses only the new
        // schema entries).
        let idx_sql = |s: &Schema, name: &str| {
            s.objects()
                .iter()
                .find(|o| o.obj_type == ObjectType::Index && o.name.eq_ignore_ascii_case(name))
                .and_then(|o| o.sql.clone())
        };
        let marks: Vec<(String, String)> = Self::carry_no_query(old)
            .into_iter()
            .filter(|(_, ix)| {
                let was = idx_sql(old, ix);
                was.is_some() && was == idx_sql(new, ix)
            })
            .collect();
        Self::set_no_query(new, marks);
    }
}

/// The instance [`VmSchema::carry_vtabs`] carried over for virtual table
/// `name` of database `i_db`, still created by `sql`.
fn carried_vtab(schema: &Schema, i_db: i32, name: &str, sql: &str) -> Option<Rc<Table>> {
    let c = schema.memo_get::<CarriedVtabs>(CARRIED_VTABS)?;
    c.0.iter()
        .find(|(d, n, z, _)| *d == i_db && n.eq_ignore_ascii_case(name) && z == sql)
        .map(|(_, _, _, t)| Rc::clone(t))
}

/// Build all tables of `schema` (the `sqlite3InitCallback` loop). A table or
/// index whose definition this port cannot model yet is recorded as
/// unsupported by omission: code generation then reports `Unsupported` for
/// statements that touch it.
fn build_schema(schema: &Schema, cookie: u32, i_db: i32) -> Result<VmSchema> {
    let mut tables: Vec<Table> = Vec::new();
    let mut broken: Vec<String> = Vec::new();
    let mut views: Vec<VmView> = Vec::new();
    let mut fk_unmodelled_parents: Vec<String> = Vec::new();
    let mut vtabs: Vec<Rc<Table>> = Vec::new();
    let mut vtab_unconnected: Vec<UnconnectedVtab> = Vec::new();
    let mut corrupt = Corrupt::default();
    // `no such table: DB.X` as `sqlite3LocateTable` words it while the
    // schema of `i_db` loads (the name of an attached database is not
    // known here: its message keeps no detail).
    let no_such_table = |x: &str| match i_db {
        0 => Some(format!("no such table: main.{x}")),
        1 => Some(format!("no such table: temp.{x}")),
        _ => None,
    };
    for obj in schema.objects() {
        // `sqlite3InitCallback`: only a CREATE statement is prepared; any
        // other text is corrupt.
        let stmt = match &obj.sql {
            Some(sql) if !sql.is_empty() => {
                let b = sql.as_bytes();
                if b.len() < 2
                    || !b[0].eq_ignore_ascii_case(&b'c')
                    || !b[1].eq_ignore_ascii_case(&b'r')
                {
                    corrupt.add(&obj.name, None);
                    continue;
                }
                match schema.parse_sql(sql) {
                    Ok(stmt) => Some(stmt),
                    Err(e) => {
                        // `zEnd[0]`: text after the first statement is
                        // corrupt with no detail.
                        let extra = match &e {
                            Error::Parse(m) if m == "expected a single statement" => None,
                            e => Some(String::from(e.message())),
                        };
                        corrupt.add(&obj.name, extra);
                        continue;
                    }
                }
            }
            _ => None,
        };
        match obj.obj_type {
            ObjectType::Table => {
                let (Some(sql), Some(stmt)) = (&obj.sql, stmt) else {
                    continue;
                };
                if let Statement::CreateTable(ct) = &*stmt {
                    match build_table(ct, obj.rootpage, &mut Vec::new(), None, SQLITE_MAX_COLUMN) {
                        Ok(t) => tables.push(t),
                        // A definition SQLite rejects: the table is not
                        // loaded.
                        Err(TableError::Parse(m) | TableError::End(m)) => {
                            corrupt.add(&obj.name, Some(m));
                        }
                        Err(TableError::FkOneColumn(col, n)) => {
                            let extra = crate::vm::codegen::ddl::references_token(sql, n).map(
                                |(raw, _)| {
                                    format!(
                                        "foreign key on {col} should reference only one column of table {raw}"
                                    )
                                },
                            );
                            corrupt.add(&obj.name, extra);
                        }
                        Err(TableError::Unmodelled) => {
                            broken.push(obj.name.to_ascii_lowercase());
                            fk_unmodelled_parents.extend(ast_fk_parents(ct));
                        }
                    }
                } else {
                    // A virtual table: modelled (connected) when the VM
                    // implements its module, and kept out of `tables`.
                    if let Statement::CreateVirtualTable(cvt) = &*stmt {
                        if let Some(t) = carried_vtab(schema, i_db, &obj.name, sql) {
                            vtabs.push(t);
                            broken.push(obj.name.to_ascii_lowercase());
                            continue;
                        }
                        match crate::vm::codegen::vtab::sqlite3_vtab_connect_in(
                            &obj.name,
                            &cvt.module,
                            &cvt.args,
                            i_db,
                            Some(schema),
                        ) {
                            Ok(Some(t)) => vtabs.push(Rc::new(t)),
                            r => vtab_unconnected.push(UnconnectedVtab {
                                name: obj.name.clone(),
                                module: cvt.module.clone(),
                                args: cvt.args.clone(),
                                err: r.err().map(|e| {
                                    crate::vm::codegen::vtab::constructor_error(&obj.name, e)
                                }),
                            }),
                        }
                    }
                    broken.push(obj.name.to_ascii_lowercase());
                }
            }
            ObjectType::Index => {
                // (`sqlite3CreateIndex` indexes the table its text names.)
                let tname = match stmt.as_deref() {
                    Some(Statement::CreateIndex(ci)) => ci.table.to_ascii_lowercase(),
                    _ => obj.tbl_name.to_ascii_lowercase(),
                };
                let Some(t) = tables
                    .iter_mut()
                    .find(|t| t.name.eq_ignore_ascii_case(&tname))
                else {
                    // The index of a table that is not loaded: corrupt
                    // unless the table exists unmodelled.
                    if let Some(Statement::CreateIndex(ci)) = stmt.as_deref()
                        && !broken.contains(&tname)
                    {
                        corrupt.add(&obj.name, no_such_table(&ci.table));
                    }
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
                    Some(_) => {
                        if let Some(Statement::CreateIndex(ci)) = stmt.as_deref() {
                            match create_index_from_ast(t, ci, obj.rootpage) {
                                Some(ix) => link_index(t, ix),
                                None => broken.push(tname.clone()),
                            }
                        }
                    }
                }
            }
            // Triggers/FK area: triggers are built once every table is.
            // (A trigger of `main` or an attached database on a table that
            // is not there is corrupt; a TEMP one is an orphan.)
            ObjectType::Trigger => {
                if let Some(Statement::CreateTrigger(ct)) = stmt.as_deref()
                    && i_db != 1
                    && !tables
                        .iter()
                        .any(|t| t.name.eq_ignore_ascii_case(&ct.table))
                    && !broken.contains(&ct.table.to_ascii_lowercase())
                    && !views.iter().any(|v| v.name.eq_ignore_ascii_case(&ct.table))
                {
                    corrupt.add(&obj.name, no_such_table(&ct.table));
                }
            }
            ObjectType::View => {
                // Subqueries area: SELECT expands views.
                if let Some(stmt) = stmt
                    && let Statement::CreateView(cv) = &*stmt
                {
                    broken.push(obj.name.to_ascii_lowercase());
                    views.push(VmView {
                        name: obj.name.clone(),
                        columns: cv.columns.clone(),
                        select: Rc::new((*cv.select).clone()),
                        has_triggers: schema.objects().iter().any(|o| {
                            o.obj_type == ObjectType::Trigger
                                && o.tbl_name.eq_ignore_ascii_case(&obj.name)
                        }),
                    });
                }
            }
        }
    }
    let live = LiveVtabs::of(schema);
    for t in &vtabs {
        live.set(t);
    }
    // Triggers/FK area: the parents keyed by a child dropped here.
    for t in &tables {
        if broken.contains(&t.name.to_ascii_lowercase()) {
            fk_unmodelled_parents.extend(t.p_fkey.iter().map(|k| k.z_to.to_ascii_lowercase()));
        }
    }
    tables.retain(|t| !broken.contains(&t.name.to_ascii_lowercase()));
    let has_stat = tables.iter().any(|t| {
        t.name.eq_ignore_ascii_case("sqlite_stat1") || t.name.eq_ignore_ascii_case("sqlite_stat4")
    });
    // Triggers/FK area: the triggers of the modelled tables.
    let triggers = build_triggers(schema, &tables, i_db == 1);
    Ok(VmSchema {
        tables: tables.into_iter().map(Rc::new).collect(),
        schema_cookie: cookie,
        unported: broken,
        has_stat,
        stat1_loaded: false,
        views,
        triggers,
        fk_unmodelled_parents,
        i_db: 0,
        cross_triggers: Vec::new(),
        vtabs,
        enc: schema.text_enc(),
        generation: 0,
        vtab_unconnected,
        corrupt: corrupt.first,
        corrupt_objects: corrupt.names,
        corrupt_accepted: core::cell::Cell::new(false),
    })
}

/// The `corruptSchema` calls of `sqlite3InitCallback`: the message of the
/// first (later ones never overwrite it) and the names of every object
/// left out of the schema.
#[derive(Default)]
struct Corrupt {
    first: Option<String>,
    names: Vec<String>,
}

impl Corrupt {
    /// `corruptSchema(pData, argv, zExtra)` for object `name`.
    fn add(&mut self, name: &str, extra: Option<String>) {
        self.names.push(name.to_ascii_lowercase());
        if self.first.is_none() {
            let mut z = format!("malformed database schema ({name})");
            if let Some(x) = extra.filter(|x| !x.is_empty()) {
                z.push_str(" - ");
                z.push_str(&x);
            }
            self.first = Some(z);
        }
    }
}

impl VmSchema {
    /// `sqlite3ReadSchema` of a schema whose text is corrupt
    /// ([`VmSchema::corrupt`]): the error every statement fails with,
    /// unless `no_schema_error` (`SQLITE_NoSchemaError`, set by
    /// `PRAGMA writable_schema = ON`) loads the partial schema, which then
    /// stands until the next reload.
    pub fn check_loaded(&self, no_schema_error: bool) -> Result<()> {
        match &self.corrupt {
            Some(m) if !self.corrupt_accepted.get() => {
                if no_schema_error {
                    self.corrupt_accepted.set(true);
                    Ok(())
                } else {
                    Err(Error::Corrupt(m.clone()))
                }
            }
            _ => Ok(()),
        }
    }

    /// Whether `name` is an object left out of this schema because its SQL
    /// text is corrupt.
    pub fn is_corrupt_object(&self, name: &str) -> bool {
        self.corrupt_objects
            .iter()
            .any(|n| n.eq_ignore_ascii_case(name))
    }
}

/// Link `ix` into `t.pIndex` the way the tail of `sqlite3CreateIndex` does:
/// at the head of the list, except that a REPLACE index goes after the last
/// non-REPLACE index (REPLACE indexes stay at the end of the list).
fn link_index(t: &mut Table, ix: Index) {
    t.p_index.insert(0, Rc::new(ix));
    reorder_replace(t);
}

/// `sqlite3StartTable` + `sqlite3AddColumn` + constraints + `sqlite3EndTable`
/// for a `CREATE TABLE` read from the schema. `None` for shapes not modelled
/// (AS SELECT) or definitions SQLite itself would reject.
pub(crate) fn start_table(ct: &ast::CreateTable, tnum: u32) -> Option<Table> {
    build_table(ct, tnum, &mut Vec::new(), None, SQLITE_MAX_COLUMN).ok()
}

/// One implied UNIQUE / PRIMARY KEY index of a `CREATE TABLE`, in parse
/// order (`sqlite3CreateIndex` with no table name): its name, the names of
/// its columns, and whether it was created (`false`: merged into an
/// earlier index with the same columns, or the PRIMARY KEY index
/// `convertToWithoutRowidTable` makes of an INTEGER PRIMARY KEY, which
/// emits no code).
pub(crate) type ImpliedIndex = (String, Vec<String>, bool);

/// `SQLITE_MAX_COLUMN`: the default `SQLITE_LIMIT_COLUMN`.
pub(crate) const SQLITE_MAX_COLUMN: usize = 2000;

/// Why [`build_table`] built no table: the error SQLite reports for the
/// definition, by the phase of the parse that raises it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TableError {
    /// A parse action (`sqlite3AddColumn`, `sqlite3AddPrimaryKey`,
    /// `sqlite3CreateIndex`, …): `sqlite3ErrorMsg` with no source position
    /// (`no such column: X` is located by the caller).
    Parse(String),
    /// `foreign key on COL should reference only one column of table %T`:
    /// the column and the ordinal of the `REFERENCES` clause whose table
    /// token `%T` prints (and records the error offset of).
    FkOneColumn(String, usize),
    /// `sqlite3EndTable` (STRICT datatypes, WITHOUT ROWID rules, the
    /// generated-column count).
    End(String),
    /// A shape not modelled (`AS SELECT`).
    Unmodelled,
}

/// The canonical spelling of the standard type `z` (`sqlite3StdType`).
pub(crate) fn std_type_name(z: &str) -> Option<&'static str> {
    ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"]
        .into_iter()
        .find(|k| z.eq_ignore_ascii_case(k))
}

impl Column {
    /// `pCol->eCType != COLTYPE_CUSTOM`: the declared type is one of the
    /// standard (STRICT) types, rather than a custom one (COLFLAG_HASTYPE)
    /// or none.
    pub fn std_type(&self) -> Option<&'static str> {
        if self.col_flags & COLFLAG_HASTYPE != 0 {
            return None;
        }
        self.z_type.as_deref().and_then(std_type_name)
    }
}

/// `sqlite3ExprIsConstantOrFunction(p, 0)` on a parsed `DEFAULT`
/// expression: no column reference, bound parameter, subquery or `RAISE`.
pub(crate) fn default_is_constant(e: &ast::Expr) -> bool {
    let mut ok = true;
    ast::walk_shallow(e, &mut |x| match x {
        ast::Expr::Column { .. }
        | ast::Expr::Parameter(_, _)
        | ast::Expr::Subquery(_)
        | ast::Expr::Exists { .. }
        | ast::Expr::InSelect { .. } => ok = false,
        ast::Expr::Function { name, .. } if name.eq_ignore_ascii_case("raise") => ok = false,
        // A window function is never constant.
        ast::Expr::Function { over: Some(_), .. } => ok = false,
        _ => {}
    });
    ok
}

/// The parse actions of `CREATE TABLE` (`sqlite3AddColumn`,
/// `sqlite3AddNotNull`, `sqlite3AddDefaultValue`, `sqlite3AddPrimaryKey`,
/// `sqlite3AddCheckConstraint`, `sqlite3AddCollateType`,
/// `sqlite3AddGenerated`, `sqlite3CreateForeignKey`, the implied
/// `sqlite3CreateIndex`es) in source order, then the checks and
/// conversions of `sqlite3EndTable` that precede its name resolution.
/// The first error stops the build, as it stops SQLite's parse.
/// `creating`: the statement is being compiled (not read back from the
/// schema, `db->init.busy`): an unknown collating sequence is an error
/// (sqlite3LocateCollSeq), and the "at least one non-generated column"
/// check is left to the caller (it follows the CHECK / generated-column
/// resolution).
/// `max_col`: `db->aLimit[SQLITE_LIMIT_COLUMN]`.
pub(crate) fn build_table(
    ct: &ast::CreateTable,
    tnum: u32,
    attempts: &mut Vec<ImpliedIndex>,
    creating: Option<&crate::vm::codegen::Parse>,
    max_col: usize,
) -> core::result::Result<Table, TableError> {
    use TableError::{End, Parse};
    if ct.as_select.is_some() {
        return Err(TableError::Unmodelled);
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
        p_fkey: Vec::new(),
        vtab: None,
    };
    // COLFLAG_UNIQUE: the columns given a column-level UNIQUE / PRIMARY KEY.
    let mut unique_cols: Vec<usize> = Vec::new();
    // The `fg.sortFlags` of the INTEGER PRIMARY KEY term (`iPkSortOrder`).
    let mut i_pk_sort_order = false;
    // The ordinal of the next `REFERENCES` clause.
    let mut n_ref = 0;
    for cd in &ct.columns {
        // sqlite3AddColumn
        if t.a_col.len() + 1 > max_col {
            return Err(Parse(format!("too many columns on {}", t.name)));
        }
        if t.column_index(&cd.name).is_some() {
            return Err(Parse(format!("duplicate column name: {}", cd.name)));
        }
        let (aff, sz) = match &cd.type_name {
            Some(ty) => sqlite3_affinity_type(ty),
            None => (SQLITE_AFF_BLOB, 1),
        };
        // A standard type is kept as its `eCType` (reported in its
        // canonical spelling); any other is a custom type, kept as written
        // (COLFLAG_HASTYPE).
        let std = cd
            .type_name
            .as_deref()
            .filter(|_| !cd.custom_type)
            .and_then(std_type_name);
        t.a_col.push(Column {
            name: cd.name.clone(),
            z_type: match std {
                Some(z) => Some(String::from(z)),
                None => cd.type_name.clone(),
            },
            affinity: aff,
            sz_est: sz,
            not_null: OE_NONE,
            col_flags: if cd.type_name.is_some() && std.is_none() {
                COLFLAG_HASTYPE
            } else {
                0
            },
            z_coll: None,
            default: None,
            generated: None,
            default_text: None,
        });
        let i = t.a_col.len() - 1;
        // `iDflt > 0`: a DEFAULT or generated expression was attached.
        let mut has_expr = false;
        for c in &cd.constraints {
            match c {
                ColumnConstraint::PrimaryKey {
                    descending,
                    autoincrement,
                    on_conflict,
                } => {
                    let cols = [(cd.name.clone(), *descending)];
                    add_primary_key(
                        &mut t,
                        &cols,
                        &[],
                        true,
                        *on_conflict,
                        *autoincrement,
                        *descending,
                        attempts,
                        &mut i_pk_sort_order,
                    )?;
                    unique_cols.push(i);
                }
                ColumnConstraint::NotNull(oc) => {
                    // sqlite3AddNotNull
                    t.a_col[i].not_null = on_error_code(*oc);
                    t.tab_flags |= TF_HAS_NOT_NULL;
                    if unique_cols.contains(&i) {
                        for ix in t.p_index.iter_mut() {
                            if ix.ai_column.first() == Some(&(i as i16)) {
                                Rc::make_mut(ix).uniq_not_null = true;
                            }
                        }
                    }
                }
                ColumnConstraint::Unique(oc) => {
                    let cols = [(cd.name.clone(), false)];
                    create_implied_index(
                        &mut t,
                        &cols,
                        &[],
                        on_error_code(*oc),
                        SQLITE_IDXTYPE_UNIQUE,
                        attempts,
                    )?;
                    unique_cols.push(i);
                }
                ColumnConstraint::Default(e, text) => {
                    // sqlite3AddDefaultValue
                    if !default_is_constant(e) {
                        return Err(Parse(format!(
                            "default value of column [{}] is not constant",
                            cd.name
                        )));
                    }
                    if t.a_col[i].col_flags & COLFLAG_GENERATED != 0 {
                        return Err(Parse(String::from(
                            "cannot use DEFAULT on a generated column",
                        )));
                    }
                    t.a_col[i].default = Some(e.clone());
                    t.a_col[i].default_text = text.clone();
                    has_expr = true;
                }
                ColumnConstraint::Collate(z) => {
                    // sqlite3AddCollateType
                    if let Some(p) = creating
                        && p.locate_coll_seq(z).is_none()
                    {
                        return Err(Parse(format!("no such collation sequence: {z}")));
                    }
                    t.a_col[i].z_coll = Some(z.clone());
                    t.a_col[i].col_flags |= COLFLAG_HASCOLL;
                    // `<name> PRIMARY KEY COLLATE <type>`: the index made
                    // before the collation was known takes it.
                    for ix in t.p_index.iter_mut() {
                        if ix.ai_column.first() == Some(&(i as i16)) {
                            Rc::make_mut(ix).az_coll[0] = Some(z.clone());
                        }
                    }
                }
                ColumnConstraint::Check(e, label) => {
                    t.checks.push(e.clone());
                    t.check_names.push(label.clone().unwrap_or_default());
                }
                ColumnConstraint::References(fk) => {
                    // sqlite3CreateForeignKey (pFromCol == 0)
                    if fk.ref_columns.len() > 1 {
                        return Err(TableError::FkOneColumn(cd.name.clone(), n_ref));
                    }
                    n_ref += 1;
                    t.has_fkeys = true;
                    // Prepended to pFKey; it keys on this column.
                    let mut k = fkey_from_ast(fk, &t.name);
                    if k.child_cols.is_empty() {
                        k.child_cols.push(cd.name.clone());
                    }
                    t.p_fkey.insert(0, Rc::new(k));
                }
                ColumnConstraint::Generated { expr, stored } => {
                    // sqlite3AddGenerated
                    if has_expr {
                        return Err(Parse(format!("error in generated column \"{}\"", cd.name)));
                    }
                    let e_type = if *stored {
                        COLFLAG_STORED
                    } else {
                        COLFLAG_VIRTUAL
                    };
                    let col = &mut t.a_col[i];
                    col.col_flags |= e_type;
                    t.tab_flags |= e_type as u32;
                    if col.col_flags & COLFLAG_PRIMKEY != 0 {
                        return Err(Parse(String::from(
                            "generated columns cannot be part of the PRIMARY KEY",
                        )));
                    }
                    col.generated = Some(expr.clone());
                    has_expr = true;
                }
            }
        }
    }
    for (k, c) in ct.constraints.iter().enumerate() {
        // The explicit COLLATE of each key term.
        let colls = ct.key_collations.get(k).map_or(&[][..], Vec::as_slice);
        let n_attempts = attempts.len();
        match c {
            TableConstraint::PrimaryKey(cols, oc) => add_primary_key(
                &mut t,
                cols,
                colls,
                false,
                *oc,
                false,
                false,
                attempts,
                &mut i_pk_sort_order,
            )?,
            TableConstraint::Unique(cols, oc) => create_implied_index(
                &mut t,
                cols,
                colls,
                on_error_code(*oc),
                SQLITE_IDXTYPE_UNIQUE,
                attempts,
            )?,
            TableConstraint::Check(_, _) | TableConstraint::ForeignKey(_) => {}
        }
        // sqlite3CreateIndex (an implied index was made, not an INTEGER
        // PRIMARY KEY): each explicit collation must exist.
        if attempts.len() > n_attempts
            && let Some(p) = creating
            && let Some(z) = colls
                .iter()
                .flatten()
                .find(|z| p.locate_coll_seq(z).is_none())
        {
            return Err(Parse(format!("no such collation sequence: {z}")));
        }
        match c {
            TableConstraint::PrimaryKey(..) | TableConstraint::Unique(..) => {}
            TableConstraint::Check(e, label) => {
                t.checks.push(e.clone());
                t.check_names.push(label.clone().unwrap_or_default());
            }
            TableConstraint::ForeignKey(fk) => {
                // sqlite3CreateForeignKey
                if !fk.ref_columns.is_empty() && fk.ref_columns.len() != fk.columns.len() {
                    return Err(Parse(String::from(
                        "number of columns in foreign key does not match the number of \
                         columns in the referenced table",
                    )));
                }
                if let Some(z) = fk.columns.iter().find(|z| t.column_index(z).is_none()) {
                    return Err(Parse(format!(
                        "unknown column \"{z}\" in foreign key definition"
                    )));
                }
                t.has_fkeys = true;
                t.p_fkey.insert(0, Rc::new(fkey_from_ast(fk, &t.name)));
            }
        }
    }
    // sqlite3EndTable: STRICT tables. Every column needs a STRICT datatype;
    // ANY columns take BLOB affinity, and non-IPK PRIMARY KEY columns
    // become NOT NULL.
    if t.tab_flags & TF_STRICT != 0 {
        let ipk = t.i_pkey;
        let name = t.name.clone();
        for (ii, col) in t.a_col.iter_mut().enumerate() {
            match col.z_type.as_deref() {
                Some(_) if col.std_type().is_some() => {}
                Some(z) => {
                    return Err(End(format!(
                        "unknown datatype for {name}.{}: \"{z}\"",
                        col.name
                    )));
                }
                None => {
                    return Err(End(format!("missing datatype for {name}.{}", col.name)));
                }
            }
            if col
                .z_type
                .as_deref()
                .is_some_and(|z| z.eq_ignore_ascii_case("ANY"))
            {
                col.affinity = SQLITE_AFF_BLOB;
            }
            if col.col_flags & COLFLAG_PRIMKEY != 0 && ipk != ii as i16 && col.not_null == OE_NONE {
                col.not_null = OE_ABORT;
                t.tab_flags |= TF_HAS_NOT_NULL;
            }
        }
    }
    // sqlite3EndTable: WITHOUT ROWID tables.
    if ct.without_rowid {
        if t.tab_flags & TF_AUTOINCREMENT != 0 {
            return Err(End(String::from(
                "AUTOINCREMENT not allowed on WITHOUT ROWID tables",
            )));
        }
        if t.tab_flags & TF_HAS_PRIMARY_KEY == 0 {
            return Err(End(format!("PRIMARY KEY missing on table {}", t.name)));
        }
        t.tab_flags |= TF_WITHOUT_ROWID | TF_NO_VISIBLE_ROWID;
        convert_to_without_rowid_table(&mut t, i_pk_sort_order, attempts)
            .ok_or(TableError::Unmodelled)?;
    }
    // sqlite3EndTable: a table needs at least one non-generated column.
    if creating.is_none() && !has_non_generated_column(&t) {
        return Err(End(String::from(
            "must have at least one non-generated column",
        )));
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
    Ok(t)
}

/// The `nNG` count of `sqlite3EndTable`: whether a table with generated
/// columns keeps at least one ordinary column.
pub(crate) fn has_non_generated_column(t: &Table) -> bool {
    t.tab_flags & TF_HAS_GENERATED == 0
        || t.a_col.iter().any(|c| c.col_flags & COLFLAG_GENERATED == 0)
}

/// `sqlite3AddPrimaryKey`: `cols` are the key's columns (`column_level`:
/// the column just added, `pList == 0`), `sort_desc` the `sortOrder`
/// argument (a column constraint's `PRIMARY KEY DESC`).
#[allow(clippy::too_many_arguments)]
fn add_primary_key(
    t: &mut Table,
    cols: &[(String, bool)],
    colls: &[Option<String>],
    column_level: bool,
    oc: OnConflict,
    autoinc: bool,
    sort_desc: bool,
    attempts: &mut Vec<ImpliedIndex>,
    i_pk_sort_order: &mut bool,
) -> core::result::Result<(), TableError> {
    if t.tab_flags & TF_HAS_PRIMARY_KEY != 0 {
        return Err(TableError::Parse(format!(
            "table \"{}\" has more than one primary key",
            t.name
        )));
    }
    t.tab_flags |= TF_HAS_PRIMARY_KEY;
    let mut err: Option<String> = None;
    // makeColumnPartOfPrimaryKey
    let mut mark = |t: &mut Table, j: usize| {
        t.a_col[j].col_flags |= COLFLAG_PRIMKEY;
        if t.a_col[j].col_flags & COLFLAG_GENERATED != 0 {
            err = Some(String::from(
                "generated columns cannot be part of the PRIMARY KEY",
            ));
        }
    };
    let mut p_col: Option<usize> = None;
    if column_level {
        let j = t.a_col.len() - 1;
        mark(t, j);
        p_col = Some(j);
    } else {
        for (name, _) in cols {
            if let Some(j) = t.column_index(name) {
                mark(t, j);
                p_col = Some(j);
            }
        }
    }
    let is_int = cols.len() == 1
        && p_col.is_some_and(|j| {
            t.a_col[j]
                .z_type
                .as_deref()
                .is_some_and(|z| z.eq_ignore_ascii_case("INTEGER"))
        });
    if is_int && !sort_desc {
        t.i_pkey = p_col.map_or(-1, |j| j as i16);
        t.key_conf = on_error_code(oc);
        if autoinc {
            t.tab_flags |= TF_AUTOINCREMENT;
        }
        *i_pk_sort_order = cols[0].1;
    } else if autoinc {
        err = Some(String::from(
            "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY",
        ));
    } else if err.is_none() {
        create_implied_index(
            t,
            cols,
            colls,
            on_error_code(oc),
            SQLITE_IDXTYPE_PRIMARYKEY,
            attempts,
        )?;
    }
    match err {
        Some(m) => Err(TableError::Parse(m)),
        None => Ok(()),
    }
}

/// `sqlite3CreateIndex` with no table name: the implied index of a UNIQUE
/// or PRIMARY KEY constraint on the table under construction (its
/// columns resolved by `sqlite3ResolveSelfReference`), merged into an
/// earlier one with the same columns.
fn create_implied_index(
    t: &mut Table,
    cols: &[(String, bool)],
    colls: &[Option<String>],
    on_error: u8,
    idx_type: u8,
    attempts: &mut Vec<ImpliedIndex>,
) -> core::result::Result<(), TableError> {
    if let Some((z, _)) = cols.iter().find(|(z, _)| t.column_index(z).is_none()) {
        return Err(TableError::Parse(format!("no such column: {z}")));
    }
    let ix = autoindex(t, cols, colls, on_error, idx_type).ok_or(TableError::Unmodelled)?;
    record_attempt(t, ix, attempts)
}

/// `add_unique_index`, noting the attempt in `attempts`.
fn record_attempt(
    t: &mut Table,
    ix: Index,
    attempts: &mut Vec<ImpliedIndex>,
) -> core::result::Result<(), TableError> {
    let name = ix.name.clone();
    let cols = ix
        .ai_column
        .iter()
        .take(ix.n_key_col as usize)
        .map(|&c| {
            t.a_col
                .get(c as usize)
                .map_or_else(String::new, |c| c.name.clone())
        })
        .collect();
    let n = t.p_index.len();
    add_unique_index(t, ix).map_err(TableError::Parse)?;
    attempts.push((name, cols, t.p_index.len() > n));
    Ok(())
}

/// `isDupColumn`: whether one of the first `n_key` columns of `idx` is
/// column `i_col` of the WITHOUT ROWID primary key `pk`, with the same
/// collation.
fn is_dup_column(idx: &Index, n_key: usize, pk: &Index, i_col: usize) -> bool {
    let j = pk.ai_column[i_col];
    (0..n_key).any(|i| {
        idx.ai_column[i] == j && idx.coll_name(i).eq_ignore_ascii_case(pk.coll_name(i_col))
    })
}

/// `recomputeColumnsNotIndexed`.
fn recompute_columns_not_indexed(t: &Table, ix: &mut Index) {
    let mut m: u64 = 0;
    for &x in ix.ai_column.iter().rev() {
        if x >= 0 && t.a_col[x as usize].col_flags & COLFLAG_VIRTUAL == 0 && x < 63 {
            m |= 1u64 << x;
        }
    }
    ix.col_not_idxed = !m;
}

/// `convertToWithoutRowidTable`: the PRIMARY KEY index becomes the table
/// (it gets the table's root page and every stored column), and every other
/// index's rowid tail is replaced by the PRIMARY KEY columns.
fn convert_to_without_rowid_table(
    t: &mut Table,
    i_pk_sort_order: bool,
    attempts: &mut Vec<ImpliedIndex>,
) -> Option<()> {
    // Mark every PRIMARY KEY column as NOT NULL.
    for col in t.a_col.iter_mut() {
        if col.col_flags & COLFLAG_PRIMKEY != 0 && col.not_null == OE_NONE {
            col.not_null = OE_ABORT;
        }
    }
    t.tab_flags |= TF_HAS_NOT_NULL;
    // Locate the PRIMARY KEY index, or create it for an INTEGER PRIMARY KEY.
    if t.i_pkey >= 0 {
        let name = t.a_col[t.i_pkey as usize].name.clone();
        t.i_pkey = -1;
        let ix = autoindex(
            t,
            &[(name.clone(), i_pk_sort_order)],
            &[],
            t.key_conf,
            SQLITE_IDXTYPE_PRIMARYKEY,
        )?;
        // sqlite3CreateIndex is authorized but emits no code (the table
        // already has no rowid).
        attempts.push((ix.name.clone(), alloc::vec![name], false));
        add_unique_index(t, ix).ok()?;
    } else {
        let pk = t.p_index.iter_mut().find(|i| i.is_primary_key())?;
        let pk = Rc::make_mut(pk);
        // Remove all redundant columns from the PRIMARY KEY.
        let mut j = 1;
        for i in 1..pk.n_key_col as usize {
            if is_dup_column(pk, j, pk, i) {
                pk.n_column -= 1;
            } else {
                pk.az_coll[j] = pk.az_coll[i].clone();
                pk.a_sort_order[j] = pk.a_sort_order[i];
                pk.ai_column[j] = pk.ai_column[i];
                j += 1;
            }
        }
        pk.n_key_col = j as u16;
    }
    let tnum = t.tnum;
    let pk_pos = t.p_index.iter().position(|i| i.is_primary_key())?;
    {
        let pk = Rc::make_mut(&mut t.p_index[pk_pos]);
        pk.is_covering = true;
        pk.uniq_not_null = true;
        pk.n_column = pk.n_key_col;
        let n = pk.n_key_col as usize;
        pk.ai_column.truncate(n);
        pk.az_coll.truncate(n);
        pk.a_sort_order.truncate(n);
        pk.tnum = tnum;
    }
    let pk = (*t.p_index[pk_pos]).clone();
    let n_pk = pk.n_key_col as usize;
    // Replace the rowid tail of every other index with the PRIMARY KEY.
    for ix in t.p_index.iter_mut() {
        if ix.is_primary_key() {
            continue;
        }
        let ix = Rc::make_mut(ix);
        let n_key = ix.n_key_col as usize;
        ix.ai_column.truncate(n_key);
        ix.az_coll.truncate(n_key);
        ix.a_sort_order.truncate(n_key);
        for i in 0..n_pk {
            if !is_dup_column(ix, n_key, &pk, i) {
                ix.ai_column.push(pk.ai_column[i]);
                ix.az_coll.push(pk.az_coll[i].clone());
                // resizeIndexObject zero-fills aSortOrder (bAscKeyBug).
                ix.a_sort_order.push(0);
            }
        }
        ix.n_column = ix.ai_column.len() as u16;
    }
    // Add all table columns to the PRIMARY KEY index.
    let mut pk = (*t.p_index[pk_pos]).clone();
    for (i, col) in t.a_col.iter().enumerate() {
        if !pk.ai_column.contains(&(i as i16)) && col.col_flags & COLFLAG_VIRTUAL == 0 {
            pk.ai_column.push(i as i16);
            pk.az_coll.push(col.z_coll.clone());
            pk.a_sort_order.push(0);
        }
    }
    pk.n_column = pk.ai_column.len() as u16;
    recompute_columns_not_indexed(t, &mut pk);
    t.p_index[pk_pos] = Rc::new(pk);
    Some(())
}

/// The duplicate-UNIQUE check of `sqlite3CreateIndex` for constraint indexes,
/// then link the index.
fn add_unique_index(t: &mut Table, ix: Index) -> core::result::Result<(), String> {
    for existing in t.p_index.iter_mut() {
        if existing.n_key_col != ix.n_key_col {
            continue;
        }
        let same = (0..ix.n_key_col as usize).all(|k| {
            existing.ai_column[k] == ix.ai_column[k]
                && existing.coll_name(k).eq_ignore_ascii_case(ix.coll_name(k))
        });
        if same {
            // The parse tree has no OE_Default: an implied ON CONFLICT
            // ABORT stands for it.
            if existing.on_error != ix.on_error {
                if existing.on_error != OE_ABORT && ix.on_error != OE_ABORT {
                    return Err(String::from("conflicting ON CONFLICT clauses specified"));
                }
                if existing.on_error == OE_ABORT {
                    Rc::make_mut(existing).on_error = ix.on_error;
                }
            }
            if ix.idx_type == SQLITE_IDXTYPE_PRIMARYKEY {
                Rc::make_mut(existing).idx_type = ix.idx_type;
            }
            // exit_create_index: an index that just became REPLACE moves
            // after the non-REPLACE ones.
            reorder_replace(t);
            return Ok(());
        }
    }
    link_index(t, ix);
    Ok(())
}

/// The tail of `sqlite3CreateIndex` (`exit_create_index`): move the first
/// REPLACE index of `t.pIndex` past the non-REPLACE indexes after it.
fn reorder_replace(t: &mut Table) {
    if let Some(pos) = t.p_index.iter().position(|i| i.on_error == OE_REPLACE) {
        let mut j = pos;
        while j + 1 < t.p_index.len() && t.p_index[j + 1].on_error != OE_REPLACE {
            t.p_index.swap(j, j + 1);
            j += 1;
        }
    }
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
fn autoindex(
    t: &Table,
    cols: &[(String, bool)],
    colls: &[Option<String>],
    on_error: u8,
    idx_type: u8,
) -> Option<Index> {
    let n = t.p_index.len() + 1;
    let terms: Vec<IndexTerm> = cols
        .iter()
        .enumerate()
        .map(|(k, (name, desc))| {
            let j = t.column_index(name)?;
            Some(IndexTerm {
                i_col: j as i16,
                coll: colls.get(k).cloned().flatten(),
                desc: *desc,
                expr: None,
            })
        })
        .collect::<Option<_>>()?;
    Some(new_index(
        t,
        format!("sqlite_autoindex_{}_{}", t.name, n),
        &terms,
        on_error,
        idx_type,
        0,
        None,
        false,
    ))
}

/// One term of an index definition for [`new_index`].
struct IndexTerm {
    /// The table column (`XN_EXPR` for an expression).
    i_col: i16,
    /// An explicit `COLLATE` on the term.
    coll: Option<String>,
    /// `DESC`.
    desc: bool,
    /// The whole term (`pList->a[i].pExpr`), kept for expression indexes.
    expr: Option<ast::Expr>,
}

/// Shared core of `sqlite3CreateIndex`: build the index of `terms` on `t`
/// (with the rowid, or the PRIMARY KEY of a WITHOUT ROWID table, appended).
/// `from_create_index` is `pTblName != 0` (a `CREATE INDEX` statement).
#[allow(clippy::too_many_arguments)]
fn new_index(
    t: &Table,
    name: String,
    terms: &[IndexTerm],
    on_error: u8,
    idx_type: u8,
    tnum: u32,
    p_part_idx_where: Option<ast::Expr>,
    from_create_index: bool,
) -> Index {
    let mut ix = Index {
        name,
        table_name: t.name.clone(),
        tnum,
        ai_column: Vec::new(),
        az_coll: Vec::new(),
        a_sort_order: Vec::new(),
        ai_row_log_est: Vec::new(),
        n_key_col: terms.len() as u16,
        n_column: 0,
        on_error,
        idx_type,
        uniq_not_null: on_error != OE_NONE,
        is_covering: false,
        sz_idx_row: 0,
        p_part_idx_where,
        b_has_expr: false,
        a_col_expr: Vec::new(),
        has_stat1: false,
        col_not_idxed: 0,
        b_unordered: false,
        no_skip_scan: false,
        b_no_query: core::cell::Cell::new(false),
    };
    for term in terms {
        let mut j = term.i_col;
        if j == XN_EXPR {
            if ix.a_col_expr.is_empty() {
                ix.a_col_expr = terms.iter().map(|x| x.expr.clone()).collect();
            }
            ix.uniq_not_null = false;
            ix.b_has_expr = true;
        } else if j < 0 {
            j = t.i_pkey;
        } else {
            if t.a_col[j as usize].not_null == OE_NONE {
                ix.uniq_not_null = false;
            }
            if t.a_col[j as usize].col_flags & COLFLAG_VIRTUAL != 0 {
                // bHasVCol
                ix.b_has_expr = true;
            }
        }
        ix.ai_column.push(j);
        ix.az_coll.push(match &term.coll {
            Some(z) => Some(z.clone()),
            None if j >= 0 => t.a_col[j as usize].z_coll.clone(),
            None => None,
        });
        ix.a_sort_order.push(u8::from(term.desc));
    }
    // Append the table key: the PRIMARY KEY of a WITHOUT ROWID table, else
    // the rowid.
    let n_key = ix.n_key_col as usize;
    match t.pk_index().filter(|_| !t.has_rowid()) {
        Some(pk) => {
            for j in 0..pk.n_key_col as usize {
                if !is_dup_column(&ix, n_key, pk, j) {
                    ix.ai_column.push(pk.ai_column[j]);
                    ix.az_coll.push(pk.az_coll[j].clone());
                    ix.a_sort_order.push(pk.a_sort_order[j]);
                }
            }
        }
        None => {
            ix.ai_column.push(XN_ROWID);
            ix.az_coll.push(None);
            ix.a_sort_order.push(0);
        }
    }
    ix.n_column = ix.ai_column.len() as u16;
    sqlite3_default_row_est(&mut ix, t.n_row_log_est);
    recompute_columns_not_indexed(t, &mut ix);
    if from_create_index && ix.n_column as usize >= t.a_col.len() {
        ix.is_covering = (0..t.a_col.len())
            .all(|j| j as i16 == t.i_pkey || ix.table_column_to_index(j as i16) >= 0);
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

/// Whether every column an (unresolved) index expression names exists in
/// `t` (the `sqlite3ResolveSelfReference` of `sqlite3CreateIndex` fails
/// otherwise).
fn index_expr_resolves(t: &Table, e: &ast::Expr) -> bool {
    if let ast::Expr::Column { table, column, .. } = e {
        if table
            .as_deref()
            .is_some_and(|z| !z.eq_ignore_ascii_case(&t.name))
        {
            return false;
        }
        if t.column_index(column).is_none()
            && !(crate::vm::codegen::is_rowid_name(column) && t.has_rowid())
        {
            return false;
        }
    }
    let mut ok = true;
    e.for_each_child(|x| ok &= index_expr_resolves(t, x));
    ok
}

/// The terms of `ci` without the parentheses around them (and around the
/// operand of a top-level COLLATE): SQLite's parser keeps no node for a
/// parenthesized expression, so `((c))` and `('c' COLLATE x)` index column
/// `c` (`sqlite3StringToId`), not an expression.
pub(crate) fn unparen_index_terms(
    ci: &ast::CreateIndex,
) -> alloc::borrow::Cow<'_, ast::CreateIndex> {
    fn unparen(mut e: &ast::Expr) -> &ast::Expr {
        while let ast::Expr::Paren(x) = e {
            e = x;
        }
        e
    }
    fn has_paren(e: &ast::Expr) -> bool {
        match e {
            ast::Expr::Paren(_) => true,
            ast::Expr::Collate { expr, .. } => matches!(**expr, ast::Expr::Paren(_)),
            _ => false,
        }
    }
    if !ci.columns.iter().any(|t| has_paren(&t.expr)) {
        return alloc::borrow::Cow::Borrowed(ci);
    }
    let mut c = ci.clone();
    for t in &mut c.columns {
        let e = unparen(&t.expr).clone();
        t.expr = match e {
            ast::Expr::Collate { expr, collation } => ast::Expr::Collate {
                expr: alloc::boxed::Box::new(unparen(&expr).clone()),
                collation,
            },
            e => e,
        };
    }
    alloc::borrow::Cow::Owned(c)
}

/// `CREATE INDEX` read from the schema (`sqlite3CreateIndex` with a table
/// name): plain, expression (`XN_EXPR` + `aColExpr`) and partial
/// (`pPartIdxWhere`) indexes.
pub(crate) fn create_index_from_ast(t: &Table, ci: &ast::CreateIndex, tnum: u32) -> Option<Index> {
    let ci = &*unparen_index_terms(ci);
    if let Some(w) = &ci.where_clause
        && !index_expr_resolves(t, w)
    {
        return None;
    }
    let mut terms = Vec::new();
    for term in &ci.columns {
        // sqlite3StringToId + sqlite3ExprSkipCollate
        let (e, coll) = match &term.expr {
            ast::Expr::Collate { expr, collation } => (&**expr, Some(collation.clone())),
            e => (e, None),
        };
        let name = match e {
            ast::Expr::Column {
                table: None,
                column,
                ..
            } => Some(column),
            ast::Expr::Literal(ast::Literal::Str(s), _) => Some(s),
            _ => None,
        };
        let i_col = match name {
            // An index on the rowid, or a column that does not exist: not
            // modelled.
            Some(name) => t.column_index(name)? as i16,
            None => {
                if !index_expr_resolves(t, e) {
                    return None;
                }
                XN_EXPR
            }
        };
        terms.push(IndexTerm {
            i_col,
            coll,
            desc: term.descending,
            expr: Some(term.expr.clone()),
        });
    }
    let on_error = if ci.unique { OE_ABORT } else { OE_NONE };
    let mut ix = new_index(
        t,
        ci.name.to_string(),
        &terms,
        on_error,
        SQLITE_IDXTYPE_APPDEF,
        tnum,
        ci.where_clause.clone(),
        true,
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

/// A virtual table as connected with `sqlite_stat1` holding `rows` (a
/// module whose constructor reads the statistics, rtree's
/// `rtreeQueryStat1`).
fn vtab_with_stat1(t: &Rc<Table>, rows: &[Stat1Row]) -> Rc<Table> {
    let Some(vt) = &t.vtab else {
        return Rc::clone(t);
    };
    let Some(module) = vt.module.with_stat1(rows) else {
        return Rc::clone(t);
    };
    let mut tab = (**t).clone();
    tab.vtab = Some(Rc::new(crate::vm::codegen::vtab::VTable {
        z_mod_name: vt.z_mod_name.clone(),
        module,
        b_all_schemas: vt.b_all_schemas,
        b_constraint: vt.b_constraint,
        e_vtab_risk: vt.e_vtab_risk,
        i_db: vt.i_db,
        z_tab_name: vt.z_tab_name.clone(),
    }));
    Rc::new(tab)
}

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
                    // `argv[0]==argv[1]` names the PRIMARY KEY index (what
                    // ANALYZE writes for a WITHOUT ROWID table), otherwise
                    // `sqlite3FindIndex`.
                    let pk = tbl.eq_ignore_ascii_case(iname);
                    let Some(ix) = t.p_index.iter_mut().find(|ix| {
                        if pk {
                            ix.is_primary_key()
                        } else {
                            ix.name.eq_ignore_ascii_case(iname)
                        }
                    }) else {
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
            views: self.views.clone(),
            triggers: self.triggers.clone(),
            fk_unmodelled_parents: self.fk_unmodelled_parents.clone(),
            i_db: self.i_db,
            cross_triggers: self.cross_triggers.clone(),
            vtabs: self
                .vtabs
                .iter()
                .map(|t| vtab_with_stat1(t, rows))
                .collect(),
            enc: self.enc,
            generation: self.generation,
            vtab_unconnected: self.vtab_unconnected.clone(),
            corrupt: self.corrupt.clone(),
            corrupt_objects: self.corrupt_objects.clone(),
            corrupt_accepted: self.corrupt_accepted.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Triggers/foreign-keys area: `Trigger`, `TriggerStep` and `FKey`.

/// `TRIGGER_BEFORE`.
pub const TRIGGER_BEFORE: u8 = 1;
/// `TRIGGER_AFTER`.
pub const TRIGGER_AFTER: u8 = 2;

/// One statement of a trigger body (`struct TriggerStep`).
#[derive(Debug, Clone)]
pub struct TriggerStep {
    /// The statement (`op`, `pSrc`, `pWhere`, `pExprList`, `pSelect`, …).
    pub stmt: Statement,
    /// `zSpan`: the statement's text, whitespace folded to spaces
    /// (`triggerSpanDup`); empty when it could not be recovered.
    pub z_span: String,
}

/// A trigger (`struct Trigger`).
#[derive(Debug, Clone)]
pub struct Trigger {
    /// `zName` (`None` for the action of a foreign key).
    pub z_name: Option<String>,
    /// `table`: the table the trigger is attached to.
    pub table: String,
    /// `op`: one of `TK_INSERT`, `TK_UPDATE`, `TK_DELETE`
    /// (`crate::vm::codegen::trigger`).
    pub op: u8,
    /// `tr_tm`: `TRIGGER_BEFORE` or `TRIGGER_AFTER` (an INSTEAD OF trigger,
    /// on a view, is a `TRIGGER_BEFORE` one).
    pub tr_tm: u8,
    /// `pWhen`.
    pub p_when: Option<ast::Expr>,
    /// `pColumns`: the `UPDATE OF` column list.
    pub p_columns: Option<Vec<String>>,
    /// `step_list`.
    pub step_list: Vec<TriggerStep>,
    /// The identity of the trigger (the C code compares `Trigger*`
    /// pointers; also `SubProgram.token`).
    pub token: usize,
    /// `pSchema`: the database holding the trigger.
    pub i_db: i32,
    /// The `ON db.table` qualifier of a TEMP trigger, which (with the
    /// database search order when absent) fixes `pTabSchema`.
    pub z_tab_db: Option<String>,
}

/// `OE_Restrict`.
pub const OE_RESTRICT: u8 = 7;
/// `OE_SetNull`.
pub const OE_SETNULL: u8 = 8;
/// `OE_SetDflt`.
pub const OE_SETDFLT: u8 = 9;
/// `OE_Cascade`.
pub const OE_CASCADE: u8 = 10;

/// A foreign key (`struct FKey`), as declared on the child table.
#[derive(Debug, Clone)]
pub struct FKey {
    /// `zTo`: the parent table.
    pub z_to: String,
    /// The child columns, as written (`aCol[].iFrom` is resolved against
    /// the child table by the code generator).
    pub child_cols: Vec<String>,
    /// `aCol[].zCol`: the parent columns, as written (empty: the parent's
    /// PRIMARY KEY).
    pub parent_cols: Vec<String>,
    /// `isDeferred`.
    pub is_deferred: bool,
    /// `aAction[0]` (ON DELETE) and `aAction[1]` (ON UPDATE): `OE_*`.
    pub a_action: [u8; 2],
    /// `pFrom->zName`: the child table.
    pub z_from: String,
}

fn fk_action_code(a: ast::FkAction) -> u8 {
    match a {
        ast::FkAction::NoAction => OE_NONE,
        ast::FkAction::Restrict => OE_RESTRICT,
        ast::FkAction::Cascade => OE_CASCADE,
        ast::FkAction::SetNull => OE_SETNULL,
        ast::FkAction::SetDefault => OE_SETDFLT,
    }
}

/// `sqlite3CreateForeignKey`.
fn fkey_from_ast(fk: &ast::ForeignKey, z_from: &str) -> FKey {
    FKey {
        z_to: fk.ref_table.clone(),
        child_cols: fk.columns.clone(),
        parent_cols: fk.ref_columns.clone(),
        is_deferred: fk.initially_deferred,
        a_action: [fk_action_code(fk.on_delete), fk_action_code(fk.on_update)],
        z_from: z_from.to_string(),
    }
}

/// The statements of a trigger body, as `(start, end)` byte offsets into the
/// `CREATE TRIGGER` text (the `scanpt` positions: from the first token of
/// the step to the `;` that ends it).
pub(crate) fn trigger_step_spans(sql: &str) -> Vec<(usize, usize)> {
    use crate::sql::token::{Token, tokenize};
    let Ok(toks) = tokenize(sql) else {
        return Vec::new();
    };
    let is_kw = |t: &Token, k: &str| matches!(t, Token::Word(w) if w.eq_ignore_ascii_case(k));
    let Some(begin) = toks.iter().position(|t| is_kw(&t.token, "begin")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut i = begin + 1;
    while i < toks.len() {
        if is_kw(&toks[i].token, "end")
            && (i + 1 == toks.len() || matches!(toks[i + 1].token, Token::Semicolon))
        {
            break;
        }
        let start = toks[i].start;
        let mut depth = 0i32;
        while i < toks.len() {
            match toks[i].token {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::Semicolon if depth <= 0 => break,
                _ => {}
            }
            i += 1;
        }
        let end = toks.get(i).map_or(sql.len(), |t| t.start);
        out.push((start, end));
        i += 1;
    }
    out
}

/// `triggerSpanDup`: the text of a step, trimmed, every whitespace
/// character turned into a space.
fn trigger_span_dup(z: &str) -> String {
    let sp = |c: char| matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c');
    z.trim_matches(sp)
        .chars()
        .map(|c| if sp(c) { ' ' } else { c })
        .collect()
}

/// The `sqlite3FinishTrigger` half of loading the schema: every trigger on
/// a modelled table.
fn build_triggers(schema: &Schema, tables: &[Table], temp: bool) -> Vec<Rc<Trigger>> {
    use crate::vm::codegen::trigger::{TK_DELETE, TK_INSERT, TK_UPDATE};
    let mut out: Vec<Rc<Trigger>> = Vec::new();
    for obj in schema.objects() {
        if obj.obj_type != ObjectType::Trigger {
            continue;
        }
        let Some(sql) = &obj.sql else { continue };
        let Ok(stmt) = schema.parse_sql(sql) else {
            continue;
        };
        let Statement::CreateTrigger(ct) = &*stmt else {
            continue;
        };
        // A trigger stored in this catalog is this database's (its
        // `temp.` / `aux.` qualifier names it): it fires on the table of
        // that name here. A TEMP trigger may fire on a table of any
        // database (`ON main.t`, or the first database holding the name):
        // `sqlite3TriggerList` resolves it.
        let z_tab_db = if temp {
            trigger_table_db(sql)
        } else {
            // A trigger on a view is kept too (`pTab->pTrigger` of the
            // view: its INSTEAD OF triggers make it writable).
            if !tables
                .iter()
                .any(|t| t.name.eq_ignore_ascii_case(&ct.table))
                && !schema.objects().iter().any(|o| {
                    o.obj_type == ObjectType::View && o.name.eq_ignore_ascii_case(&ct.table)
                })
            {
                continue;
            }
            None
        };
        // sqlite3BeginTrigger: an INSTEAD OF trigger is stored as a BEFORE
        // trigger (`tr_tm = TK_BEFORE`).
        let tr_tm = match ct.timing {
            ast::TriggerTiming::Before | ast::TriggerTiming::InsteadOf => TRIGGER_BEFORE,
            ast::TriggerTiming::After => TRIGGER_AFTER,
        };
        let (op, p_columns) = match &ct.event {
            ast::TriggerEvent::Insert => (TK_INSERT, None),
            ast::TriggerEvent::Delete => (TK_DELETE, None),
            ast::TriggerEvent::Update(cols) => (
                TK_UPDATE,
                if cols.is_empty() {
                    None
                } else {
                    Some(cols.clone())
                },
            ),
        };
        let spans = trigger_step_spans(sql);
        let step_list = ct
            .body
            .iter()
            .enumerate()
            .map(|(i, s)| TriggerStep {
                stmt: s.clone(),
                z_span: spans
                    .get(i)
                    .and_then(|&(a, b)| sql.get(a..b))
                    .map(trigger_span_dup)
                    .unwrap_or_default(),
            })
            .collect();
        let token = out.len() + 1;
        out.push(Rc::new(Trigger {
            z_name: Some(ct.name.clone()),
            table: ct.table.clone(),
            op,
            tr_tm,
            p_when: ct.when.clone(),
            p_columns,
            step_list,
            token,
            i_db: 0,
            z_tab_db,
        }));
    }
    out
}

/// The `ON db.table` qualifier of a `CREATE TRIGGER` text, if any.
pub(crate) fn trigger_table_db(sql: &str) -> Option<String> {
    use crate::sql::token::Token;
    let toks = crate::sql::token::tokenize(sql).ok()?;
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.eq_ignore_ascii_case(w));
    let on = toks.iter().position(|t| word(&t.token, "on"))?;
    match (toks.get(on + 1), toks.get(on + 2)) {
        (Some(q), Some(d)) if d.token == Token::Dot => match &q.token {
            Token::Word(x) | Token::Ident(x) | Token::Str(x) => Some(x.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// The parent tables named by the foreign keys of `ct` (lower-cased).
fn ast_fk_parents(ct: &ast::CreateTable) -> Vec<String> {
    let mut out = Vec::new();
    for cd in &ct.columns {
        for c in &cd.constraints {
            if let ColumnConstraint::References(fk) = c {
                out.push(fk.ref_table.to_ascii_lowercase());
            }
        }
    }
    for c in &ct.constraints {
        if let TableConstraint::ForeignKey(fk) = c {
            out.push(fk.ref_table.to_ascii_lowercase());
        }
    }
    out
}

// -- virtual-table area (vtab.c) --
impl Table {
    /// `IsVirtual(pTab)`: `eTabType == TABTYP_VTAB`.
    #[inline]
    pub fn is_virtual(&self) -> bool {
        self.vtab.is_some()
    }
}
