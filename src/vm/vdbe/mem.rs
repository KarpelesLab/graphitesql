//! Registers: `struct Mem` (vdbeInt.h) and vdbemem.c.
//!
//! A `Mem` keeps SQLite's representation: a `flags` word of `MEM_*` bits,
//! an integer and a real payload, and a byte buffer for strings and blobs
//! that is reused across assignments (SQLite's `zMalloc`), so assigning a
//! string to a register that already holds one does not allocate.
//!
//! Text in a register is always UTF-8. In a UTF-16 database
//! (`ENC(db) != SQLITE_UTF8`) the text of a record is in the database's
//! encoding: `OP_Column` / `sqlite3VdbeRecordUnpack` translate it to UTF-8
//! and `OP_MakeRecord` back ([`sqlite3_vdbe_mem_translate`], utf.c), and a
//! BINARY comparison whose collating sequence or key is in UTF-16 compares
//! the UTF-16 bytes ([`coll_compare`]), so the order is SQLite's.

use crate::value::{Collation, Text, Value};
use crate::vm::schema::{
    CollSeq, SQLITE_AFF_BLOB, SQLITE_AFF_INTEGER, SQLITE_AFF_NUMERIC, SQLITE_AFF_REAL,
    SQLITE_AFF_TEXT,
};
use alloc::format;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// `MEM_Undefined`.
pub const MEM_UNDEFINED: u16 = 0x0000;
/// `MEM_Null`.
pub const MEM_NULL: u16 = 0x0001;
/// `MEM_Str`.
pub const MEM_STR: u16 = 0x0002;
/// `MEM_Int`.
pub const MEM_INT: u16 = 0x0004;
/// `MEM_Real`.
pub const MEM_REAL: u16 = 0x0008;
/// `MEM_Blob`.
pub const MEM_BLOB: u16 = 0x0010;
/// `MEM_IntReal`: an integer that stringifies like a real.
pub const MEM_INTREAL: u16 = 0x0020;
/// `MEM_AffMask`.
pub const MEM_AFFMASK: u16 = 0x003f;
/// `MEM_FromBind`.
pub const MEM_FROMBIND: u16 = 0x0040;
/// `MEM_Cleared`: NULL set by `OP_Null`, not from data.
pub const MEM_CLEARED: u16 = 0x0100;
/// `MEM_Term`.
pub const MEM_TERM: u16 = 0x0200;
/// `MEM_Zero`: `i` trailing zeros are appended to the blob.
pub const MEM_ZERO: u16 = 0x0400;
/// `MEM_Subtype`.
pub const MEM_SUBTYPE: u16 = 0x0800;
/// `MEM_TypeMask`.
pub const MEM_TYPEMASK: u16 = 0x0dbf;
/// `MEM_Dyn`.
pub const MEM_DYN: u16 = 0x1000;
/// `MEM_Static`.
pub const MEM_STATIC: u16 = 0x2000;
/// `MEM_Ephem`.
pub const MEM_EPHEM: u16 = 0x4000;
/// `MEM_Agg`.
pub const MEM_AGG: u16 = 0x8000;

/// `LARGEST_INT64`.
pub const LARGEST_INT64: i64 = i64::MAX;
/// `SMALLEST_INT64`.
pub const SMALLEST_INT64: i64 = i64::MIN;

/// The decimal text of `v` (`%lld`) written into `buf`, returned as a slice.
pub fn i64_to_text(v: i64, buf: &mut [u8; 20]) -> &[u8] {
    let mut u = v.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (u % 10) as u8;
        u /= 10;
        if u == 0 {
            break;
        }
    }
    if v < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
}

/// One register (`struct Mem`).
///
/// The layout is fixed (`repr(C)`) so that `flags` sits at a 2-byte (not
/// 4-byte) aligned offset: the compiler then reads it with a 2-byte load,
/// the same width as every write of it. A wider load of a just-written
/// `flags` (which the compiler may otherwise emit) cannot be served by
/// store forwarding and stalls until the store reaches the cache.
#[derive(Debug, Clone, Default)]
#[repr(C)]
pub struct Mem {
    /// `z`/`n`: string or blob bytes (UTF-8 text).
    pub z: Vec<u8>,
    /// `u.i` (also `u.nZero` for `MEM_Zero` blobs).
    pub i: i64,
    /// `u.r`.
    pub r: f64,
    /// `eSubtype`.
    pub e_subtype: u8,
    /// `flags`: `MEM_*` bits.
    pub flags: u16,
}

/// `MemSetTypeFlag(p, f)`.
#[inline]
pub fn mem_set_type_flag(p: &mut Mem, f: u16) {
    p.flags = (p.flags & !(MEM_TYPEMASK | MEM_ZERO)) | f;
}

impl Mem {
    /// A NULL register.
    pub fn null() -> Mem {
        Mem {
            flags: MEM_NULL,
            ..Mem::default()
        }
    }

    /// Back to the state of [`Mem::default`] (`MEM_Undefined`), keeping the
    /// buffer's allocation.
    #[inline]
    pub fn reset(&mut self) {
        self.flags = MEM_UNDEFINED;
        self.i = 0;
        self.r = 0.0;
        self.e_subtype = 0;
        self.z.clear();
    }

    /// Rendering of a `P4_MEM` operand (`sqlite3VdbeDisplayP4`).
    pub fn display_p4(&self) -> Vec<u8> {
        if self.flags & MEM_STR != 0 {
            self.z.clone()
        } else if self.flags & (MEM_INT | MEM_INTREAL) != 0 {
            format!("{}", self.i).into_bytes()
        } else if self.flags & MEM_REAL != 0 {
            crate::util::fpdecode::format(
                self.r,
                16,
                crate::util::fpdecode::XType::Generic,
                false,
                false,
            )
            .into_bytes()
        } else if self.flags & MEM_NULL != 0 {
            b"NULL".to_vec()
        } else {
            b"(blob)".to_vec()
        }
    }

    /// `n`: byte length of the string/blob content.
    #[inline]
    pub fn n(&self) -> usize {
        self.z.len()
    }

    /// `sqlite3VdbeMemSetNull`.
    #[inline]
    pub fn set_null(&mut self) {
        self.flags = MEM_NULL;
    }

    /// `sqlite3VdbeMemSetInt64`.
    #[inline]
    pub fn set_int(&mut self, v: i64) {
        self.i = v;
        self.flags = MEM_INT;
    }

    /// `sqlite3VdbeMemSetDouble` (a NaN becomes NULL).
    #[inline]
    pub fn set_real(&mut self, r: f64) {
        if r.is_nan() {
            self.flags = MEM_NULL;
        } else {
            self.r = r;
            self.flags = MEM_REAL;
        }
    }

    /// `sqlite3VdbeMemSetStr` (UTF-8 text), reusing the buffer.
    pub fn set_str(&mut self, z: &[u8]) {
        self.z.clear();
        self.z.extend_from_slice(z);
        self.flags = MEM_STR | MEM_TERM;
    }

    /// `sqlite3VdbeMemSetStr` with a blob, reusing the buffer.
    pub fn set_blob(&mut self, z: &[u8]) {
        self.z.clear();
        self.z.extend_from_slice(z);
        self.flags = MEM_BLOB;
    }

    /// `sqlite3VdbeMemSetZeroBlob`.
    pub fn set_zero_blob(&mut self, n: i64) {
        self.z.clear();
        self.i = n.max(0);
        self.flags = MEM_BLOB | MEM_ZERO;
    }

    /// `sqlite3VdbeMemShallowCopy` / `sqlite3VdbeMemCopy`: copy the value of
    /// `from` into `self`, reusing `self`'s buffer.
    pub fn copy_from(&mut self, from: &Mem) {
        self.flags = from.flags & !(MEM_DYN | MEM_EPHEM | MEM_STATIC);
        self.i = from.i;
        self.r = from.r;
        self.e_subtype = from.e_subtype;
        if from.flags & (MEM_STR | MEM_BLOB) != 0 {
            self.z.clear();
            self.z.extend_from_slice(&from.z);
        }
    }

    /// `sqlite3VdbeMemExpandBlob`: materialize `MEM_Zero` trailing zeros.
    pub fn expand_blob(&mut self) {
        if self.flags & MEM_ZERO != 0 {
            let n = self.i.max(0) as usize;
            self.z.resize(self.z.len() + n, 0);
            self.flags &= !MEM_ZERO;
        }
    }

    /// `sqlite3VdbeIntValue`.
    pub fn int_value(&self) -> i64 {
        let flags = self.flags;
        if flags & (MEM_INT | MEM_INTREAL) != 0 {
            self.i
        } else if flags & MEM_REAL != 0 {
            sqlite3_real_to_i64(self.r)
        } else if flags & (MEM_STR | MEM_BLOB) != 0 {
            let mut v = 0;
            sqlite3_atoi64(&self.z, &mut v);
            v
        } else {
            0
        }
    }

    /// `sqlite3MemRealValueRC`: the real value of the string content and
    /// `sqlite3AtoF`'s result code.
    pub fn real_value_rc(&self) -> (f64, i32) {
        if self.z.is_empty() {
            return (0.0, 0);
        }
        // The C string is NUL-terminated: an embedded NUL ends the text
        // (as `atof` reads it).
        let (r, rc) = crate::util::fpdecode::atof(&self.z);
        (r, rc as i32)
    }

    /// `sqlite3VdbeRealValue`.
    pub fn real_value(&self) -> f64 {
        if self.flags & MEM_REAL != 0 {
            self.r
        } else if self.flags & (MEM_INT | MEM_INTREAL) != 0 {
            self.i as f64
        } else if self.flags & (MEM_STR | MEM_BLOB) != 0 {
            self.real_value_rc().0
        } else {
            0.0
        }
    }

    /// `sqlite3VdbeBooleanValue`.
    pub fn boolean_value(&self, if_null: bool) -> bool {
        if self.flags & (MEM_INT | MEM_INTREAL) != 0 {
            return self.i != 0;
        }
        if self.flags & MEM_NULL != 0 {
            return if_null;
        }
        self.real_value() != 0.0
    }

    /// `sqlite3VdbeIntegerAffinity`.
    pub fn integer_affinity(&mut self, b_from_text: bool) {
        if self.flags & MEM_INTREAL != 0 {
            mem_set_type_flag(self, MEM_INT);
        } else {
            let ix = sqlite3_real_to_i64(self.r);
            if self.r == ix as f64
                && ix < LARGEST_INT64
                && (!b_from_text || ix > SMALLEST_INT64)
                && (ix != 0 || !self.r.is_sign_negative())
            {
                self.i = ix;
                mem_set_type_flag(self, MEM_INT);
            }
        }
    }

    /// `sqlite3VdbeMemIntegerify`.
    pub fn integerify(&mut self) {
        self.i = self.int_value();
        mem_set_type_flag(self, MEM_INT);
    }

    /// `sqlite3VdbeMemRealify`.
    pub fn realify(&mut self) {
        self.r = self.real_value();
        mem_set_type_flag(self, MEM_REAL);
    }

    /// `sqlite3VdbeMemNumerify`.
    pub fn numerify(&mut self) {
        if self.flags & (MEM_INT | MEM_REAL | MEM_INTREAL | MEM_NULL) == 0 {
            let (r, rc) = self.real_value_rc();
            self.r = r;
            let mut ix = 0i64;
            let ok_int = (rc & 2) == 0 && sqlite3_atoi64(&self.z, &mut ix) < 2;
            if ok_int || {
                ix = sqlite3_real_to_i64(self.r);
                sqlite3_real_same_as_int(self.r, ix)
            } {
                self.i = ix;
                mem_set_type_flag(self, MEM_INT);
            } else {
                mem_set_type_flag(self, MEM_REAL);
            }
        }
        self.flags &= !(MEM_STR | MEM_BLOB | MEM_ZERO);
    }

    /// `sqlite3VdbeMemStringify`: render a numeric value as text.
    pub fn stringify(&mut self, b_force: bool) {
        self.z.clear();
        if self.flags & (MEM_INT | MEM_INTREAL) != 0 {
            let mut buf = [0u8; 20];
            self.z.extend_from_slice(i64_to_text(self.i, &mut buf));
            if self.flags & MEM_INTREAL != 0 {
                self.z.extend_from_slice(b".0");
            }
        } else {
            crate::util::fpdecode::real_to_text_into(self.r, &mut self.z);
        }
        self.flags |= MEM_STR | MEM_TERM;
        if b_force {
            self.flags &= !(MEM_INT | MEM_REAL | MEM_INTREAL);
        }
    }

    /// `applyNumericAffinity` (vdbe.c).
    pub fn apply_numeric_affinity(&mut self, b_try_for_int: bool) {
        match self.numeric_affinity_of() {
            None => return,
            Some(Ok(iv)) => {
                self.i = iv;
                self.flags |= MEM_INT;
            }
            Some(Err(r_value)) => {
                self.r = r_value;
                self.flags |= MEM_REAL;
                if b_try_for_int {
                    self.integer_affinity(true);
                }
            }
        }
        self.flags &= !MEM_STR;
    }

    /// The number `applyNumericAffinity(pMem, 0)` makes of the string
    /// content, without changing the register: `Ok` an integer, `Err` a
    /// real, `None` for a text it leaves as it is.
    pub(crate) fn numeric_affinity_of(&self) -> Option<core::result::Result<i64, f64>> {
        let (r_value, rc) = self.real_value_rc();
        if rc <= 0 || rc & 0x10 != 0 {
            return None;
        }
        let mut iv = 0i64;
        Some(if (rc & 2) == 0 && also_an_int(self, r_value, &mut iv) {
            Ok(iv)
        } else {
            Err(r_value)
        })
    }

    /// `applyAffinity` (vdbe.c).
    pub fn apply_affinity(&mut self, affinity: u8) {
        if affinity >= SQLITE_AFF_NUMERIC {
            if self.flags & MEM_INT == 0 {
                if self.flags & (MEM_REAL | MEM_INTREAL) == 0 {
                    if self.flags & MEM_STR != 0 {
                        self.apply_numeric_affinity(true);
                    }
                } else if affinity <= SQLITE_AFF_REAL {
                    self.integer_affinity(false);
                }
            }
        } else if affinity == SQLITE_AFF_TEXT {
            if self.flags & MEM_STR == 0 && self.flags & (MEM_REAL | MEM_INT | MEM_INTREAL) != 0 {
                self.stringify(true);
            }
            self.flags &= !(MEM_REAL | MEM_INT | MEM_INTREAL);
        }
    }

    /// `sqlite3VdbeMemCast`.
    pub fn cast(&mut self, aff: u8) {
        if self.flags & MEM_NULL != 0 {
            return;
        }
        match aff {
            SQLITE_AFF_BLOB => {
                if self.flags & MEM_BLOB == 0 {
                    self.apply_affinity(SQLITE_AFF_TEXT);
                    if self.flags & MEM_STR != 0 {
                        mem_set_type_flag(self, MEM_BLOB);
                    }
                } else {
                    self.flags &= !(MEM_TYPEMASK & !MEM_BLOB);
                }
            }
            SQLITE_AFF_NUMERIC => self.numerify(),
            SQLITE_AFF_INTEGER => self.integerify(),
            SQLITE_AFF_REAL => self.realify(),
            _ => {
                self.expand_blob();
                self.flags |= (self.flags & MEM_BLOB) >> 3;
                self.apply_affinity(SQLITE_AFF_TEXT);
                self.flags &= !(MEM_INT | MEM_REAL | MEM_INTREAL | MEM_BLOB | MEM_ZERO);
            }
        }
    }

    /// [`cast`](Self::cast) in a database of text encoding `enc`: a blob
    /// holds the bytes of text in that encoding, so CAST of text to BLOB
    /// yields the UTF-16 bytes and a blob read as text or a number is
    /// translated from it (`sqlite3VdbeMemCast` with `pMem->enc`).
    pub fn cast_enc(&mut self, aff: u8, enc: u8) {
        if enc <= SQLITE_UTF8 || self.flags & MEM_NULL != 0 {
            return self.cast(aff);
        }
        let was_blob = self.flags & MEM_BLOB != 0;
        if was_blob && aff != SQLITE_AFF_BLOB {
            self.expand_blob();
            let mut out = Vec::with_capacity(self.z.len());
            sqlite3_vdbe_mem_translate(&self.z, enc, SQLITE_UTF8, &mut out);
            self.z = out;
        }
        self.cast(aff);
        if !was_blob && aff == SQLITE_AFF_BLOB && self.flags & MEM_BLOB != 0 {
            let mut out = Vec::with_capacity(self.z.len() * 2);
            sqlite3_vdbe_mem_translate(&self.z, SQLITE_UTF8, enc, &mut out);
            self.z = out;
        }
    }

    /// `numericType` (vdbe.c): `MEM_Int` / `MEM_Real` / `MEM_Null` of the
    /// value, computing (but not storing in `flags`) a string's number.
    pub fn numeric_type(&mut self) -> u16 {
        if self.flags & (MEM_INT | MEM_REAL | MEM_INTREAL | MEM_NULL) != 0 {
            return self.flags & (MEM_INT | MEM_REAL | MEM_INTREAL | MEM_NULL);
        }
        // computeNumericType
        self.expand_blob();
        let (r, rc) = self.real_value_rc();
        self.r = r;
        let mut ix = 0i64;
        if rc <= 0 {
            if (rc & 2) == 0 && sqlite3_atoi64(&self.z, &mut ix) <= 1 {
                self.i = ix;
                return MEM_INT;
            }
            return MEM_REAL;
        } else if (rc & 2) == 0 && sqlite3_atoi64(&self.z, &mut ix) == 0 {
            self.i = ix;
            return MEM_INT;
        }
        MEM_REAL
    }

    /// `sqlite3_value_type`: 1 INTEGER, 2 FLOAT, 3 TEXT, 4 BLOB, 5 NULL.
    pub fn value_type(&self) -> i32 {
        let f = self.flags;
        if f & MEM_NULL != 0 {
            5
        } else if f & MEM_INT != 0 {
            1
        } else if f & (MEM_REAL | MEM_INTREAL) != 0 {
            2
        } else if f & MEM_STR != 0 {
            3
        } else if f & MEM_BLOB != 0 {
            4
        } else {
            5
        }
    }

    /// The value as a [`Value`] (`sqlite3_column_value` semantics).
    pub fn to_value(&self) -> Value {
        let f = self.flags;
        if f & MEM_NULL != 0 {
            Value::Null
        } else if f & MEM_INT != 0 {
            Value::Integer(self.i)
        } else if f & MEM_INTREAL != 0 {
            Value::Real(self.i as f64)
        } else if f & MEM_REAL != 0 {
            Value::Real(self.r)
        } else if f & MEM_STR != 0 {
            Value::Text(Text::from_bytes(self.z.clone()))
        } else if f & MEM_BLOB != 0 {
            let mut b = self.z.clone();
            if f & MEM_ZERO != 0 {
                b.resize(b.len() + self.i.max(0) as usize, 0);
            }
            Value::Blob(b)
        } else {
            Value::Null
        }
    }

    /// Set from a [`Value`] (`sqlite3_bind_*` semantics).
    #[inline]
    pub fn set_value(&mut self, v: &Value) {
        match v {
            Value::Null => self.set_null(),
            Value::Integer(i) => self.set_int(*i),
            Value::Real(r) => self.set_real(*r),
            Value::Text(t) => self.set_str(t.as_bytes()),
            Value::Blob(b) => self.set_blob(b),
        }
    }
}

/// `alsoAnInt` (vdbe.c).
fn also_an_int(rec: &Mem, r_value: f64, pi: &mut i64) -> bool {
    let iv = sqlite3_real_to_i64(r_value);
    if sqlite3_real_same_as_int(r_value, iv) {
        *pi = iv;
        return true;
    }
    sqlite3_atoi64(&rec.z, pi) == 0
}

/// `sqlite3RealToI64`.
pub fn sqlite3_real_to_i64(r: f64) -> i64 {
    if r < -9223372036854774784.0 {
        return SMALLEST_INT64;
    }
    if r > 9223372036854774784.0 {
        return LARGEST_INT64;
    }
    r as i64
}

/// `sqlite3RealSameAsInt`.
pub fn sqlite3_real_same_as_int(r1: f64, i: i64) -> bool {
    let r2 = i as f64;
    r1 == 0.0
        || (r1.to_bits() == r2.to_bits() && (-2251799813685248..2251799813685248).contains(&i))
}

/// `sqlite3Atoi64` (UTF-8): convert decimal text to an `i64`.
///
/// Returns -1 (no digits), 0 (ok), 1 (trailing non-space text), 2 (too large
/// or malformed), 3 (exactly 9223372036854775808).
pub fn sqlite3_atoi64(z: &[u8], p_num: &mut i64) -> i32 {
    let z_end = z.len();
    let is_space = |c: u8| matches!(c, b' ' | b'\t' | b'\n' | 0x0c | b'\r');
    let mut p = 0usize;
    while p < z_end && is_space(z[p]) {
        p += 1;
    }
    let mut neg = false;
    if p < z_end {
        if z[p] == b'-' {
            neg = true;
            p += 1;
        } else if z[p] == b'+' {
            p += 1;
        }
    }
    let z_start = p;
    while p < z_end && z[p] == b'0' {
        p += 1;
    }
    let mut u: u64 = 0;
    let mut i = 0usize;
    while p + i < z_end {
        let c = z[p + i].wrapping_sub(b'0');
        if c > 9 {
            break;
        }
        u = u.wrapping_mul(10).wrapping_add(c as u64);
        i += 1;
    }
    if u > LARGEST_INT64 as u64 {
        *p_num = if neg { SMALLEST_INT64 } else { LARGEST_INT64 };
    } else if neg {
        *p_num = (u as i64).wrapping_neg();
    } else {
        *p_num = u as i64;
    }
    let mut rc = 0;
    if i == 0 && z_start == p {
        rc = -1;
    } else if p + i < z_end {
        let mut jj = i;
        loop {
            if !is_space(z[p + jj]) {
                rc = 1;
                break;
            }
            jj += 1;
            if p + jj >= z_end {
                break;
            }
        }
    }
    if i < 19 {
        rc
    } else {
        let j = if i > 19 {
            1
        } else {
            // compare2pow63
            let pow63 = b"922337203685477580";
            let mut c: i32 = 0;
            let mut k = 0;
            while c == 0 && k < 18 {
                c = (z[p + k] as i32 - pow63[k] as i32) * 10;
                k += 1;
            }
            if c == 0 {
                c = z[p + 18] as i32 - b'8' as i32;
            }
            c
        };
        if j < 0 {
            rc
        } else {
            *p_num = if neg { SMALLEST_INT64 } else { LARGEST_INT64 };
            if j > 0 {
                2
            } else if neg {
                rc
            } else {
                3
            }
        }
    }
}

/// `sqlite3IntFloatCompare`: compare an integer with a real, returning
/// negative/zero/positive as `i` is less than/equal/greater than `r`.
pub fn sqlite3_int_float_compare(i: i64, r: f64) -> i32 {
    if r.is_nan() {
        // SQLite never stores a NaN; treat as larger (C: `r` NaN makes the
        // comparisons below false, returning +1).
        return 1;
    }
    match crate::value::int_float_cmp(i, r) {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// `SQLITE_UTF8`.
pub const SQLITE_UTF8: u8 = 1;
/// `SQLITE_UTF16LE`.
pub const SQLITE_UTF16LE: u8 = 2;
/// `SQLITE_UTF16BE`.
pub const SQLITE_UTF16BE: u8 = 3;

/// `sqlite3Utf8Trans1`: the payload bits of a UTF-8 lead byte `0xc0..`.
const UTF8_TRANS1: [u8; 64] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
];

/// `sqlite3VdbeMemTranslate` of a byte string: append `z`, text in
/// encoding `from`, to `out` in encoding `to` (`SQLITE_UTF8`,
/// `SQLITE_UTF16LE` or `SQLITE_UTF16BE`; 0 counts as UTF-8). The C code's
/// lenient decoding is kept: invalid UTF-8 reads as U+FFFD or the raw
/// byte value, an unpaired surrogate passes through, and a trailing odd
/// byte of UTF-16 is dropped.
///
/// The registers hold UTF-8 where SQLite's would hold text in the
/// database encoding, so an unpaired UTF-16 surrogate read from a record
/// (or a blob CAST to text) is held as its 3-byte UTF-8 form: this
/// translation to UTF-16 gives it back as the raw unit, so the value is
/// stored byte for byte as SQLite stores it. (A function's result is
/// translated as SQLite translates it, see [`Mem::text_round_trip`].)
pub fn sqlite3_vdbe_mem_translate(z: &[u8], from: u8, to: u8, out: &mut Vec<u8>) {
    translate(z, from, to, out, true);
}

/// [`sqlite3_vdbe_mem_translate`]; `keep_surrogates`: the 3-byte UTF-8 form
/// of a surrogate becomes that UTF-16 unit, not U+FFFD.
fn translate(z: &[u8], from: u8, to: u8, out: &mut Vec<u8>, keep_surrogates: bool) {
    let from = from.max(SQLITE_UTF8);
    let to = to.max(SQLITE_UTF8);
    if from == to {
        out.extend_from_slice(z);
        return;
    }
    if from != SQLITE_UTF8 && to != SQLITE_UTF8 {
        // UTF-16 little <-> big endian: swap the bytes of each unit.
        for c in z.as_chunks::<2>().0 {
            out.push(c[1]);
            out.push(c[0]);
        }
        return;
    }
    if from == SQLITE_UTF8 {
        out.reserve(z.len() * 2);
        let mut i = 0;
        while i < z.len() {
            // READ_UTF8
            let start = i;
            let mut c = z[i] as u32;
            i += 1;
            if c >= 0xc0 {
                c = UTF8_TRANS1[(c - 0xc0) as usize] as u32;
                while i < z.len() && z[i] & 0xc0 == 0x80 {
                    c = (c << 6).wrapping_add(0x3f & z[i] as u32);
                    i += 1;
                }
                let raw_unit = keep_surrogates && i - start == 3 && c & 0xFFFF_F800 == 0xD800;
                if c < 0x80 || (c & 0xFFFF_F800 == 0xD800 && !raw_unit) {
                    c = 0xFFFD;
                }
            }
            // WRITE_UTF16LE / WRITE_UTF16BE, as little-endian unit pairs.
            let (units, n) = if c <= 0xFFFF {
                ([(c & 0xff) as u8, ((c >> 8) & 0xff) as u8, 0, 0], 2)
            } else {
                let d = c.wrapping_sub(0x10000);
                (
                    [
                        (((c >> 10) & 0x3f) + ((d >> 10) & 0xc0)) as u8,
                        (0xd8 + ((d >> 18) & 0x03)) as u8,
                        (c & 0xff) as u8,
                        (0xdc + ((c >> 8) & 0x03)) as u8,
                    ],
                    4,
                )
            };
            for k in (0..n).step_by(2) {
                if to == SQLITE_UTF16LE {
                    out.push(units[k]);
                    out.push(units[k + 1]);
                } else {
                    out.push(units[k + 1]);
                    out.push(units[k]);
                }
            }
        }
        return;
    }
    // UTF-16 -> UTF-8.
    let unit = |c: &[u8]| -> u32 {
        if from == SQLITE_UTF16LE {
            c[0] as u32 | (c[1] as u32) << 8
        } else {
            (c[0] as u32) << 8 | c[1] as u32
        }
    };
    let z = &z[..z.len() & !1];
    out.reserve(z.len() * 2);
    let mut i = 0;
    while i < z.len() {
        let mut c = unit(&z[i..]);
        i += 2;
        // READ_UTF16: a surrogate takes the next unit along. Only a high
        // surrogate followed by a low one is combined here: any other
        // surrogate stays one unit (its 3-byte UTF-8 form, which the
        // translation back to UTF-16 restores), so a value read from a
        // record is written back byte for byte, as SQLite (which keeps the
        // UTF-16 bytes) writes it.
        if (0xd800..0xdc00).contains(&c) && i < z.len() && (0xdc00..0xe000).contains(&unit(&z[i..]))
        {
            let c2 = unit(&z[i..]);
            i += 2;
            c = (c2 & 0x03FF) + ((c & 0x003F) << 10) + (((c & 0x03C0) + 0x0040) << 10);
        }
        // WRITE_UTF8
        if c < 0x80 {
            out.push(c as u8);
        } else if c < 0x800 {
            out.push(0xC0 + ((c >> 6) & 0x1F) as u8);
            out.push(0x80 + (c & 0x3F) as u8);
        } else if c < 0x10000 {
            out.push(0xE0 + ((c >> 12) & 0x0F) as u8);
            out.push(0x80 + ((c >> 6) & 0x3F) as u8);
            out.push(0x80 + (c & 0x3F) as u8);
        } else {
            out.push(0xF0 + ((c >> 18) & 0x07) as u8);
            out.push(0x80 + ((c >> 12) & 0x3F) as u8);
            out.push(0x80 + ((c >> 6) & 0x3F) as u8);
            out.push(0x80 + (c & 0x3F) as u8);
        }
    }
}

impl Mem {
    /// The text of a register read from a record in encoding `enc`
    /// (`OP_Column` in a UTF-16 database): translated in place to UTF-8.
    pub fn text_from_enc(&mut self, enc: u8) {
        if enc > SQLITE_UTF8 && self.flags & MEM_STR != 0 {
            let mut out = Vec::with_capacity(self.z.len());
            sqlite3_vdbe_mem_translate(&self.z, enc, SQLITE_UTF8, &mut out);
            self.z = out;
        }
    }
}

impl Mem {
    /// A function's text result in a UTF-16 database
    /// (`sqlite3VdbeChangeEncoding(pOut, ENC(db))`): what the register
    /// would read back after the translation to `enc` (invalid UTF-8, e.g.
    /// encoded surrogates, becomes U+FFFD).
    pub fn text_round_trip(&mut self, enc: u8) {
        if enc > SQLITE_UTF8 && self.flags & MEM_STR != 0 && core::str::from_utf8(&self.z).is_err()
        {
            let mut z16 = Vec::with_capacity(self.z.len() * 2);
            translate(&self.z, SQLITE_UTF8, enc, &mut z16, false);
            self.z.clear();
            sqlite3_vdbe_mem_translate(&z16, enc, SQLITE_UTF8, &mut self.z);
        }
    }
}

/// BINARY order of two UTF-8 strings in encoding `enc`: `memcmp` of their
/// translations (UTF-16 orders differently from UTF-8 above U+007F).
pub fn binary_cmp_enc(a: &[u8], b: &[u8], enc: u8) -> Ordering {
    if enc <= SQLITE_UTF8 {
        return bytes_cmp(a, b);
    }
    let mut x = Vec::with_capacity(a.len() * 2);
    let mut y = Vec::with_capacity(b.len() * 2);
    sqlite3_vdbe_mem_translate(a, SQLITE_UTF8, enc, &mut x);
    sqlite3_vdbe_mem_translate(b, SQLITE_UTF8, enc, &mut y);
    bytes_cmp(&x, &y)
}

/// Compare two UTF-8 strings under a collating sequence
/// (`vdbeCompareMemString` → `CollSeq.xCmp`). A BINARY sequence of a
/// UTF-16 database (`pColl->enc`) compares the strings in UTF-16.
pub fn coll_compare(coll: &CollSeq, a: &[u8], b: &[u8]) -> i32 {
    let o = match &coll.coll {
        Collation::Binary if coll.enc > SQLITE_UTF8 => binary_cmp_enc(a, b, coll.enc),
        Collation::Binary => bytes_cmp(a, b),
        Collation::NoCase => crate::value::nocase_cmp(a, b),
        Collation::RTrim => {
            let t = |s: &[u8]| s.len() - s.iter().rev().take_while(|&&c| c == b' ').count();
            bytes_cmp(&a[..t(a)], &b[..t(b)])
        }
        // The comparator the sequence carries (P4_COLLSEQ / KeyInfo), called
        // with the text in the encoding it was registered for.
        Collation::Custom(c) => c.compare(a, b),
    };
    ord_i32(o)
}

#[inline]
fn ord_i32(o: Ordering) -> i32 {
    match o {
        Ordering::Less => -1,
        Ordering::Equal => 0,
        Ordering::Greater => 1,
    }
}

/// `isAllZero`.
fn is_all_zero(z: &[u8]) -> bool {
    z.iter().all(|&b| b == 0)
}

/// `sqlite3BlobCompare`.
pub fn sqlite3_blob_compare(b1: &Mem, b2: &Mem) -> i32 {
    let n1 = b1.n() as i64;
    let n2 = b2.n() as i64;
    if (b1.flags | b2.flags) & MEM_ZERO != 0 {
        if b1.flags & b2.flags & MEM_ZERO != 0 {
            return (b1.i - b2.i).signum() as i32;
        } else if b1.flags & MEM_ZERO != 0 {
            if !is_all_zero(&b2.z) {
                return -1;
            }
            return (b1.i - n2).signum() as i32;
        } else {
            if !is_all_zero(&b1.z) {
                return 1;
            }
            return (n1 - b2.i).signum() as i32;
        }
    }
    ord_i32(bytes_cmp(&b1.z, &b2.z))
}

/// `memcmp(a, b, min(n1, n2))` (as an `Ordering`) for the common prefix of
/// `a` and `b`. An empty prefix is decided here without calling `memcmp`:
/// an empty `Vec`'s pointer is dangling, and the vectorised `memcmp` of
/// some C libraries handles that with a masked load that the CPU completes
/// through a slow microcode assist (hundreds of cycles per comparison).
#[inline]
pub fn memcmp_prefix(a: &[u8], b: &[u8]) -> Ordering {
    let n = a.len().min(b.len());
    if n == 0 {
        return Ordering::Equal;
    }
    a[..n].cmp(&b[..n])
}

/// Byte-wise comparison of `a` and `b` (shorter first on a common
/// prefix), without calling `memcmp` for an empty prefix
/// ([`memcmp_prefix`]).
#[inline]
pub fn bytes_cmp(a: &[u8], b: &[u8]) -> Ordering {
    match memcmp_prefix(a, b) {
        Ordering::Equal => a.len().cmp(&b.len()),
        o => o,
    }
}

/// [`sqlite3_mem_compare`] of two fields of a key whose `KeyInfo.enc` is
/// `enc`: a field with no collating sequence (BINARY) compares two
/// strings in that encoding.
#[inline]
pub fn sqlite3_mem_compare_enc(m1: &Mem, m2: &Mem, coll: Option<&CollSeq>, enc: u8) -> i32 {
    if enc > SQLITE_UTF8
        && coll.is_none()
        && m1.flags & m2.flags & MEM_STR != 0
        && (m1.flags | m2.flags) & (MEM_NULL | MEM_INT | MEM_REAL | MEM_INTREAL) == 0
    {
        return ord_i32(binary_cmp_enc(&m1.z, &m2.z, enc));
    }
    sqlite3_mem_compare(m1, m2, coll)
}

/// `sqlite3MemCompare`.
pub fn sqlite3_mem_compare(m1: &Mem, m2: &Mem, coll: Option<&CollSeq>) -> i32 {
    let f1 = m1.flags;
    let f2 = m2.flags;
    let combined = f1 | f2;
    if combined & MEM_NULL != 0 {
        return (f2 & MEM_NULL) as i32 - (f1 & MEM_NULL) as i32;
    }
    if combined & (MEM_INT | MEM_REAL | MEM_INTREAL) != 0 {
        if f1 & f2 & (MEM_INT | MEM_INTREAL) != 0 {
            return ord_i32(m1.i.cmp(&m2.i));
        }
        if f1 & f2 & MEM_REAL != 0 {
            if m1.r < m2.r {
                return -1;
            }
            if m1.r > m2.r {
                return 1;
            }
            return 0;
        }
        if f1 & (MEM_INT | MEM_INTREAL) != 0 {
            if f2 & MEM_REAL != 0 {
                return sqlite3_int_float_compare(m1.i, m2.r);
            } else if f2 & (MEM_INT | MEM_INTREAL) != 0 {
                return ord_i32(m1.i.cmp(&m2.i));
            } else {
                return -1;
            }
        }
        if f1 & MEM_REAL != 0 {
            if f2 & (MEM_INT | MEM_INTREAL) != 0 {
                return -sqlite3_int_float_compare(m2.i, m1.r);
            } else {
                return -1;
            }
        }
        return 1;
    }
    if combined & MEM_STR != 0 {
        if f1 & MEM_STR == 0 {
            return 1;
        }
        if f2 & MEM_STR == 0 {
            return -1;
        }
        if let Some(c) = coll {
            return coll_compare(c, &m1.z, &m2.z);
        }
    }
    sqlite3_blob_compare(m1, m2)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atoi64_codes() {
        let mut v = 0;
        assert_eq!(sqlite3_atoi64(b"123", &mut v), 0);
        assert_eq!(v, 123);
        assert_eq!(sqlite3_atoi64(b" 12 ", &mut v), 0);
        assert_eq!(sqlite3_atoi64(b"12x", &mut v), 1);
        assert_eq!(sqlite3_atoi64(b"x", &mut v), -1);
        assert_eq!(sqlite3_atoi64(b"9223372036854775808", &mut v), 3);
        assert_eq!(sqlite3_atoi64(b"-9223372036854775808", &mut v), 0);
        assert_eq!(v, i64::MIN);
        assert_eq!(sqlite3_atoi64(b"99999999999999999999", &mut v), 2);
    }

    #[test]
    fn affinity() {
        let mut m = Mem::default();
        m.set_str(b"12");
        m.apply_affinity(SQLITE_AFF_NUMERIC);
        assert_eq!(m.flags & MEM_INT, MEM_INT);
        assert_eq!(m.i, 12);
        m.set_str(b"1.5");
        m.apply_affinity(SQLITE_AFF_INTEGER);
        assert_eq!(m.flags & MEM_REAL, MEM_REAL);
        m.set_str(b"3.0");
        m.apply_affinity(SQLITE_AFF_NUMERIC);
        assert_eq!(m.flags & MEM_INT, MEM_INT);
        m.set_int(5);
        m.apply_affinity(SQLITE_AFF_TEXT);
        assert_eq!(m.flags & MEM_STR, MEM_STR);
        assert_eq!(m.z, b"5");
        m.set_real(2.5);
        m.stringify(false);
        assert_eq!(m.z, b"2.5");
    }
}
