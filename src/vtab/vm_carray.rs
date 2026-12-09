//! `carray` (src/carray.c, `SQLITE_ENABLE_CARRAY`): the table-valued
//! function over an array the application binds to a statement parameter.
//!
//! SQLite binds the array with `sqlite3_carray_bind()` as a pointer value
//! of type `"carray-bind"`. graphitesql's values carry no pointers: the
//! connection keeps the arrays bound to its parameters
//! ([`Connection::bind_carray`](crate::Connection::bind_carray), the C API's
//! `sqlite3_carray_bind`), and `OP_Variable` gives a NULL parameter that has
//! one the pointer mark (a NULL with the `'p'` subtype, `u.i` the parameter
//! number), which `xFilter` resolves (`sqlite3_value_pointer`).
//!
//! The two- and three-argument forms read a pointer of type `"carray"`
//! (`sqlite3_bind_pointer`), which graphitesql cannot bind: like SQLite
//! given a pointer of another type, they see no array (an empty table).

use crate::error::{Error, Result};
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::{MEM_NULL, MEM_SUBTYPE, Mem};
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// An array bound to a `carray(?)` parameter: the `aData` / `nData` /
/// `mFlags` of `sqlite3_carray_bind()`, owned.
#[derive(Debug, Clone, PartialEq)]
pub enum CArray {
    /// `SQLITE_CARRAY_INT32`.
    Int32(Vec<i32>),
    /// `SQLITE_CARRAY_INT64`.
    Int64(Vec<i64>),
    /// `SQLITE_CARRAY_DOUBLE`.
    Double(Vec<f64>),
    /// `SQLITE_CARRAY_TEXT` (`char*` elements; `None` is a NULL pointer,
    /// read as NULL).
    Text(Vec<Option<String>>),
    /// `SQLITE_CARRAY_BLOB` (`struct iovec` elements; `None` is a NULL
    /// `iov_base`, read as NULL).
    Blob(Vec<Option<Vec<u8>>>),
}

impl CArray {
    /// The number of elements (`nData`).
    pub fn len(&self) -> usize {
        match self {
            CArray::Int32(v) => v.len(),
            CArray::Int64(v) => v.len(),
            CArray::Double(v) => v.len(),
            CArray::Text(v) => v.len(),
            CArray::Blob(v) => v.len(),
        }
    }

    /// Whether the array has no element.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `mFlags & 0x07`: the `CARRAY_*` type code.
    fn e_type(&self) -> u8 {
        match self {
            CArray::Int32(_) => CARRAY_INT32,
            CArray::Int64(_) => CARRAY_INT64,
            CArray::Double(_) => CARRAY_DOUBLE,
            CArray::Text(_) => CARRAY_TEXT,
            CArray::Blob(_) => CARRAY_BLOB,
        }
    }
}

/// `CARRAY_*` datatypes.
const CARRAY_INT32: u8 = 0;
const CARRAY_INT64: u8 = 1;
const CARRAY_DOUBLE: u8 = 2;
const CARRAY_TEXT: u8 = 3;
const CARRAY_BLOB: u8 = 4;

/// `azCarrayType[]`.
const AZ_CARRAY_TYPE: [&str; 5] = ["int32", "int64", "double", "char*", "struct iovec"];

/// Column numbers.
const CARRAY_COLUMN_POINTER: i32 = 1;
const CARRAY_COLUMN_COUNT: i32 = 2;
const CARRAY_COLUMN_CTYPE: i32 = 3;

/// The subtype of a pointer value (`sqlite3_bind_pointer`'s `'p'`).
pub(crate) const POINTER_SUBTYPE: u8 = b'p';

/// Give `m` (the NULL value of parameter `var`) the pointer mark.
pub(crate) fn mark_pointer(m: &mut Mem, var: i32) {
    m.flags = MEM_NULL | MEM_SUBTYPE;
    m.e_subtype = POINTER_SUBTYPE;
    m.i = i64::from(var);
}

/// `sqlite3_value_pointer(m, "carray-bind")`: the array bound to the
/// parameter `m` was read from.
fn value_carray(ctx: &VtabCtx<'_, '_>, m: &Mem) -> Option<Rc<CArray>> {
    if m.flags & (MEM_NULL | MEM_SUBTYPE) != (MEM_NULL | MEM_SUBTYPE)
        || m.e_subtype != POINTER_SUBTYPE
    {
        return None;
    }
    ctx.env.func_host?.vtab_carray(m.i)
}

/// The `xConnect` of `carray`.
pub(crate) fn carray_connect() -> VtabConnect {
    VtabConnect {
        decl: String::from("CREATE TABLE x(value,pointer hidden,count hidden,ctype hidden)"),
        module: Box::new(CarrayVtab),
        b_all_schemas: false,
    }
}

/// `carrayModule`.
#[derive(Debug)]
struct CarrayVtab;

/// `carray_cursor`.
#[derive(Default)]
struct CarrayCursor {
    i_rowid: i64,
    p_ptr: Option<Rc<CArray>>,
    i_cnt: i64,
    e_type: u8,
}

impl VtabModule for CarrayVtab {
    /// `carrayBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let (mut ptr_idx, mut cnt_idx, mut ctype_idx) = (None, None, None);
        let mut seen = 0u32;
        for (i, c) in info.a_constraint.iter().enumerate() {
            if c.op != SQLITE_INDEX_CONSTRAINT_EQ {
                continue;
            }
            if c.i_column >= 0 {
                seen |= 1 << c.i_column;
            }
            if !c.usable {
                continue;
            }
            match c.i_column {
                CARRAY_COLUMN_POINTER => ptr_idx = Some(i),
                CARRAY_COLUMN_COUNT => cnt_idx = Some(i),
                CARRAY_COLUMN_CTYPE => ctype_idx = Some(i),
                _ => {}
            }
        }
        if let Some(p) = ptr_idx {
            let u = &mut info.a_constraint_usage[p];
            u.argv_index = 1;
            u.omit = true;
            info.estimated_cost = 1.0;
            info.estimated_rows = 100;
            info.idx_num = 1;
            if let Some(c) = cnt_idx {
                let u = &mut info.a_constraint_usage[c];
                u.argv_index = 2;
                u.omit = true;
                info.idx_num = 2;
                if let Some(t) = ctype_idx {
                    let u = &mut info.a_constraint_usage[t];
                    u.argv_index = 3;
                    u.omit = true;
                    info.idx_num = 3;
                } else if seen & (1 << CARRAY_COLUMN_CTYPE) != 0 {
                    return Ok(BEST_INDEX_CONSTRAINT);
                }
            } else if seen & (1 << CARRAY_COLUMN_COUNT) != 0 {
                return Ok(BEST_INDEX_CONSTRAINT);
            }
        } else {
            info.estimated_cost = 2147483647.0;
            info.estimated_rows = 2147483647;
            info.idx_num = 0;
        }
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(CarrayCursor::default()))
    }
}

impl VtabCursor for CarrayCursor {
    /// `carrayFilter`.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        self.p_ptr = None;
        self.i_cnt = 0;
        match idx_num {
            1 => {
                if let Some(a) = argv.first().and_then(|m| value_carray(ctx, m)) {
                    self.i_cnt = a.len() as i64;
                    self.e_type = a.e_type();
                    self.p_ptr = Some(a);
                }
            }
            2 | 3 => {
                // sqlite3_value_pointer(argv[0], "carray"): no such
                // pointer can be bound here.
                if idx_num < 3 {
                    self.e_type = CARRAY_INT32;
                } else {
                    let z = argv.get(2).and_then(|m| match m.to_value() {
                        crate::value::Value::Null => None,
                        v => Some(crate::exec::eval::to_text(&v)),
                    });
                    match z.as_deref().and_then(|z| {
                        AZ_CARRAY_TYPE
                            .iter()
                            .position(|t| t.eq_ignore_ascii_case(z))
                    }) {
                        Some(i) => self.e_type = i as u8,
                        None => {
                            return Err(Error::Error(format!(
                                "unknown datatype: {}",
                                z.map_or_else(|| String::from("NULL"), |z| sql_quote(&z))
                            )));
                        }
                    }
                }
            }
            _ => {}
        }
        self.i_rowid = 1;
        Ok(())
    }
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.i_rowid += 1;
        Ok(())
    }
    fn eof(&self) -> bool {
        self.i_rowid > self.i_cnt
    }
    /// `carrayColumn`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        match i {
            CARRAY_COLUMN_POINTER => {}
            CARRAY_COLUMN_COUNT => out.set_int(self.i_cnt),
            CARRAY_COLUMN_CTYPE => out.set_str(AZ_CARRAY_TYPE[self.e_type as usize].as_bytes()),
            _ => {
                let k = (self.i_rowid - 1) as usize;
                match self.p_ptr.as_deref() {
                    Some(CArray::Int32(v)) => out.set_int(i64::from(v[k])),
                    Some(CArray::Int64(v)) => out.set_int(v[k]),
                    Some(CArray::Double(v)) => out.set_real(v[k]),
                    Some(CArray::Text(v)) => match &v[k] {
                        Some(s) => out.set_str(s.as_bytes()),
                        None => out.set_null(),
                    },
                    Some(CArray::Blob(v)) => match &v[k] {
                        Some(b) if b.len() > 0x7fff_ffff => {
                            return Err(Error::Error(String::from("string or blob too big")));
                        }
                        Some(b) => out.set_blob(b),
                        None => out.set_null(),
                    },
                    None => {}
                }
            }
        }
        Ok(())
    }
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.i_rowid)
    }
}

/// `%Q`.
fn sql_quote(z: &str) -> String {
    format!("'{}'", z.replace('\'', "''"))
}
