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
//! Subtypes: the built-in reads the subtype of each argument register
//! (`sqlite3_value_subtype`), and gives its result the subtype it sets
//! (`sqlite3_result_subtype`, `ScalarCtx::result_subtype`) — as json.c's
//! functions do, so nothing is decided after the call.

use super::exec::{VdbeEnv, VdbeExec};
use super::mem::{
    MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, MEM_SUBTYPE, MEM_TERM, MEM_ZERO,
    Mem,
};
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::func::ops as eval;
use crate::func::{Fid, ScalarCtx, call_scalar_fid};
use crate::value::{Collation, Value, cmp_values_coll_ref};
use crate::vm::codegen::func::{SQLITE_FUNC_BUILTIN, SQLITE_FUNC_NEEDCOLL};
use crate::vm::codegen::vtab::VtabCtx;
use crate::vm::opcodes::OP_CollSeq;
use alloc::string::String;
use alloc::vec::Vec;

/// `sqlite3_value_subtype` of register `m`.
#[inline]
fn subtype_of(m: &Mem) -> u8 {
    if m.flags & MEM_SUBTYPE != 0 {
        m.e_subtype
    } else {
        0
    }
}

impl VdbeExec<'_> {
    /// The error of `sqlite3NotPureFunc` when the date/time function `name`
    /// called by the `OP_PureFunc` `op` (arguments at `p2..p2+argc`) reads
    /// the clock, else `None`.
    fn not_pure_date_call(
        &self,
        op: &VdbeOp,
        def: &crate::vm::schema::FuncDef,
        p2: usize,
        argc: usize,
    ) -> Option<String> {
        let (dates, modifiers): (core::ops::Range<usize>, core::ops::Range<usize>) = match def.fid {
            Fid::date | Fid::time | Fid::datetime | Fid::julianday | Fid::unixepoch => {
                (p2..p2 + argc.min(1), p2 + argc.min(1)..p2 + argc)
            }
            Fid::strftime if argc >= 1 => (p2 + 1..p2 + argc.min(2), p2 + argc.min(2)..p2 + argc),
            Fid::timediff => (p2..p2 + argc, p2 + argc..p2 + argc),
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
        Some(alloc::format!(
            "non-deterministic use of {}() in {ctx}",
            def.name
        ))
    }

    /// The common built-in functions over arguments of the common types in a
    /// UTF-8 database, computed on the registers themselves (see
    /// [`native_call`]): what [`op_function`](Self::op_function) does first,
    /// without its set-up. `false` (nothing done) for every other call.
    #[inline(never)]
    pub(crate) fn function_fast(&mut self, op: &VdbeOp, env: &VdbeEnv) -> bool {
        let P4::FuncCtx(def, argc) = &op.p4 else {
            return false;
        };
        if self.p.enc > super::mem::SQLITE_UTF8 || def.vtab_func.is_some() {
            return false;
        }
        // LIKE / GLOB of two strings (a WHERE clause's, row after row) and
        // length() of a string, without splitting the registers.
        let p2 = op.p2 as usize;
        let v = match (*argc, def.fid) {
            (2, fid @ (Fid::like | Fid::glob)) => {
                let Some([pat, txt]) = self.a_mem.get(p2..p2 + 2) else {
                    return false;
                };
                if !is_text(pat) || !is_text(txt) {
                    return false;
                }
                let m = if fid == Fid::like {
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
            (1, Fid::length) if self.a_mem.get(p2).is_some_and(is_text) => {
                utf8_char_count(&self.a_mem[p2].z) as i64
            }
            (_, fid) if !has_native(fid) => return false,
            _ => {
                let Some((args, out)) =
                    args_and_out(&mut self.a_mem, p2, *argc as usize, op.p3 as usize)
                else {
                    return false;
                };
                return native_call(def.fid, args, out, env);
            }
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
            && matches!(def.fid, Fid::hex | Fid::octet_length)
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
                if def.fid == Fid::hex {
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
            && let Some(msg) = self.not_pure_date_call(op, def, p2, argc)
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
        if argc == 2 && matches!(def.fid, Fid::like | Fid::glob) {
            let (pat, txt) = (&self.a_mem[p2], &self.a_mem[p2 + 1]);
            let text_only = |f: u16| {
                f & MEM_STR != 0
                    && f & (MEM_NULL | MEM_BLOB | MEM_INT | MEM_INTREAL | MEM_REAL) == 0
            };
            if text_only(pat.flags) && text_only(txt.flags) {
                let m = if def.fid == Fid::like {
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
        // built-ins (SQLITE_FUNC_BUILTIN), and have no body in
        // `call_scalar_fid` (the geopoly ones' are not the VM's): skip their
        // name lookups for the others.
        if def.func_flags & SQLITE_FUNC_BUILTIN == 0
            && (def.fid == Fid::Other || def.fid.is_geopoly())
        {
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
        if argc == 1 && def.fid == Fid::length {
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
            text_arg_mask(def.fid)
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

    /// `OP_Function` of a [`plain_call`]: the common built-ins, with none
    /// of [`op_function`](Self::op_function)'s special cases. The text and
    /// blob arguments are lent to the function (the register's buffer
    /// becomes the value's and comes back after the call, as
    /// `sqlite3_value_text` reads the register in place), and a text or
    /// blob result's buffer becomes the result register's
    /// (`sqlite3_result_text` of a dynamic string).
    #[inline(never)]
    pub(crate) fn function_plain(&mut self, op: &VdbeOp, env: &VdbeEnv) -> Result<()> {
        let P4::FuncCtx(def, argc) = &op.p4 else {
            return Err(Error::Error("vm: OP_Function without P4_FUNCCTX".into()));
        };
        let (p2, argc) = (op.p2 as usize, *argc as usize);
        let mut args = core::mem::take(&mut self.s.fn_args);
        let regs = &mut self.a_mem[p2..p2 + argc];
        lend_args(&mut args, &mut self.s.fn_bufs, regs);
        // The arguments' subtypes (none, usually).
        let arg_subtypes: Vec<u8> = if regs.iter().any(|m| m.flags & MEM_SUBTYPE != 0) {
            regs.iter().map(subtype_of).collect()
        } else {
            Vec::new()
        };
        let ctx = ScalarCtx {
            host: env.func_host,
            arg_subtypes: &arg_subtypes,
            coll: Collation::Binary,
            result_subtype: core::cell::Cell::new(0),
            json_cache: Some(&self.s.json_cache),
        };
        let r = call_scalar_fid(def.fid, &def.name, &args, &ctx);
        return_args(&mut args, &mut self.a_mem[p2..p2 + argc]);
        self.s.fn_args = args;
        let old = match r? {
            Value::Text(t) => {
                let out = &mut self.a_mem[op.p3 as usize];
                out.flags = MEM_STR | MEM_TERM;
                core::mem::replace(&mut out.z, t.into_bytes())
            }
            Value::Blob(b) => {
                let out = &mut self.a_mem[op.p3 as usize];
                out.flags = MEM_BLOB;
                core::mem::replace(&mut out.z, b)
            }
            v => {
                self.a_mem[op.p3 as usize].set_value(&v);
                Vec::new()
            }
        };
        let subtype = ctx.result_subtype.get();
        if subtype != 0 {
            let out = &mut self.a_mem[op.p3 as usize];
            out.e_subtype = subtype;
            out.flags |= MEM_SUBTYPE;
        }
        // The register's old buffer is kept for the argument values.
        if old.capacity() != 0 && old.capacity() <= 4096 && self.s.fn_bufs.len() < 8 {
            self.s.fn_bufs.push(old);
        }
        Ok(())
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
                def.fid,
                Fid::replace | Fid::trim | Fid::ltrim | Fid::rtrim | Fid::printf | Fid::format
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
        // The arguments' subtypes (none, usually).
        let regs = &self.a_mem[p2..p2 + argc];
        let arg_subtypes: Vec<u8> = if regs.iter().any(|m| m.flags & MEM_SUBTYPE != 0) {
            regs.iter().map(subtype_of).collect()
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
        if def.func_flags & SQLITE_FUNC_NEEDCOLL != 0 && matches!(def.fid, Fid::min | Fid::max) {
            // minmaxFunc (func.c), honouring the collation.
            let mask = if def.fid == Fid::min { 0 } else { -1 };
            if args.iter().any(|v| matches!(v, Value::Null)) {
                self.a_mem[op.p3 as usize].set_null();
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
                // sqlite3_result_value(argv[iBest]): the register itself is
                // copied, so a `MEM_IntReal` argument stays one (and is
                // stored as an integer by a later OP_MakeRecord without
                // REAL affinity), and the subtype comes along.
                copy_reg(&mut self.a_mem, p2 + best, op.p3 as usize);
            }
            return Ok(());
        }
        if def.fid == Fid::nullif && argc == 2 {
            // nullifFunc: sqlite3_result_value(argv[0]) when the arguments
            // differ — the register, `MEM_IntReal` and subtype included.
            if cmp_values_coll_ref(&args[0], &args[1], &coll) == core::cmp::Ordering::Equal {
                self.a_mem[op.p3 as usize].set_null();
            } else {
                copy_reg(&mut self.a_mem, p2, op.p3 as usize);
            }
            return Ok(());
        }
        // changes() in a trigger program: `db->nChange` as its last
        // OP_ResetCount set it.
        if def.fid == Fid::changes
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
        if let Some(r) = crate::func::first_arg_slice(def.fid, args) {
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
            arg_subtypes: &arg_subtypes,
            coll,
            result_subtype: core::cell::Cell::new(0),
            json_cache: Some(&self.s.json_cache),
        };
        let v = call_scalar_fid(def.fid, &def.name, args, &ctx)?;
        // The value and the subtype the function gave it
        // (sqlite3_result_subtype).
        let out = &mut self.a_mem[op.p3 as usize];
        out.set_value(&v);
        let subtype = ctx.result_subtype.get();
        if subtype != 0 {
            out.e_subtype = subtype;
            out.flags |= MEM_SUBTYPE;
        }
        Ok(())
    }
}

/// The arguments (bit `i`: argument `i`) that the built-in `fid` reads
/// with `sqlite3_value_text` whatever their type (bar NULL and blobs), and
/// whose result does not depend on the argument being a number: trimFunc's
/// subject and set, substrFunc's subject, upper/lower, and replaceFunc's
/// pattern and replacement (not its subject, returned as it is for an empty
/// pattern).
#[inline]
fn text_arg_mask(fid: Fid) -> u32 {
    match fid {
        Fid::trim | Fid::ltrim | Fid::rtrim => 0b11,
        Fid::substr | Fid::substring | Fid::upper | Fid::lower => 0b1,
        Fid::replace => 0b110,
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
        let Some(as_text) = bytes_arg(f, i < 32 && text_mask >> i & 1 != 0) else {
            out.push(number_value(m));
            continue;
        };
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

/// Whether [`fill_args`] passes register `m` as a text or blob value
/// built from its bytes (rather than a number or NULL); `text` is whether
/// the function reads it as text (its `text_mask` bit).
#[inline]
fn bytes_arg(f: u16, text: bool) -> Option<bool> {
    let as_text = f & MEM_STR != 0
        && f & MEM_NULL == 0
        && (f & (MEM_INT | MEM_INTREAL | MEM_REAL) == 0 || (text && f & MEM_BLOB == 0));
    if !as_text && (f & (MEM_NULL | MEM_INT | MEM_INTREAL | MEM_REAL) != 0 || f & MEM_BLOB == 0) {
        None
    } else {
        Some(as_text)
    }
}

/// [`Mem::to_value`] of a register [`bytes_arg`] passes as a number or
/// NULL.
#[inline(always)]
fn number_value(m: &Mem) -> Value {
    let f = m.flags;
    if f & MEM_NULL != 0 {
        Value::Null
    } else if f & MEM_INT != 0 {
        Value::Integer(m.i)
    } else if f & MEM_REAL != 0 && f & MEM_INTREAL == 0 {
        Value::Real(m.r)
    } else {
        m.to_value()
    }
}

/// [`fill_args`] without a text mask, lending each text register's bytes
/// and each blob register's (without a zero tail) to the value: the
/// register keeps its flags, its buffer is the value's until
/// [`return_args`] gives it back.
#[inline]
fn lend_args(out: &mut Vec<Value>, spare: &mut Vec<Vec<u8>>, regs: &mut [Mem]) {
    for v in out.drain(..) {
        match v {
            Value::Text(t) if t.byte_len() <= 4096 => spare.push(t.into_bytes()),
            Value::Blob(b) if b.capacity() <= 4096 => spare.push(b),
            _ => {}
        }
    }
    for m in regs.iter_mut() {
        let f = m.flags;
        out.push(match bytes_arg(f, false) {
            None => number_value(m),
            Some(true) => Value::Text(crate::value::Text::from_bytes(core::mem::take(&mut m.z))),
            Some(false) if f & MEM_ZERO == 0 => Value::Blob(core::mem::take(&mut m.z)),
            Some(false) => {
                let mut buf = spare.pop().unwrap_or_default();
                buf.clear();
                buf.extend_from_slice(&m.z);
                buf.resize(buf.len() + m.i.max(0) as usize, 0);
                Value::Blob(buf)
            }
        });
    }
}

/// Give the registers `regs` back the buffers [`lend_args`] lent to the
/// values `args` (which the call did not change).
#[inline]
fn return_args(args: &mut [Value], regs: &mut [Mem]) {
    for (v, m) in args.iter_mut().zip(regs.iter_mut()) {
        let f = m.flags;
        match bytes_arg(f, false) {
            Some(true) => {
                if let Value::Text(t) = core::mem::take(v) {
                    m.z = t.into_bytes();
                }
            }
            Some(false) if f & MEM_ZERO == 0 => {
                if let Value::Blob(b) = core::mem::take(v) {
                    m.z = b;
                }
            }
            _ => {}
        }
    }
}

/// The argument registers `p2..p2+argc` and the result register `p3` of an
/// `OP_Function`, borrowed together (`None` when the result register is one
/// of the arguments, or out of range).
fn args_and_out(
    mem: &mut [Mem],
    p2: usize,
    argc: usize,
    p3: usize,
) -> Option<(&mut [Mem], &mut Mem)> {
    if p3 >= p2 + argc {
        let (a, b) = mem.split_at_mut(p3);
        Some((a.get_mut(p2..p2 + argc)?, b.first_mut()?))
    } else if p3 < p2 {
        let (a, b) = mem.split_at_mut(p2);
        Some((b.get_mut(..argc)?, a.get_mut(p3)?))
    } else {
        None
    }
}

/// `sqlite3VdbeMemCopy(&mem[dst], &mem[src])` (as `sqlite3_result_value`
/// of an argument register does): flags, `MEM_IntReal` included, value and
/// subtype. Copying a register onto itself changes nothing.
fn copy_reg(mem: &mut [Mem], src: usize, dst: usize) {
    if src < dst {
        let (a, b) = mem.split_at_mut(dst);
        b[0].copy_from(&a[src]);
    } else if src > dst {
        let (a, b) = mem.split_at_mut(src);
        a[dst].copy_from(&b[0]);
    }
}

/// The numeric flags of a register.
const MEM_NUMERIC: u16 = MEM_INT | MEM_INTREAL | MEM_REAL;

/// A register that holds a number: its text form (`sqlite3_value_text`,
/// which keeps the text beside the number in the register, as
/// `sqlite3VdbeMemStringify` does).
#[inline]
fn number_text(m: &mut Mem) -> &[u8] {
    if m.flags & MEM_STR == 0 {
        m.stringify(false);
    }
    &m.z
}

/// The bytes `sqlite3_value_text` gives of register `m` (a number's text
/// form, kept in the register): `Some(None)` for NULL, `None` for a blob
/// with a zero tail.
#[inline]
fn arg_text(m: &mut Mem) -> Option<Option<&[u8]>> {
    let f = m.flags;
    Some(Some(if f & MEM_NULL != 0 {
        return Some(None);
    } else if f & MEM_NUMERIC != 0 {
        number_text(m)
    } else if f & MEM_STR != 0 || is_plain_blob(m) {
        &m.z
    } else {
        return None;
    }))
}

/// The integer value of a register that holds a number (a real truncated
/// toward zero, saturating, as the argument values convert); `None` for
/// any other register.
#[inline]
fn number_int(m: &Mem) -> Option<i64> {
    let f = m.flags;
    if f & MEM_NULL != 0 {
        None
    } else if f & (MEM_INT | MEM_INTREAL) != 0 {
        Some(m.i)
    } else if f & MEM_REAL != 0 {
        Some(m.r as i64)
    } else {
        None
    }
}

/// Whether register `m` is a text value (`sqlite3_value_type` TEXT: no
/// NULL, number or blob flag).
#[inline]
fn is_text(m: &Mem) -> bool {
    m.flags & MEM_STR != 0 && m.flags & (MEM_NULL | MEM_NUMERIC | MEM_BLOB) == 0
}

/// Whether register `m` is a blob value without a zero tail.
#[inline]
fn is_plain_blob(m: &Mem) -> bool {
    m.flags & MEM_BLOB != 0 && m.flags & (MEM_NULL | MEM_NUMERIC | MEM_STR | MEM_ZERO) == 0
}

/// Set `out` to the text `z` (built by `fill` in its reused buffer).
#[inline]
fn set_text_with(out: &mut Mem, fill: impl FnOnce(&mut Vec<u8>)) {
    out.z.clear();
    fill(&mut out.z);
    out.flags = MEM_STR | MEM_TERM;
}

/// How `OP_Function` calls a built-in (see
/// [`function_hot`](VdbeExec::function_hot)): [`function_fast`]
/// (VdbeExec::function_fast) may run it on the registers, or
/// [`function_plain`](VdbeExec::function_plain) can call it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallKind {
    /// [`native_call`] has a body for it.
    Native,
    /// [`op_function`](VdbeExec::op_function) has a special case for it
    /// (or for an `OP_PureFunc` of it).
    Special,
    /// Neither: [`function_plain`](VdbeExec::function_plain) can call it,
    /// see [`plain_call`].
    Plain,
}

/// The [`CallKind`] of the built-in `fid`.
#[inline(always)]
pub(crate) fn call_kind(fid: Fid) -> CallKind {
    // (One match over the dense `Fid`, a table lookup; its `Native` arm
    // is `has_native`.)
    match fid {
        Fid::length
        | Fid::octet_length
        | Fid::like
        | Fid::glob
        | Fid::abs
        | Fid::sign
        | Fid::r#typeof
        | Fid::unicode
        | Fid::instr
        | Fid::upper
        | Fid::lower
        | Fid::quote
        | Fid::trim
        | Fid::ltrim
        | Fid::rtrim
        | Fid::substr
        | Fid::substring
        | Fid::round
        | Fid::min
        | Fid::max
        | Fid::nullif
        | Fid::hex
        | Fid::random => CallKind::Native,
        Fid::Other
        | Fid::changes
        | Fid::replace
        | Fid::printf
        | Fid::format
        | Fid::date
        | Fid::time
        | Fid::datetime
        | Fid::julianday
        | Fid::unixepoch
        | Fid::strftime
        | Fid::timediff => CallKind::Special,
        _ => CallKind::Plain,
    }
}

/// Whether the `OP_Function` / `OP_PureFunc` `op` of an ordinary built-in
/// (`SQLITE_FUNC_BUILTIN`, not internal) of [`CallKind::Plain`] can take
/// [`function_plain`](VdbeExec::function_plain) in a database of encoding
/// `enc`: none of [`op_function`](VdbeExec::op_function)'s special cases
/// — a UTF-16 database, a virtual table's overload, a collation, a
/// geopoly function — and a result register that is not an argument.
#[inline(always)]
pub(crate) fn plain_call(
    op: &VdbeOp,
    def: &crate::vm::schema::FuncDef,
    argc: i32,
    enc: u8,
) -> bool {
    let (p2, p3) = (op.p2, op.p3);
    enc <= super::mem::SQLITE_UTF8
        && def.vtab_func.is_none()
        && def.func_flags & SQLITE_FUNC_NEEDCOLL == 0
        && !def.fid.is_geopoly()
        && (p3 < p2 || p3 >= p2 + argc)
}

/// Whether [`native_call`] has a body for `fid` (the `Native` arm of
/// [`call_kind`]).
#[inline(always)]
fn has_native(fid: Fid) -> bool {
    matches!(
        fid,
        Fid::length
            | Fid::octet_length
            | Fid::like
            | Fid::glob
            | Fid::abs
            | Fid::sign
            | Fid::r#typeof
            | Fid::unicode
            | Fid::instr
            | Fid::upper
            | Fid::lower
            | Fid::quote
            | Fid::trim
            | Fid::ltrim
            | Fid::rtrim
            | Fid::substr
            | Fid::substring
            | Fid::round
            | Fid::min
            | Fid::max
            | Fid::nullif
            | Fid::hex
            | Fid::random
    )
}

/// The bodies (`xSFunc`) of the common built-in scalar functions, run on
/// the argument registers `args` directly into `out` (what
/// [`call_scalar_fid`] computes from the argument values, without building
/// them): `false`, nothing done, for a function or argument type not
/// covered here, which takes the general path. An argument a function reads
/// as text (`sqlite3_value_text`) is given its text form in its register,
/// as SQLite does.
fn native_call(fid: Fid, args: &mut [Mem], out: &mut Mem, env: &VdbeEnv) -> bool {
    match (fid, args) {
        // lengthFunc.
        (Fid::length, [x]) => {
            let f = x.flags;
            if f & MEM_NULL != 0 {
                out.set_null();
            } else if f & MEM_NUMERIC != 0 {
                // The text of a number is ASCII.
                let n = number_text(x).len();
                out.set_int(n as i64);
            } else if f & MEM_STR != 0 {
                out.set_int(utf8_char_count(&x.z) as i64);
            } else if is_plain_blob(x) {
                out.set_int(x.z.len() as i64);
            } else {
                return false;
            }
        }
        // bytelengthFunc (octet_length).
        (Fid::octet_length, [x]) => {
            let f = x.flags;
            if f & MEM_NULL != 0 {
                out.set_null();
            } else if f & MEM_NUMERIC != 0 {
                let n = number_text(x).len();
                out.set_int(n as i64);
            } else if f & MEM_STR != 0 || is_plain_blob(x) {
                out.set_int(x.z.len() as i64);
            } else {
                return false;
            }
        }
        // likeFunc / globFunc of two strings.
        (fid @ (Fid::like | Fid::glob), [pat, txt]) => {
            if !is_text(pat) || !is_text(txt) {
                return false;
            }
            let m = if fid == Fid::like {
                eval::like_match_escape_bytes(
                    &pat.z,
                    &txt.z,
                    None,
                    env.func_host.is_some_and(|s| s.case_sensitive_like()),
                )
            } else {
                eval::glob_match_bytes(&pat.z, &txt.z)
            };
            out.set_int(m as i64);
        }
        // absFunc.
        (Fid::abs, [x]) => {
            let f = x.flags;
            if f & MEM_NULL != 0 {
                out.set_null();
            } else if f & MEM_INT != 0 {
                // abs(-9223372036854775808): the general path's error.
                let Some(a) = x.i.checked_abs() else {
                    return false;
                };
                out.set_int(a);
            } else if f & MEM_INTREAL != 0 {
                out.set_real(crate::util::float::abs(x.i as f64) + 0.0);
            } else if f & MEM_REAL != 0 {
                out.set_real(crate::util::float::abs(x.r) + 0.0);
            } else {
                return false;
            }
        }
        // signFunc of a number.
        (Fid::sign, [x]) => {
            let f = x.flags;
            let r = if f & MEM_NULL != 0 {
                out.set_null();
                return true;
            } else if f & (MEM_INT | MEM_INTREAL) != 0 {
                x.i as f64
            } else if f & MEM_REAL != 0 {
                x.r
            } else {
                return false;
            };
            out.set_int(if r > 0.0 {
                1
            } else if r < 0.0 {
                -1
            } else {
                0
            });
        }
        // typeofFunc.
        (Fid::r#typeof, [x]) => {
            let f = x.flags;
            let t: &[u8] = if f & MEM_NULL != 0 {
                b"null"
            } else if f & MEM_INT != 0 {
                b"integer"
            } else if f & (MEM_INTREAL | MEM_REAL) != 0 {
                b"real"
            } else if f & MEM_STR != 0 {
                b"text"
            } else if f & MEM_BLOB != 0 {
                b"blob"
            } else {
                b"null"
            };
            out.set_str(t);
        }
        // unicodeFunc.
        (Fid::unicode, [x]) => {
            let f = x.flags;
            if f & MEM_NULL != 0 {
                out.set_null();
            } else if f & MEM_NUMERIC != 0 {
                // The first character of a number's (ASCII) text.
                match number_text(x).first() {
                    Some(&c) => out.set_int(i64::from(c)),
                    None => out.set_null(),
                }
            } else if f & MEM_STR != 0 {
                match x.z.first() {
                    None | Some(0) => out.set_null(),
                    Some(_) => out.set_int(i64::from(crate::func::utf8_read_first(&x.z))),
                }
            } else {
                return false;
            }
        }
        // instrFunc.
        (Fid::instr, [h, n]) => {
            if h.flags & MEM_NULL != 0 || n.flags & MEM_NULL != 0 {
                out.set_null();
                return true;
            }
            if (h.flags | n.flags) & MEM_ZERO != 0 {
                return false;
            }
            let both_blob = is_plain_blob(h) && is_plain_blob(n);
            if h.flags & MEM_NUMERIC != 0 {
                number_text(h);
            }
            if n.flags & MEM_NUMERIC != 0 {
                number_text(n);
            }
            out.set_int(crate::func::instr_bytes(&h.z, &n.z, both_blob));
        }
        // upperFunc / lowerFunc of an ASCII text (or a number).
        (fid @ (Fid::upper | Fid::lower), [x]) => {
            let f = x.flags;
            if f & MEM_NULL != 0 {
                out.set_null();
                return true;
            }
            let z: &[u8] = if f & MEM_NUMERIC != 0 {
                number_text(x)
            } else if f & MEM_STR != 0 && x.z.is_ascii() {
                &x.z
            } else {
                return false;
            };
            set_text_with(out, |o| {
                if fid == Fid::upper {
                    o.extend(z.iter().map(u8::to_ascii_uppercase));
                } else {
                    o.extend(z.iter().map(u8::to_ascii_lowercase));
                }
            });
        }
        // quoteFunc.
        (Fid::quote, [x]) => {
            let f = x.flags;
            if f & MEM_NULL != 0 {
                out.set_str(b"NULL");
            } else if f & MEM_INT != 0 {
                let mut buf = [0u8; 20];
                out.set_str(super::mem::i64_to_text(x.i, &mut buf));
            } else if f & (MEM_INTREAL | MEM_REAL) != 0 {
                let r = if f & MEM_INTREAL != 0 {
                    x.i as f64
                } else {
                    x.r
                };
                if r.is_finite() {
                    set_text_with(out, |o| crate::util::fpdecode::real_to_text_into(r, o));
                } else {
                    out.set_str(if r < 0.0 { b"-9.0e+999" } else { b"9.0e+999" });
                }
            } else if f & MEM_STR != 0 {
                // The text as a C string (to its first NUL), quotes doubled.
                let z = &x.z;
                let end = z.iter().position(|&b| b == 0).unwrap_or(z.len());
                set_text_with(out, |o| {
                    o.reserve(end + 2);
                    o.push(b'\'');
                    for &b in &z[..end] {
                        if b == b'\'' {
                            o.push(b'\'');
                        }
                        o.push(b);
                    }
                    o.push(b'\'');
                });
            } else if is_plain_blob(x) {
                const HEX: &[u8; 16] = b"0123456789ABCDEF";
                let z = &x.z;
                set_text_with(out, |o| {
                    o.reserve(z.len() * 2 + 3);
                    o.extend_from_slice(b"X'");
                    for &b in z {
                        o.push(HEX[(b >> 4) as usize]);
                        o.push(HEX[(b & 15) as usize]);
                    }
                    o.push(b'\'');
                });
            } else {
                return false;
            }
        }
        // trimFunc of a text (or a number, or a blob's bytes).
        (fid @ (Fid::trim | Fid::ltrim | Fid::rtrim), [x, rest @ ..]) if rest.len() <= 1 => {
            let set = match rest.first_mut() {
                None => None,
                Some(m) => match arg_text(m) {
                    Some(Some(z)) => Some(z),
                    Some(None) => {
                        out.set_null();
                        return true;
                    }
                    None => return false,
                },
            };
            let z = match arg_text(x) {
                Some(Some(z)) => z,
                Some(None) => {
                    out.set_null();
                    return true;
                }
                None => return false,
            };
            let (lo, hi) = crate::func::trim_bytes_range(
                z,
                set.unwrap_or(b" "),
                fid != Fid::rtrim,
                fid != Fid::ltrim,
            );
            out.set_str(&z[lo..hi]);
        }
        // substrFunc with integer bounds.
        (Fid::substr | Fid::substring, [x, p1, rest @ ..]) if rest.len() <= 1 => {
            let p2 = match rest.first() {
                None => None,
                Some(m) if m.flags & MEM_NULL != 0 => {
                    out.set_null();
                    return true;
                }
                Some(m) => Some(match number_int(m) {
                    Some(i) => i,
                    None => return false,
                }),
            };
            let p1 = if p1.flags & MEM_NULL != 0 {
                out.set_null();
                return true;
            } else {
                match number_int(p1) {
                    Some(i) => i,
                    None => return false,
                }
            };
            let blob = is_plain_blob(x);
            let z = match arg_text(x) {
                Some(Some(z)) => z,
                Some(None) => {
                    out.set_null();
                    return true;
                }
                None => return false,
            };
            let (blob, lo, hi) = crate::func::substr_bytes_range(z, blob, p1, p2);
            if blob {
                out.set_blob(&z[lo..hi]);
            } else {
                out.set_str(&z[lo..hi]);
            }
        }
        // roundFunc of a number.
        (Fid::round, [x, rest @ ..]) if rest.len() <= 1 => {
            let n = match rest.first() {
                None => 0,
                Some(m) if m.flags & MEM_NULL != 0 => {
                    out.set_null();
                    return true;
                }
                Some(m) => match number_int(m) {
                    Some(i) => i.clamp(0, 30) as u32,
                    None => return false,
                },
            };
            let f = x.flags;
            let r = if f & MEM_NULL != 0 {
                out.set_null();
                return true;
            } else if f & (MEM_INT | MEM_INTREAL) != 0 {
                x.i as f64
            } else if f & MEM_REAL != 0 {
                x.r
            } else {
                return false;
            };
            let r = crate::func::round_half_away(r, n);
            // A negative zero result is zero.
            out.set_real(if r == 0.0 { 0.0 } else { r });
        }
        // minmaxFunc / nullifFunc of integers.
        (fid @ (Fid::min | Fid::max), args) if args.len() >= 2 => {
            if args.iter().any(|m| m.flags & MEM_NULL != 0) {
                out.set_null();
                return true;
            }
            if !args.iter().all(|m| m.flags & MEM_INT != 0) {
                return false;
            }
            let it = args.iter().map(|m| m.i);
            let v = if fid == Fid::min { it.min() } else { it.max() };
            out.set_int(v.unwrap_or_default());
        }
        (Fid::nullif, [a, b]) if a.flags & b.flags & MEM_INT != 0 => {
            if a.i == b.i {
                out.set_null();
            } else {
                out.set_int(a.i);
            }
        }
        // hexFunc.
        (Fid::hex, [x]) if x.flags & MEM_NULL == 0 => {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            let Some(Some(z)) = arg_text(x) else {
                return false;
            };
            set_text_with(out, |o| {
                o.reserve(z.len() * 2);
                for &b in z {
                    o.push(HEX[(b >> 4) as usize]);
                    o.push(HEX[(b & 15) as usize]);
                }
            });
        }
        // randomFunc.
        (Fid::random, []) => out.set_int(env.func_host.map_or(0, |s| s.next_random())),
        _ => return false,
    }
    true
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
