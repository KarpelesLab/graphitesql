//! The built-in eponymous virtual tables, as modules of the VM
//! (`crate::vm::codegen::vtab::VtabModule`):
//!
//! * `generate_series` — a port of ext/misc/series.c (the module compiled
//!   into the `sqlite3` shell): `xBestIndex` costs and flags, the
//!   constraint-narrowed `xFilter`, LIMIT/OFFSET push-down.
//! * `json_each` / `json_tree` / `jsonb_each` / `jsonb_tree` — json.c's
//!   `jsonEachModule`: `xBestIndex` is ported; the rows are produced by the
//!   walk of `crate::func::json::json_tvf_rows`.
//! * `pragma_<name>` — pragma.c's `pragmaVtab`: the declared columns come
//!   from the pragma table (`pragCName`); `xFilter` runs the pragma on the
//!   connection (`FuncHost::vtab_pragma_rows`).
//!
//! Each `connect_*` function is the module's `xConnect`: it returns the
//! `CREATE TABLE` text the C module passes to `sqlite3_declare_vtab`.

use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::codegen::pragma::{PragmaName, prag_cname, prag_flags, pragma_locate};
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::{LARGEST_INT64, MEM_SUBTYPE, Mem, SMALLEST_INT64};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `sqlite3_value_type` codes.
const SQLITE_INTEGER: i32 = 1;
const SQLITE_FLOAT: i32 = 2;
const SQLITE_TEXT: i32 = 3;
const SQLITE_BLOB: i32 = 4;
const SQLITE_NULL: i32 = 5;

/// The `xConnect` of the eponymous module `z_name`, if it exists
/// (`sqlite3HashFind(&db->aModule, zName)` / `sqlite3PragmaVtabRegister`).
pub(crate) fn connect_eponymous(z_name: &str) -> Option<VtabConnect> {
    let l = z_name.to_ascii_lowercase();
    match l.as_str() {
        "generate_series" => Some(VtabConnect {
            decl: String::from("CREATE TABLE x(value,start hidden,stop hidden,step hidden)"),
            module: Box::new(SeriesVtab),
            b_all_schemas: false,
        }),
        "json_each" | "json_tree" | "jsonb_each" | "jsonb_tree" => Some(VtabConnect {
            decl: String::from(
                "CREATE TABLE x(key,value,type,atom,id,parent,fullkey,path,\
                 json HIDDEN,root HIDDEN)",
            ),
            module: Box::new(JsonEachVtab {
                jsonb: l.as_bytes()[4] == b'b',
                recursive: l.ends_with("tree"),
            }),
            b_all_schemas: false,
        }),
        _ if l.starts_with("pragma_") => pragma_vtab_register(&l[7..]),
        "fts3tokenize" => super::vm_fts3::tokvtab::fts3tok_eponymous(z_name),
        "dbstat" => super::vm_dbstat::stat_connect(&VtabArgs {
            z_module: z_name,
            z_tab: z_name,
            args: &[],
            i_db: 0,
            schema: None,
        })
        .ok(),
        "bytecode" => Some(super::vm_bytecode::bytecode_connect(false)),
        "tables_used" => Some(super::vm_bytecode::bytecode_connect(true)),
        "sqlite_stmt" => Some(super::vm_stmt::stmt_connect()),
        "carray" => Some(super::vm_carray::carray_connect()),
        "completion" => Some(super::vm_completion::completion_connect()),
        #[cfg(feature = "std")]
        "fsdir" => Some(super::vm_fsdir::fsdir_connect()),
        #[cfg(feature = "std")]
        "zipfile" => Some(super::vm_zipfile::zipfile_connect_eponymous()),
        "sqlite_dbpage" => super::vm_dbpage::dbpage_connect(&VtabArgs {
            z_module: z_name,
            z_tab: z_name,
            args: &[],
            i_db: 0,
            schema: None,
        })
        .ok(),
        _ => None,
    }
}

/// The modules a `CREATE VIRTUAL TABLE` can name (`sqlite3FindModule`
/// among those with an `xCreate`).
pub(crate) fn find_module(z_name: &str) -> Option<&'static VtabModuleDef> {
    MODULES.iter().find(|m| m.name.eq_ignore_ascii_case(z_name))
}

/// The registered modules with an `xCreate`.
static MODULES: &[VtabModuleDef] = &[
    super::vm_dbpage::DBPAGE_MODULE,
    super::vm_dbstat::DBSTAT_MODULE,
    super::vm_rtree::RTREE_MODULE,
    super::vm_rtree::RTREE_I32_MODULE,
    #[cfg(feature = "fts5")]
    super::vm_fts5::table::FTS5_MODULE,
    #[cfg(feature = "fts5")]
    super::vm_fts5::vocab::FTS5VOCAB_MODULE,
    super::vm_geopoly::GEOPOLY_MODULE,
    super::vm_fts3::tokvtab::FTS3TOKENIZE_MODULE,
    super::vm_fts3::table::FTS3_MODULE,
    super::vm_fts3::table::FTS4_MODULE,
    super::vm_fts3::aux::FTS4AUX_MODULE,
    #[cfg(feature = "std")]
    super::vm_zipfile::ZIPFILE_MODULE,
];

// ---------------------------------------------------------------------
// generate_series (ext/misc/series.c)
// ---------------------------------------------------------------------

/// `SERIES_COLUMN_*`.
const SERIES_COLUMN_ROWID: i32 = -1;
const SERIES_COLUMN_VALUE: i32 = 0;
const SERIES_COLUMN_START: i32 = 1;
const SERIES_COLUMN_STOP: i32 = 2;
const SERIES_COLUMN_STEP: i32 = 3;

/// The `generate_series` virtual table (`seriesModule`).
#[derive(Debug)]
struct SeriesVtab;

/// `series_cursor`.
#[derive(Debug, Default)]
struct SeriesCursor {
    /// `iOBase`: the original `start`.
    i_o_base: i64,
    /// `iOTerm`: the original `stop`.
    i_o_term: i64,
    /// `iOStep`: the original `step`.
    i_o_step: i64,
    /// `iBase`.
    i_base: i64,
    /// `iTerm`.
    i_term: i64,
    /// `iStep` (unsigned).
    i_step: u64,
    /// `iValue`.
    i_value: i64,
    /// `bDesc`.
    b_desc: bool,
    /// `bDone`.
    b_done: bool,
    /// `bLimit`.
    b_limit: bool,
}

/// `span64`.
fn span64(a: i64, b: i64) -> u64 {
    (a as u64).wrapping_sub(b as u64)
}

/// `add64`.
fn add64(a: i64, b: u64) -> i64 {
    (a as u64).wrapping_add(b) as i64
}

/// `sub64`.
fn sub64(a: i64, b: u64) -> i64 {
    (a as u64).wrapping_sub(b) as i64
}

/// `seriesRealToI64`.
fn series_real_to_i64(r: f64) -> i64 {
    if r < -9223372036854774784.0 {
        return SMALLEST_INT64;
    }
    if r > 9223372036854774784.0 {
        return LARGEST_INT64;
    }
    r as i64
}

/// `seriesIsTextOrBlob`.
fn series_is_text_or_blob(m: &Mem) -> bool {
    matches!(m.value_type(), SQLITE_TEXT | SQLITE_BLOB)
}

impl SeriesCursor {
    /// `seriesSteps`.
    fn steps(&self) -> u64 {
        if self.b_desc {
            span64(self.i_base, self.i_term) / self.i_step
        } else {
            span64(self.i_term, self.i_base) / self.i_step
        }
    }

    /// The `series_no_rows` exit of `seriesFilter`.
    fn no_rows(&mut self) {
        self.i_base = 0;
        self.i_term = 0;
        self.i_step = 1;
        self.b_desc = false;
        self.b_done = true;
    }

    /// `seriesFilter`, returning `false` for `goto series_no_rows`.
    fn filter_inner(&mut self, idx_num: i32, argv: &mut [Mem]) -> bool {
        let mut i_arg = 0usize;
        let mut i_min = SMALLEST_INT64;
        let mut i_max = LARGEST_INT64;
        let mut i_limit = 0i64;
        let mut i_offset = 0i64;
        if argv.iter().any(|m| m.value_type() == SQLITE_NULL) {
            return false;
        }
        if idx_num & 0x01 != 0 {
            self.i_o_base = argv[i_arg].int_value();
            i_arg += 1;
        } else {
            self.i_o_base = 0;
        }
        if idx_num & 0x02 != 0 {
            self.i_o_term = argv[i_arg].int_value();
            i_arg += 1;
        } else {
            self.i_o_term = 0xffff_ffff;
        }
        if idx_num & 0x04 != 0 {
            self.i_o_step = argv[i_arg].int_value();
            i_arg += 1;
            if self.i_o_step == 0 {
                self.i_o_step = 1;
            }
        } else {
            self.i_o_step = 1;
        }
        if idx_num & 0x05 == 0 && idx_num & 0x0380 != 0 {
            self.i_o_base = SMALLEST_INT64;
        }
        if idx_num & 0x06 == 0 && idx_num & 0x3080 != 0 {
            self.i_o_term = LARGEST_INT64;
        }
        self.i_base = self.i_o_base;
        self.i_term = self.i_o_term;
        self.i_step = if self.i_o_step > 0 {
            self.i_o_step as u64
        } else if self.i_o_step > SMALLEST_INT64 {
            (-self.i_o_step) as u64
        } else {
            (LARGEST_INT64 as u64) + 1
        };
        self.b_desc = self.i_o_step < 0;
        if !self.b_desc && self.i_base > self.i_term {
            return false;
        }
        if self.b_desc && self.i_base < self.i_term {
            return false;
        }
        if idx_num & 0x20 != 0 {
            i_limit = argv[i_arg].int_value();
            i_arg += 1;
            if idx_num & 0x40 != 0 {
                i_offset = argv[i_arg].int_value();
                i_arg += 1;
            }
            if i_limit > 0 {
                self.b_limit = true;
            }
        }
        if idx_num & 0x3380 != 0 {
            if idx_num & 0x0080 != 0 {
                if series_is_text_or_blob(&argv[i_arg]) {
                    return false;
                } else if argv[i_arg].numeric_type_of() == SQLITE_FLOAT {
                    let r = argv[i_arg].real_value();
                    if r == crate::util::float::ceil(r)
                        && r >= SMALLEST_INT64 as f64
                        && r < LARGEST_INT64 as f64
                    {
                        i_min = series_real_to_i64(r);
                        i_max = i_min;
                    } else {
                        return false;
                    }
                } else {
                    i_min = argv[i_arg].int_value();
                    i_max = i_min;
                }
            } else {
                if idx_num & 0x0300 != 0 {
                    if series_is_text_or_blob(&argv[i_arg]) {
                        return false;
                    } else if argv[i_arg].numeric_type_of() == SQLITE_FLOAT {
                        let r = argv[i_arg].real_value();
                        i_arg += 1;
                        if r < SMALLEST_INT64 as f64 {
                            i_min = SMALLEST_INT64;
                        } else if r >= LARGEST_INT64 as f64 {
                            return false;
                        } else {
                            i_min = series_real_to_i64(crate::util::float::ceil(r));
                            if idx_num & 0x0200 != 0 && r == crate::util::float::ceil(r) {
                                if i_min == LARGEST_INT64 {
                                    return false;
                                }
                                i_min += 1;
                            }
                        }
                    } else {
                        i_min = argv[i_arg].int_value();
                        i_arg += 1;
                        if idx_num & 0x0200 != 0 {
                            if i_min == LARGEST_INT64 {
                                return false;
                            }
                            i_min += 1;
                        }
                    }
                }
                if idx_num & 0x3000 != 0 {
                    if series_is_text_or_blob(&argv[i_arg]) {
                        // No upper bound.
                    } else if argv[i_arg].numeric_type_of() == SQLITE_FLOAT {
                        let r = argv[i_arg].real_value();
                        if r >= LARGEST_INT64 as f64 {
                            i_max = LARGEST_INT64;
                        } else if r < SMALLEST_INT64 as f64 {
                            return false;
                        } else {
                            i_max = series_real_to_i64(crate::util::float::floor(r));
                            if idx_num & 0x2000 != 0 && r == crate::util::float::floor(r) {
                                if i_max == SMALLEST_INT64 {
                                    return false;
                                }
                                i_max -= 1;
                            }
                        }
                    } else {
                        i_max = argv[i_arg].int_value();
                        if idx_num & 0x2000 != 0 {
                            if i_max == SMALLEST_INT64 {
                                return false;
                            }
                            i_max -= 1;
                        }
                    }
                }
                if i_min > i_max {
                    return false;
                }
            }
            if !self.b_desc {
                if self.i_base < i_min {
                    let span = span64(i_min, self.i_base);
                    self.i_base =
                        add64(self.i_base, (span / self.i_step).wrapping_mul(self.i_step));
                    if self.i_base < i_min {
                        if self.i_base > sub64(LARGEST_INT64, self.i_step) {
                            return false;
                        }
                        self.i_base = add64(self.i_base, self.i_step);
                    }
                }
                if self.i_term > i_max {
                    self.i_term = i_max;
                }
            } else {
                if self.i_base > i_max {
                    let span = span64(self.i_base, i_max);
                    self.i_base =
                        sub64(self.i_base, (span / self.i_step).wrapping_mul(self.i_step));
                    if self.i_base > i_max {
                        if self.i_base < add64(SMALLEST_INT64, self.i_step) {
                            return false;
                        }
                        self.i_base = sub64(self.i_base, self.i_step);
                    }
                }
                if self.i_term < i_min {
                    self.i_term = i_min;
                }
            }
        }
        if !self.b_desc {
            if self.i_base > self.i_term {
                return false;
            }
            self.i_term = sub64(self.i_term, span64(self.i_term, self.i_base) % self.i_step);
        } else {
            if self.i_base < self.i_term {
                return false;
            }
            self.i_term = add64(self.i_term, span64(self.i_base, self.i_term) % self.i_step);
        }
        if (idx_num & 0x0008 != 0 && !self.b_desc) || (idx_num & 0x0010 != 0 && self.b_desc) {
            core::mem::swap(&mut self.i_base, &mut self.i_term);
            self.b_desc = !self.b_desc;
        }
        if idx_num & 0x20 != 0 {
            if i_offset > 0 {
                if self.steps() < i_offset as u64 {
                    return false;
                } else if self.b_desc {
                    self.i_base = sub64(self.i_base, self.i_step.wrapping_mul(i_offset as u64));
                } else {
                    self.i_base = add64(self.i_base, self.i_step.wrapping_mul(i_offset as u64));
                }
            }
            if i_limit >= 0 && self.steps() > i_limit as u64 {
                self.i_term = add64(
                    self.i_base,
                    ((i_limit - 1) as u64).wrapping_mul(self.i_step),
                );
            }
        }
        self.i_value = self.i_base;
        self.b_done = false;
        true
    }
}

/// `sqlite3_value_numeric_type` on a non-text value.
trait NumericTypeOf {
    fn numeric_type_of(&mut self) -> i32;
}

impl NumericTypeOf for Mem {
    fn numeric_type_of(&mut self) -> i32 {
        let t = self.value_type();
        if t == SQLITE_TEXT {
            self.apply_numeric_affinity(false);
            return self.value_type();
        }
        t
    }
}

impl VtabCursor for SeriesCursor {
    fn filter(
        &mut self,
        _ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        if !self.filter_inner(idx_num, argv) {
            self.no_rows();
        }
        Ok(())
    }
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if self.i_value == self.i_term {
            self.b_done = true;
        } else if self.b_desc {
            self.i_value = sub64(self.i_value, self.i_step);
        } else {
            self.i_value = add64(self.i_value, self.i_step);
        }
        Ok(())
    }
    fn eof(&self) -> bool {
        self.b_done
    }
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        let x = match i {
            SERIES_COLUMN_START => self.i_o_base,
            SERIES_COLUMN_STOP => self.i_o_term,
            SERIES_COLUMN_STEP => self.i_o_step,
            _ => self.i_value,
        };
        out.set_int(x);
        Ok(())
    }
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.i_value)
    }
}

impl VtabModule for SeriesVtab {
    /// `seriesBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut idx_num: i32 = 0;
        let mut b_start_seen = false;
        let mut unusable_mask = 0;
        let mut n_arg = 0;
        let mut a_idx = [-1i32; 7];
        for (i, c) in info.a_constraint.iter().enumerate() {
            let i = i as i32;
            let op = c.op;
            if (SQLITE_INDEX_CONSTRAINT_LIMIT..=SQLITE_INDEX_CONSTRAINT_OFFSET).contains(&op) {
                if !c.usable {
                    // do nothing
                } else if op == SQLITE_INDEX_CONSTRAINT_LIMIT {
                    a_idx[3] = i;
                    idx_num |= 0x20;
                } else {
                    a_idx[4] = i;
                    idx_num |= 0x40;
                }
                continue;
            }
            if c.i_column < SERIES_COLUMN_START {
                if (c.i_column == SERIES_COLUMN_VALUE || c.i_column == SERIES_COLUMN_ROWID)
                    && c.usable
                {
                    match op {
                        SQLITE_INDEX_CONSTRAINT_EQ | SQLITE_INDEX_CONSTRAINT_IS => {
                            idx_num |= 0x0080;
                            idx_num &= !0x3300;
                            a_idx[5] = i;
                            a_idx[6] = -1;
                            b_start_seen = true;
                        }
                        SQLITE_INDEX_CONSTRAINT_GE if idx_num & 0x0080 == 0 => {
                            idx_num |= 0x0100;
                            idx_num &= !0x0200;
                            a_idx[5] = i;
                            b_start_seen = true;
                        }
                        SQLITE_INDEX_CONSTRAINT_GT if idx_num & 0x0080 == 0 => {
                            idx_num |= 0x0200;
                            idx_num &= !0x0100;
                            a_idx[5] = i;
                            b_start_seen = true;
                        }
                        SQLITE_INDEX_CONSTRAINT_LE if idx_num & 0x0080 == 0 => {
                            idx_num |= 0x1000;
                            idx_num &= !0x2000;
                            a_idx[6] = i;
                        }
                        SQLITE_INDEX_CONSTRAINT_LT if idx_num & 0x0080 == 0 => {
                            idx_num |= 0x2000;
                            idx_num &= !0x1000;
                            a_idx[6] = i;
                        }
                        _ => {}
                    }
                }
                continue;
            }
            let i_col = c.i_column - SERIES_COLUMN_START;
            let i_mask = 1 << i_col;
            if i_col == 0 && op == SQLITE_INDEX_CONSTRAINT_EQ {
                b_start_seen = true;
            }
            if !c.usable {
                unusable_mask |= i_mask;
                continue;
            } else if op == SQLITE_INDEX_CONSTRAINT_EQ {
                idx_num |= i_mask;
                a_idx[i_col as usize] = i;
            }
        }
        if let Some(ob) = info.a_order_by.first() {
            let i_ob = ob.i_column;
            if i_ob == SERIES_COLUMN_VALUE || i_ob == SERIES_COLUMN_ROWID {
                if ob.desc {
                    idx_num |= 0x08;
                } else {
                    idx_num |= 0x10;
                }
                info.order_by_consumed = true;
            } else {
                idx_num &= !0x60;
                a_idx[3] = -1;
                a_idx[4] = -1;
            }
        }
        if a_idx[3] == 0 {
            idx_num &= !0x60;
            a_idx[4] = 0;
        }
        for &j in &a_idx {
            if j >= 0 {
                n_arg += 1;
                let u = &mut info.a_constraint_usage[j as usize];
                u.argv_index = n_arg;
                u.omit = true;
            }
        }
        if !b_start_seen {
            return Err(Error::Error(String::from(
                "first argument to \"generate_series()\" missing or unusable",
            )));
        }
        if unusable_mask & !idx_num != 0 {
            return Ok(BEST_INDEX_CONSTRAINT);
        }
        if idx_num & 0x03 == 0x03 {
            info.estimated_cost = (2 - i32::from(idx_num & 4 != 0)) as f64;
            info.estimated_rows = 1000;
        } else if idx_num & 0x21 == 0x21 {
            info.estimated_rows = 2500;
        } else {
            info.estimated_rows = 2147483647;
        }
        info.idx_num = idx_num;
        info.idx_flags = SQLITE_INDEX_SCAN_HEX;
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(SeriesCursor::default()))
    }
}

// ---------------------------------------------------------------------
// json_each / json_tree (json.c jsonEachModule)
// ---------------------------------------------------------------------

/// `JEACH_*` column numbers.
const JEACH_VALUE: i32 = 1;
const JEACH_TYPE: usize = 2;
const JEACH_JSON: i32 = 8;
const JEACH_ROOT: i32 = 9;

/// `JSON_SUBTYPE`.
const JSON_SUBTYPE: u8 = 74;

/// `JsonEachConnection`.
#[derive(Debug)]
struct JsonEachVtab {
    /// `eMode == 2`: `jsonb_each` / `jsonb_tree`.
    jsonb: bool,
    /// `bRecursive`: `json_tree`.
    recursive: bool,
}

/// `JsonEachCursor`: the rows of the current scan, materialized by
/// `xFilter`.
struct JsonEachCursor {
    jsonb: bool,
    recursive: bool,
    /// The eight visible columns of each row.
    rows: Vec<Vec<Value>>,
    /// `iRowid`: the current row.
    i_rowid: usize,
    /// The `json` column: the document as given.
    json: Value,
    /// The `root` column.
    root: Value,
    /// A malformed JSONB document, walked node by node as json.c does.
    walk: Option<crate::func::json::JsonbWalk>,
}

impl VtabModule for JsonEachVtab {
    /// `jsonEachBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut a_idx = [-1i32; 2];
        let mut unusable_mask = 0;
        let mut idx_mask = 0;
        for (i, c) in info.a_constraint.iter().enumerate() {
            if c.i_column < JEACH_JSON {
                continue;
            }
            let i_col = c.i_column - JEACH_JSON;
            let i_mask = 1 << i_col;
            if !c.usable {
                unusable_mask |= i_mask;
            } else if c.op == SQLITE_INDEX_CONSTRAINT_EQ {
                a_idx[i_col as usize] = i as i32;
                idx_mask |= i_mask;
            }
        }
        if let Some(ob) = info.a_order_by.first()
            && ob.i_column < 0
            && !ob.desc
        {
            info.order_by_consumed = true;
        }
        if unusable_mask & !idx_mask != 0 {
            return Ok(BEST_INDEX_CONSTRAINT);
        }
        if a_idx[0] < 0 {
            info.idx_num = 0;
        } else {
            info.estimated_cost = 1.0;
            let u = &mut info.a_constraint_usage[a_idx[0] as usize];
            u.argv_index = 1;
            u.omit = true;
            if a_idx[1] < 0 {
                info.idx_num = 1;
            } else {
                let u = &mut info.a_constraint_usage[a_idx[1] as usize];
                u.argv_index = 2;
                u.omit = true;
                info.idx_num = 3;
            }
        }
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(JsonEachCursor {
            jsonb: self.jsonb,
            recursive: self.recursive,
            rows: Vec::new(),
            i_rowid: 0,
            json: Value::Null,
            root: Value::Null,
            walk: None,
        }))
    }
}

/// The bytes of the element a `json_each` row of a JSONB document `doc`
/// stands for, from its `id` (the element's offset, or its label's).
fn jsonb_row_node<'a>(doc: &'a Value, id: &Value) -> Option<&'a [u8]> {
    use crate::func::json::jsonb_payload_size;
    let (Value::Blob(b), Value::Integer(id)) = (doc, id) else {
        return None;
    };
    let mut at = usize::try_from(*id).ok()?;
    if (7..=10).contains(&(b.get(at)? & 0x0f)) {
        let (n, sz) = jsonb_payload_size(b, at);
        at += n + sz;
    }
    let (n, sz) = jsonb_payload_size(b, at);
    (n > 0 && b[at] & 0x0f >= 11).then(|| &b[at..at + n + sz])
}

/// `%Q`: single-quote `z`, doubling embedded quotes.
fn sql_quote(z: &str) -> String {
    let mut s = String::with_capacity(z.len() + 2);
    s.push('\'');
    for c in z.chars() {
        if c == '\'' {
            s.push('\'');
        }
        s.push(c);
    }
    s.push('\'');
    s
}

impl VtabCursor for JsonEachCursor {
    /// `jsonEachFilter`.
    fn filter(
        &mut self,
        _ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        self.rows.clear();
        self.i_rowid = 0;
        self.walk = None;
        if idx_num == 0 || argv.is_empty() {
            return Ok(());
        }
        let doc = argv[0].to_value();
        if matches!(doc, Value::Null) {
            return Ok(());
        }
        // `jsonEachFilter`: the document is checked before the ROOT
        // argument. A blob `jsonArgIsJsonb` accepts is JSONB (any damage
        // shows up while walking it); anything else is read as JSON text,
        // and text that does not parse is `malformed JSON` right here.
        let parsed = match &doc {
            Value::Blob(b) if crate::func::json::jsonb_arg_is_jsonb(b) => None,
            _ => match crate::func::json::parse(&crate::func::json::jtext(&doc)) {
                Some(j) => Some(j),
                None => return Err(Error::Error("malformed JSON".into())),
            },
        };
        let mut path = None;
        if idx_num == 3 {
            let Some(root) = argv.get(1).map(Mem::to_value) else {
                return Ok(());
            };
            if matches!(root, Value::Null) {
                return Ok(());
            }
            let z = crate::func::json::jtext(&root);
            if !z.starts_with('$') {
                return Err(Error::Error(format!("bad JSON path: {}", sql_quote(&z))));
            }
            path = Some(z);
        }
        self.walk = crate::func::json::JsonbWalk::for_malformed(
            self.recursive,
            self.jsonb,
            &doc,
            path.as_deref(),
        )?;
        if self.walk.is_none() {
            self.rows =
                crate::func::json::json_tvf_rows(self.recursive, &doc, parsed, path.as_deref())?;
        }
        self.json = match &doc {
            Value::Blob(_) | Value::Text(_) => doc.clone(),
            other => Value::Text(crate::func::ops::to_text(other).into()),
        };
        self.root = crate::func::json::text_out(path.unwrap_or_else(|| String::from("$")));
        Ok(())
    }
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if let Some(w) = &mut self.walk {
            return w.next();
        }
        self.i_rowid += 1;
        Ok(())
    }
    fn eof(&self) -> bool {
        match &self.walk {
            Some(w) => w.eof(),
            None => self.i_rowid >= self.rows.len(),
        }
    }
    /// `jsonEachColumn`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        if let Some(w) = &mut self.walk
            && (0..=7).contains(&i)
        {
            let (v, sub) = w.column(i)?;
            out.set_value(&v);
            if sub {
                out.e_subtype = JSON_SUBTYPE;
                out.flags |= MEM_SUBTYPE;
            }
            return Ok(());
        }
        let Some(row) = self.rows.get(self.i_rowid) else {
            return Ok(());
        };
        match i {
            JEACH_JSON => out.set_value(&self.json),
            JEACH_ROOT => out.set_value(&self.root),
            0..=7 => {
                let v = &row[i as usize];
                let container = i == JEACH_VALUE
                    && matches!(&row[JEACH_TYPE], Value::Text(t)
                        if matches!(t.as_bytes(), b"array" | b"object"));
                if container
                    && self.jsonb
                    && let Some(node) = jsonb_row_node(&self.json, &row[4])
                {
                    // A JSONB document: the element's own bytes.
                    out.set_blob(node);
                } else if container && self.jsonb {
                    let txt = crate::func::json::jtext(v);
                    match crate::func::json::parse(&txt) {
                        Some(j) => out.set_blob(&j.to_jsonb()),
                        None => out.set_value(v),
                    }
                } else {
                    out.set_value(v);
                    if container {
                        out.e_subtype = JSON_SUBTYPE;
                        out.flags |= MEM_SUBTYPE;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        if let Some(w) = &self.walk {
            return Ok(w.rowid());
        }
        Ok(self.i_rowid as i64)
    }
}

// ---------------------------------------------------------------------
// pragma_<name> (pragma.c pragmaVtab)
// ---------------------------------------------------------------------

/// `PragmaVtab`.
#[derive(Debug)]
struct PragmaVtab {
    /// `pName`.
    name: &'static PragmaName,
    /// `nHidden`: number of hidden columns.
    n_hidden: i32,
    /// `iHidden`: index of the first hidden column.
    i_hidden: i32,
}

/// `sqlite3PragmaVtabRegister` + `pragmaVtabConnect`.
fn pragma_vtab_register(z_bare: &str) -> Option<VtabConnect> {
    let pn = pragma_locate(z_bare)?;
    let (r0, r1, schema_opt, schema_req) = prag_flags(pn);
    if !r0 && !r1 {
        return None;
    }
    let mut decl = String::from("CREATE TABLE x");
    let mut sep = '(';
    let names = prag_cname(pn.i_prag_cname as usize, pn.n_prag_cname as usize);
    for n in names {
        decl.push(sep);
        decl.push('"');
        decl.push_str(n);
        decl.push('"');
        sep = ',';
    }
    let mut i = names.len() as i32;
    if i == 0 {
        decl.push_str(&format!("(\"{}\"", pn.z_name));
        i += 1;
    }
    let mut j = 0;
    if r1 {
        decl.push_str(",arg HIDDEN");
        j += 1;
    }
    if schema_opt || schema_req {
        decl.push_str(",schema HIDDEN");
        j += 1;
    }
    decl.push(')');
    Some(VtabConnect {
        decl,
        module: Box::new(PragmaVtab {
            name: pn,
            n_hidden: j,
            i_hidden: i,
        }),
        b_all_schemas: false,
    })
}

/// `PragmaVtabCursor`: the rows of the pragma, run by `xFilter`.
struct PragmaVtabCursor {
    name: &'static PragmaName,
    i_hidden: i32,
    /// The pragma's result rows.
    rows: Vec<Vec<Value>>,
    /// `iRowid` (1-based row number).
    i_rowid: i64,
    /// `azArg[]`: the argument and schema.
    az_arg: [Option<String>; 2],
}

impl VtabModule for PragmaVtab {
    /// `pragmaVtabBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        info.estimated_cost = 1.0;
        if self.n_hidden == 0 {
            return Ok(BEST_INDEX_OK);
        }
        let mut seen = [0usize; 2];
        for (i, c) in info.a_constraint.iter().enumerate() {
            if c.i_column < self.i_hidden {
                continue;
            }
            if c.op != SQLITE_INDEX_CONSTRAINT_EQ {
                continue;
            }
            if !c.usable {
                return Ok(BEST_INDEX_CONSTRAINT);
            }
            let j = (c.i_column - self.i_hidden) as usize;
            seen[j] = i + 1;
        }
        if seen[0] == 0 {
            info.estimated_cost = 2147483647.0;
            info.estimated_rows = 2147483647;
            return Ok(BEST_INDEX_OK);
        }
        let u = &mut info.a_constraint_usage[seen[0] - 1];
        u.argv_index = 1;
        u.omit = true;
        info.estimated_cost = 20.0;
        info.estimated_rows = 20;
        if seen[1] != 0 {
            let u = &mut info.a_constraint_usage[seen[1] - 1];
            u.argv_index = 2;
            u.omit = true;
        }
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(PragmaVtabCursor {
            name: self.name,
            i_hidden: self.i_hidden,
            rows: Vec::new(),
            i_rowid: 0,
            az_arg: [None, None],
        }))
    }
}

impl VtabCursor for PragmaVtabCursor {
    /// `pragmaVtabFilter`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        _idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        self.rows.clear();
        self.i_rowid = 0;
        self.az_arg = [None, None];
        let (_, r1, _, _) = prag_flags(self.name);
        let type0 = argv.first().map_or(SQLITE_NULL, Mem::value_type);
        for (j, m) in (usize::from(!r1)..).zip(argv.iter()) {
            if j < 2 && m.value_type() != SQLITE_NULL {
                self.az_arg[j] = Some(crate::func::ops::to_text(&m.to_value()));
            }
        }
        let arg = self.az_arg[0].as_ref().map(|z| {
            if type0 == SQLITE_INTEGER || type0 == SQLITE_FLOAT {
                argv[0].to_value()
            } else {
                Value::Text(z.as_str().into())
            }
        });
        let Some(host) = ctx.env.func_host else {
            return Err(Error::Error(String::from(
                "pragma virtual table used without a connection",
            )));
        };
        let Some(rows) =
            host.vtab_pragma_rows(self.az_arg[1].as_deref(), self.name.z_name, arg.as_ref())
        else {
            return Err(Error::Error(String::from(
                "pragma virtual table used without a connection",
            )));
        };
        self.rows = rows?;
        // pragmaVtabNext.
        self.i_rowid = 1;
        Ok(())
    }
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.i_rowid += 1;
        Ok(())
    }
    fn eof(&self) -> bool {
        self.i_rowid < 1 || self.i_rowid as usize > self.rows.len()
    }
    /// `pragmaVtabColumn`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        if i < self.i_hidden {
            if let Some(v) = self
                .rows
                .get(self.i_rowid as usize - 1)
                .and_then(|r| r.get(i as usize))
            {
                out.set_value(v);
            }
        } else {
            let (_, r1, _, _) = prag_flags(self.name);
            let mut k = (i - self.i_hidden) as usize;
            if !r1 {
                k += 1;
            }
            if let Some(Some(z)) = self.az_arg.get(k) {
                out.set_str(z.as_bytes());
            }
        }
        Ok(())
    }
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.i_rowid)
    }
}
