//! `OP_Function` / `OP_PureFunc` (vdbe.c): calling a scalar SQL function.
//!
//! The `P4_FUNCCTX` operand names the `FuncDef` resolved at compile time
//! (`codegen::func`) and the argument count; the arguments are the registers
//! `p2..p2+argc-1` and the result goes to `p3`. The function *bodies* are
//! graphitesql's built-in implementations (`crate::func::call_scalar`),
//! called with the argument values directly.
//!
//! Three kinds of `FuncDef` have their own bodies: a function a virtual
//! table overloaded (`FuncDef::vtab_func`, from `xFindFunction`), which is
//! called with a `VtabCtx`; a placeholder of `sqlite3_overload_function`,
//! which fails; and the geopoly functions (`crate::vtab::vm_geopoly`).
//!
//! Subtypes: the built-in learns which argument registers carry the JSON
//! subtype (`'J'`, set by a JSON function with `SQLITE_RESULT_SUBTYPE`); a
//! result is given the JSON subtype when the function has
//! `SQLITE_RESULT_SUBTYPE` and produced a JSON value
//! (`func::result_has_json_subtype`).

use super::exec::{VdbeEnv, VdbeExec};
use super::mem::{
    MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, MEM_SUBTYPE, MEM_TERM, MEM_ZERO,
    Mem,
};
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::func::ops as eval;
use crate::func::{ScalarCtx, call_scalar, result_has_json_subtype};
use crate::value::{Collation, Value, cmp_values_coll_ref};
use crate::vm::codegen::func::{SQLITE_FUNC_BUILTIN, SQLITE_FUNC_NEEDCOLL, SQLITE_RESULT_SUBTYPE};
use crate::vm::codegen::vtab::VtabCtx;
use crate::vm::opcodes::OP_CollSeq;
use alloc::string::String;
use alloc::vec::Vec;

/// `JSON_SUBTYPE` (json.c): the subtype of JSON text values (`'J'`).
const JSON_SUBTYPE: u8 = 74;

/// Whether register `m` holds a text value with the JSON subtype.
fn is_json(m: &Mem) -> bool {
    m.flags & MEM_SUBTYPE != 0 && m.e_subtype == JSON_SUBTYPE && m.flags & MEM_STR != 0
}

impl VdbeExec<'_> {
    /// The error of `sqlite3NotPureFunc` when the date/time function `name`
    /// called by the `OP_PureFunc` `op` (arguments at `p2..p2+argc`) reads
    /// the clock, else `None`.
    fn not_pure_date_call(
        &self,
        op: &VdbeOp,
        name: &str,
        p2: usize,
        argc: usize,
    ) -> Option<String> {
        let (dates, modifiers): (core::ops::Range<usize>, core::ops::Range<usize>) = match name {
            "date" | "time" | "datetime" | "julianday" | "unixepoch" => {
                (p2..p2 + argc.min(1), p2 + argc.min(1)..p2 + argc)
            }
            "strftime" if argc >= 1 => (p2 + 1..p2 + argc.min(2), p2 + argc.min(2)..p2 + argc),
            "timediff" => (p2..p2 + argc, p2 + argc..p2 + argc),
            _ => return None,
        };
        let text = |i: usize| {
            let m = &self.a_mem[i];
            (m.flags & MEM_STR != 0
                && m.flags & (MEM_NULL | MEM_BLOB | MEM_INT | MEM_INTREAL | MEM_REAL) == 0)
                .then_some(&m.z[..])
        };
        let clock = dates.is_empty()
            || dates.clone().any(|i| {
                text(i).is_some_and(|z| {
                    z.eq_ignore_ascii_case(b"now")
                        || z.eq_ignore_ascii_case(b"subsec")
                        || z.eq_ignore_ascii_case(b"subsecond")
                })
            })
            || modifiers.clone().any(|i| {
                text(i).is_some_and(|z| {
                    z.eq_ignore_ascii_case(b"localtime") || z.eq_ignore_ascii_case(b"utc")
                })
            });
        if !clock {
            return None;
        }
        use crate::vm::codegen::resolve::{NC_GenCol, NC_IsCheck};
        let ctx = if op.p5 & NC_IsCheck as u16 != 0 {
            "a CHECK constraint"
        } else if op.p5 & NC_GenCol as u16 != 0 {
            "a generated column"
        } else {
            "an index"
        };
        Some(alloc::format!("non-deterministic use of {name}() in {ctx}"))
    }

    /// `length()` of a string and `like()` / `glob()` of two strings in a
    /// UTF-8 database: what [`op_function`](Self::op_function) does first,
    /// without its set-up. `false` (nothing done) for every other call.
    #[inline(never)]
    pub(crate) fn function_fast(&mut self, op: &VdbeOp, env: &VdbeEnv) -> bool {
        let P4::FuncCtx(def, argc) = &op.p4 else {
            return false;
        };
        if self.p.enc > super::mem::SQLITE_UTF8 || def.vtab_func.is_some() {
            return false;
        }
        let p2 = op.p2 as usize;
        let text_only = |f: u16| {
            f & MEM_STR != 0 && f & (MEM_NULL | MEM_BLOB | MEM_INT | MEM_INTREAL | MEM_REAL) == 0
        };
        let v = match (*argc, def.name.as_str()) {
            (1, "length") => match self.a_mem.get(p2) {
                Some(m) if text_only(m.flags) && m.flags & MEM_ZERO == 0 => {
                    utf8_char_count(&m.z) as i64
                }
                _ => return false,
            },
            (2, name @ ("like" | "glob")) => match self.a_mem.get(p2..p2 + 2) {
                Some([pat, txt]) if text_only(pat.flags) && text_only(txt.flags) => {
                    let m = if name == "like" {
                        eval::like_match_escape_bytes(
                            &pat.z,
                            &txt.z,
                            None,
                            env.func_host.is_some_and(|s| s.case_sensitive_like()),
                        )
                    } else {
                        eval::glob_match_bytes(&pat.z, &txt.z)
                    };
                    m as i64
                }
                _ => return false,
            },
            _ => return false,
        };
        let Some(out) = self.a_mem.get_mut(op.p3 as usize) else {
            return false;
        };
        out.set_int(v);
        true
    }

    /// `case OP_Function` / `case OP_PureFunc`.
    pub(crate) fn op_function(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let P4::FuncCtx(def, argc) = &op.p4 else {
            return Err(Error::Error("vm: OP_Function without P4_FUNCCTX".into()));
        };
        let argc = *argc as usize;
        let p2 = op.p2 as usize;
        // In a UTF-16 database a text value's bytes (`sqlite3_value_blob` /
        // `sqlite3_value_bytes`) are its UTF-16 bytes: hexFunc and
        // octet_length see those, not the register's UTF-8.
        if self.p.enc > super::mem::SQLITE_UTF8
            && argc == 1
            && (def.name == "hex" || def.name == "octet_length")
        {
            let m = &self.a_mem[p2];
            if m.flags & MEM_STR != 0
                && m.flags & (MEM_NULL | MEM_BLOB | MEM_INT | MEM_INTREAL | MEM_REAL) == 0
            {
                let mut z = Vec::with_capacity(m.z.len() * 2);
                super::mem::sqlite3_vdbe_mem_translate(
                    &m.z,
                    super::mem::SQLITE_UTF8,
                    self.p.enc,
                    &mut z,
                );
                let out = &mut self.a_mem[op.p3 as usize];
                if def.name == "hex" {
                    const HEX: &[u8; 16] = b"0123456789ABCDEF";
                    let h: Vec<u8> = z
                        .iter()
                        .flat_map(|&b| [HEX[(b >> 4) as usize], HEX[(b & 15) as usize]])
                        .collect();
                    out.set_str(&h);
                } else {
                    out.set_int(z.len() as i64);
                }
                out.flags &= !MEM_SUBTYPE;
                return Ok(());
            }
        }
        // `sqlite3NotPureFunc` (date.c): a date/time function asked for the
        // current time ('now', no time value, 'localtime'/'utc') where it
        // must be deterministic (a CHECK constraint, generated column or
        // index expression: `OP_PureFunc`).
        if op.opcode == crate::vm::opcodes::OP_PureFunc
            && let Some(msg) = self.not_pure_date_call(op, &def.name, p2, argc)
        {
            return Err(Error::Error(msg));
        }
        // A function overloaded by a virtual table (xFindFunction): its
        // xSFunc, with the connection the module reads through.
        if let Some(f) = &def.vtab_func {
            let args: Vec<Mem> = self.a_mem[p2..p2 + argc].to_vec();
            let mut out = Mem::null();
            let mut ctx = VtabCtx {
                env,
                db_names: &self.p.vtab_db_names,
                on_conflict: 0,
                nochange: false,
                db_flags: self.p.vtab_db_flags,
            };
            let r = (f.0)(&mut ctx, &args, &mut out);
            // The rows the module's nested statements changed (FTS3's
            // `optimize()` merging segments) count in total_changes().
            if let Some(vt) = &f.1 {
                self.s.prog.n_sub_change += vt.module.take_shadow_changes();
            }
            r?;
            self.a_mem[op.p3 as usize] = out;
            return Ok(());
        }
        // likeFunc (func.c) of LIKE / GLOB over two text operands: match the
        // register bytes directly (what the evaluator's `like` / `glob` do
        // after their conversions). Built-ins take precedence over
        // application functions of the same name, so this is always them.
        if argc == 2 && (def.name == "like" || def.name == "glob") {
            let (pat, txt) = (&self.a_mem[p2], &self.a_mem[p2 + 1]);
            let text_only = |f: u16| {
                f & MEM_STR != 0
                    && f & (MEM_NULL | MEM_BLOB | MEM_INT | MEM_INTREAL | MEM_REAL) == 0
            };
            if text_only(pat.flags) && text_only(txt.flags) {
                let m = if def.name == "like" {
                    eval::like_match_escape_bytes(
                        &pat.z,
                        &txt.z,
                        None,
                        env.func_host.is_some_and(|s| s.case_sensitive_like()),
                    )
                } else {
                    eval::glob_match_bytes(&pat.z, &txt.z)
                };
                let out = &mut self.a_mem[op.p3 as usize];
                out.set_int(m as i64);
                out.flags &= !MEM_SUBTYPE;
                return Ok(());
            }
        }
        // Overload placeholders and the fts5 / geopoly functions are not
        // built-ins (SQLITE_FUNC_BUILTIN): skip their name lookups for those.
        if def.func_flags & SQLITE_FUNC_BUILTIN == 0 {
            // The placeholder of sqlite3_overload_function (sqlite3InvalidFunction).
            if crate::vm::codegen::func::is_overload_placeholder(def) {
                // The message names the function as registered: main.c
                // overloads "MATCH" in upper case.
                let name = if def.name.eq_ignore_ascii_case("match") {
                    "MATCH"
                } else {
                    def.name.as_str()
                };
                return Err(Error::Error(alloc::format!(
                    "unable to use function {name} in the requested context"
                )));
            }
            // The fts5 SQL functions (fts5_main.c).
            #[cfg(feature = "fts5")]
            if let Some(f) = crate::vtab::vm_fts5::table::scalar_function(&def.name) {
                let mut r = Mem::null();
                f(&self.a_mem[p2..p2 + argc], &mut r)?;
                self.a_mem[op.p3 as usize] = r;
                return Ok(());
            }
            // fts3_tokenizer() (fts3_tokenizer.c).
            if def.name == "fts3_tokenizer" {
                let mut r = Mem::null();
                crate::vtab::vm_fts3::tokenizer::fts3_tokenizer_func(
                    &self.a_mem[p2..p2 + argc],
                    &mut r,
                )?;
                self.a_mem[op.p3 as usize] = r;
                return Ok(());
            }
            // The geopoly SQL functions (geopoly.c).
            if let Some(f) = crate::vtab::vm_geopoly::scalar_function(&def.name) {
                let mut r = Mem::null();
                f(&self.a_mem[p2..p2 + argc], &mut r)?;
                self.a_mem[op.p3 as usize] = r;
                return Ok(());
            }
            // The rtree.c SQL functions: rtreenode(), rtreedepth().
            if let Some(f) = crate::vtab::vm_rtree::scalar_function(&def.name) {
                let mut r = Mem::null();
                f(&self.a_mem[p2..p2 + argc], &mut r)?;
                self.a_mem[op.p3 as usize] = r;
                return Ok(());
            }
            // rtreecheck(), which reads the database.
            if def.name == "rtreecheck" {
                let args: Vec<Mem> = self.a_mem[p2..p2 + argc].to_vec();
                let mut r = Mem::null();
                let mut ctx = VtabCtx {
                    env,
                    db_names: &self.p.vtab_db_names,
                    on_conflict: 0,
                    nochange: false,
                    db_flags: self.p.vtab_db_flags,
                };
                crate::vtab::vm_rtree::rtreecheck_func(&mut ctx, &args, &mut r)?;
                self.a_mem[op.p3 as usize] = r;
                return Ok(());
            }
        }
        // lengthFunc (func.c) of a NULL, text or blob register.
        if argc == 1 && def.name == "length" {
            let m = &self.a_mem[p2];
            let f = m.flags;
            let n = if f & MEM_NULL != 0 {
                None
            } else if f & (MEM_INT | MEM_INTREAL | MEM_REAL | MEM_ZERO) != 0 {
                Some(-1)
            } else if f & MEM_BLOB != 0 {
                Some(m.z.len() as i64)
            } else if f & MEM_STR != 0 {
                // Characters up to the first NUL (UTF-8 lead bytes).
                Some(utf8_char_count(&m.z) as i64)
            } else {
                Some(-1)
            };
            if n != Some(-1) {
                let out = &mut self.a_mem[op.p3 as usize];
                match n {
                    Some(n) => out.set_int(n),
                    None => out.set_null(),
                }
                out.flags &= !MEM_SUBTYPE;
                return Ok(());
            }
        }
        // The argument values, in the buffer kept for every call (its text
        // and blob allocations reused); the arguments a function reads as
        // text are first given their text form in the register, as
        // `sqlite3_value_text` of the `apArg[]` register does.
        let text_mask = if self.p.enc <= super::mem::SQLITE_UTF8 {
            text_arg_mask(&def.name)
        } else {
            0
        };
        if text_mask != 0 {
            stringify_args(&mut self.a_mem[p2..p2 + argc], text_mask);
        }
        let mut args = core::mem::take(&mut self.s.fn_args);
        fill_args(
            &mut args,
            &mut self.s.fn_bufs,
            &self.a_mem[p2..p2 + argc],
            text_mask,
        );
        let r = self.op_function_call(op, env, def, argc, &mut args);
        self.s.fn_args = args;
        r
    }

    /// The rest of [`op_function`](Self::op_function), with the argument
    /// values `args`.
    fn op_function_call(
        &mut self,
        op: &VdbeOp,
        env: &mut VdbeEnv,
        def: &crate::vm::schema::FuncDef,
        argc: usize,
        args: &mut [Value],
    ) -> Result<()> {
        let p2 = op.p2 as usize;
        // In a UTF-16 database `sqlite3_value_text` of a blob reads its bytes
        // as text in the database encoding: the string functions that take
        // their arguments as text see the translated string.
        if self.p.enc > super::mem::SQLITE_UTF8
            && matches!(
                def.name.as_str(),
                "replace" | "trim" | "ltrim" | "rtrim" | "printf" | "format"
            )
        {
            for a in args.iter_mut() {
                if let Value::Blob(b) = a {
                    let mut z = Vec::with_capacity(b.len());
                    super::mem::sqlite3_vdbe_mem_translate(
                        b,
                        self.p.enc,
                        super::mem::SQLITE_UTF8,
                        &mut z,
                    );
                    *a = Value::Text(crate::value::Text::from_bytes(z));
                }
            }
        }
        // The arguments carrying the JSON subtype (none, usually).
        let json_args: Vec<bool> = if self.a_mem[p2..p2 + argc].iter().any(is_json) {
            self.a_mem[p2..p2 + argc].iter().map(is_json).collect()
        } else {
            Vec::new()
        };
        // `pCtx->pColl` of a SQLITE_FUNC_NEEDCOLL function: the collation
        // of the OP_CollSeq just before this instruction.
        let coll = if def.func_flags & SQLITE_FUNC_NEEDCOLL != 0 {
            (self.pc as usize)
                .checked_sub(2)
                .and_then(|i| self.p.a_op.get(i))
                .filter(|prev| prev.opcode == OP_CollSeq)
                .and_then(|prev| match &prev.p4 {
                    P4::CollSeq(c) => Some(c.coll.clone()),
                    _ => None,
                })
                .unwrap_or_default()
        } else {
            Collation::Binary
        };
        if def.func_flags & SQLITE_FUNC_NEEDCOLL != 0 && (def.name == "min" || def.name == "max") {
            // minmaxFunc (func.c), honouring the collation.
            let mask = if def.name == "min" { 0 } else { -1 };
            let out = &mut self.a_mem[op.p3 as usize];
            if args.iter().any(|v| matches!(v, Value::Null)) {
                out.set_null();
            } else if !args.is_empty() {
                let mut best = 0;
                for i in 1..args.len() {
                    let cmp = match cmp_values_coll_ref(&args[best], &args[i], &coll) {
                        core::cmp::Ordering::Less => -1,
                        core::cmp::Ordering::Equal => 0,
                        core::cmp::Ordering::Greater => 1,
                    };
                    if (cmp ^ mask) >= 0 {
                        best = i;
                    }
                }
                out.set_value(&args[best]);
                // sqlite3_result_value: the subtype comes along.
                if json_args.get(best) == Some(&true) {
                    out.e_subtype = JSON_SUBTYPE;
                    out.flags |= MEM_SUBTYPE;
                    return Ok(());
                }
            }
            out.flags &= !MEM_SUBTYPE;
            return Ok(());
        }
        // changes() in a trigger program: `db->nChange` as its last
        // OP_ResetCount set it.
        if def.name == "changes"
            && argc == 0
            && let Some(n) = self.s.prog.db_change
        {
            let out = &mut self.a_mem[op.p3 as usize];
            out.set_int(n);
            out.flags &= !MEM_SUBTYPE;
            return Ok(());
        }
        // trimFunc / substrFunc of a text or blob: the result is cut out of
        // the argument's buffer, which becomes the result register's (whose
        // old buffer goes back to the argument buffers).
        if let Some(r) = crate::func::first_arg_slice(&def.name, args) {
            let out_reg = op.p3 as usize;
            match r? {
                None => self.a_mem[out_reg].set_null(),
                Some((blob, lo, hi)) => {
                    let mut buf = match core::mem::take(&mut args[0]) {
                        Value::Text(t) => t.into_bytes(),
                        Value::Blob(b) => b,
                        _ => Vec::new(),
                    };
                    buf.truncate(hi);
                    buf.drain(..lo);
                    let out = &mut self.a_mem[out_reg];
                    let old = core::mem::replace(&mut out.z, buf);
                    out.flags = if blob { MEM_BLOB } else { MEM_STR | MEM_TERM };
                    args[0] = Value::Blob(old);
                }
            }
            return Ok(());
        }
        let ctx = ScalarCtx {
            host: env.func_host,
            json_args: &json_args,
            coll,
        };
        let v = call_scalar(&def.name, args, &ctx)?;
        let subtype = (def.func_flags & SQLITE_RESULT_SUBTYPE != 0
            && result_has_json_subtype(&def.name, args))
            // nullifFunc returns its first argument with sqlite3_result_value,
            // subtype included.
            || (def.name == "nullif"
                && json_args.first() == Some(&true)
                && !matches!(v, Value::Null));
        let out = &mut self.a_mem[op.p3 as usize];
        out.set_value(&v);
        if subtype {
            out.e_subtype = JSON_SUBTYPE;
            out.flags |= MEM_SUBTYPE;
        } else {
            out.flags &= !MEM_SUBTYPE;
        }
        Ok(())
    }
}

/// The arguments (bit `i`: argument `i`) that the built-in `name` reads
/// with `sqlite3_value_text` whatever their type (bar NULL and blobs), and
/// whose result does not depend on the argument being a number: trimFunc's
/// subject and set, substrFunc's subject, upper/lower, and replaceFunc's
/// pattern and replacement (not its subject, returned as it is for an empty
/// pattern).
#[inline]
fn text_arg_mask(name: &str) -> u32 {
    match name {
        "trim" | "ltrim" | "rtrim" => 0b11,
        "substr" | "substring" | "upper" | "lower" => 0b1,
        "replace" => 0b110,
        _ => 0,
    }
}

/// `sqlite3_value_text` of the numeric arguments in `mask`: their text
/// form is kept in the register beside the number (`MEM_Str` with
/// `MEM_Int`/`MEM_Real`, `sqlite3VdbeMemStringify`), so a register that
/// holds the same number on the next call (a constant) is not converted
/// again.
#[inline]
fn stringify_args(regs: &mut [Mem], mask: u32) {
    for (i, m) in regs.iter_mut().enumerate().take(32) {
        if mask >> i & 1 != 0
            && m.flags & (MEM_NULL | MEM_BLOB | MEM_STR) == 0
            && m.flags & (MEM_INT | MEM_INTREAL | MEM_REAL) != 0
        {
            m.stringify(false);
        }
    }
}

/// [`Mem::to_value`] of each register of `regs` into `out`, the text and
/// blob values built in the allocations of `spare` (where those of the
/// values `out` held go first); an argument in `text_mask` that has a text
/// form beside its number is passed as that text.
fn fill_args(out: &mut Vec<Value>, spare: &mut Vec<Vec<u8>>, regs: &[Mem], text_mask: u32) {
    for v in out.drain(..) {
        match v {
            Value::Text(t) if t.byte_len() <= 4096 => spare.push(t.into_bytes()),
            Value::Blob(b) if b.capacity() <= 4096 => spare.push(b),
            _ => {}
        }
    }
    for (i, m) in regs.iter().enumerate() {
        let f = m.flags;
        let as_text = f & MEM_STR != 0
            && f & MEM_NULL == 0
            && (f & (MEM_INT | MEM_INTREAL | MEM_REAL) == 0
                || (i < 32 && text_mask >> i & 1 != 0 && f & MEM_BLOB == 0));
        if !as_text && (f & (MEM_NULL | MEM_INT | MEM_INTREAL | MEM_REAL) != 0 || f & MEM_BLOB == 0)
        {
            out.push(m.to_value());
            continue;
        }
        let mut buf = spare.pop().unwrap_or_default();
        buf.clear();
        buf.extend_from_slice(&m.z);
        out.push(if as_text {
            Value::Text(crate::value::Text::from_bytes(buf))
        } else {
            if f & MEM_ZERO != 0 {
                buf.resize(buf.len() + m.i.max(0) as usize, 0);
            }
            Value::Blob(buf)
        });
    }
}

/// The number of characters before the first NUL of `z` (lengthFunc's
/// loop): a byte below 0x80 is one character, and any other byte one
/// character together with the continuation bytes (10xxxxxx) that follow
/// it — so a stray continuation byte counts as a character of its own.
/// Words of ASCII text are skipped eight bytes at a time.
fn utf8_char_count(z: &[u8]) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let mut i = 0;
    let (words, _) = z.as_chunks::<8>();
    for w in words {
        let x = u64::from_le_bytes(*w);
        // A NUL or a byte with bit 7 set: finish byte by byte.
        if x.wrapping_sub(LO) & !x & HI != 0 || x & HI != 0 {
            break;
        }
        i += 8;
    }
    let mut n = i;
    while let Some(&c) = z.get(i) {
        if c == 0 {
            break;
        }
        i += 1;
        n += 1;
        if c >= 0x80 {
            while z.get(i).is_some_and(|&b| b & 0xc0 == 0x80) {
                i += 1;
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    #[test]
    fn utf8_char_count_matches_bytewise() {
        // lengthFunc's loop, as written.
        let naive = |z: &[u8]| {
            let (mut i, mut n) = (0, 0);
            while i < z.len() && z[i] != 0 {
                let c = z[i];
                i += 1;
                n += 1;
                if c >= 0x80 {
                    while i < z.len() && z[i] & 0xc0 == 0x80 {
                        i += 1;
                    }
                }
            }
            n
        };
        let samples: [&[u8]; 7] = [
            b"",
            b"seven hundred and twelve thousand",
            "h\u{e9}llo w\u{f6}rld \u{1F600} \u{4e2d}\u{6587} and more text".as_bytes(),
            b"abcdefgh\0ijklmnop",
            b"abcdefghijk\0",
            &[0x80, 0xbf, 0xc3, 0xa9, 0xff, 0x7f, 0x01, 0x80, 0x00, 0x41],
            b"<b>\x84</b>\x05<b>\x80</b>abcdefghijklmnop\xc3\xa9\xa9",
        ];
        for z in samples {
            for i in 0..=z.len() {
                assert_eq!(super::utf8_char_count(&z[i..]), naive(&z[i..]));
            }
        }
    }
}
