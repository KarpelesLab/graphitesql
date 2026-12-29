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
use super::{FuncCall, P4, VdbeOp};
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

    /// The built-in's body on the registers (see
    /// [`exec_native`](super::exec_native)), for an `OP_Function` /
    /// `OP_PureFunc` whose [`FuncCall`] has one: what
    /// [`op_function`](Self::op_function) does first. `false` (nothing
    /// done) for every other call, or one the body leaves to the general
    /// path.
    #[inline(always)]
    pub(crate) fn function_native(&mut self, op: &VdbeOp, env: &VdbeEnv) -> bool {
        let P4::FuncCtx(
            _,
            FuncCall {
                argc,
                native: Some(f),
            },
        ) = &op.p4
        else {
            return false;
        };
        // (A UTF-16 program's calls have no body on the registers.)
        debug_assert!(self.p.enc <= super::mem::SQLITE_UTF8);
        let Some((args, out)) = args_and_out(
            &mut self.a_mem,
            op.p2 as usize,
            *argc as usize,
            op.p3 as usize,
        ) else {
            return false;
        };
        f(args, out, env, &mut self.s.fn_scratch)
    }

    /// [`function_native`](Self::function_native), out of line (for the
    /// full interpreter).
    #[inline(never)]
    pub(crate) fn function_fast(&mut self, op: &VdbeOp, env: &VdbeEnv) -> bool {
        self.function_native(op, env)
    }

    /// `case OP_Function` / `case OP_PureFunc`.
    pub(crate) fn op_function(&mut self, op: &VdbeOp, env: &mut VdbeEnv) -> Result<()> {
        let P4::FuncCtx(def, call) = &op.p4 else {
            return Err(Error::Error("vm: OP_Function without P4_FUNCCTX".into()));
        };
        let argc = call.argc as usize;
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
        let P4::FuncCtx(def, call) = &op.p4 else {
            return Err(Error::Error("vm: OP_Function without P4_FUNCCTX".into()));
        };
        let (p2, argc) = (op.p2 as usize, call.argc as usize);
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
#[inline(always)]
fn args_and_out(
    mem: &mut [Mem],
    p2: usize,
    argc: usize,
    p3: usize,
) -> Option<(&mut [Mem], &mut Mem)> {
    // (The checks are written so that the slicing below needs no more.)
    let end = p2.wrapping_add(argc);
    if p2 <= end && end <= p3 && p3 < mem.len() {
        let (a, b) = mem.split_at_mut(p3);
        Some((a.get_mut(p2..end)?, b.first_mut()?))
    } else if p3 < p2 && p2 <= mem.len() {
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

/// How `OP_Function` calls a built-in (see
/// [`function_hot`](VdbeExec::function_hot)): [`function_fast`]
/// (VdbeExec::function_fast) may run it on the registers, or
/// [`function_plain`](VdbeExec::function_plain) can call it.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CallKind {
    /// [`exec_native`](super::exec_native) has a body for it (which
    /// [`function_native`](VdbeExec::function_native) runs; a call it leaves
    /// to the general path takes [`op_function`](VdbeExec::op_function)).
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
    if super::exec_native::native(fid).is_some() {
        return CallKind::Native;
    }
    match fid {
        Fid::Other
        | Fid::changes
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

/// The [`FuncCall`] of an `OP_Function` / `OP_PureFunc` of `def` with
/// `argc` arguments (`sqlite3VdbeAddFunctionCall`): its body on the
/// registers is that of an ordinary built-in (`SQLITE_FUNC_BUILTIN`, not
/// internal, not a virtual table's `SQLITE_FUNC_EPHEM` overload) that
/// does not compare text by a collating sequence other than BINARY (`coll`:
/// the sequence of the `OP_CollSeq` before the call, if there is one). A
/// UTF-16 program drops it when it is finished (`apply_enc`).
pub(crate) fn func_call(
    def: &crate::vm::schema::FuncDef,
    argc: i32,
    coll: Option<&Collation>,
) -> FuncCall {
    use crate::vm::codegen::func::{SQLITE_FUNC_EPHEM, SQLITE_FUNC_INTERNAL};
    // (A virtual table's overload, `vtab_func`, is an SQLITE_FUNC_EPHEM
    // copy of the built-in.)
    debug_assert!(def.vtab_func.is_none() || def.func_flags & SQLITE_FUNC_EPHEM != 0);
    let plain = def.func_flags & (SQLITE_FUNC_BUILTIN | SQLITE_FUNC_INTERNAL | SQLITE_FUNC_EPHEM)
        == SQLITE_FUNC_BUILTIN
        && def.vtab_func.is_none()
        && (def.func_flags & SQLITE_FUNC_NEEDCOLL == 0 || coll.is_none_or(Collation::is_binary));
    FuncCall {
        argc,
        native: if plain {
            super::exec_native::native(def.fid)
        } else {
            None
        },
    }
}

/// The number of characters before the first NUL of `z` (lengthFunc's
/// loop): a byte below 0x80 is one character, and any other byte one
/// character together with the continuation bytes (10xxxxxx) that follow
/// it — so a stray continuation byte counts as a character of its own.
/// That is: every byte counts but a continuation byte after a byte of
/// 0x80 or more. The bytes are taken eight at a time (the last few
/// zero-padded).
pub(crate) fn utf8_char_count(z: &[u8]) -> usize {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let (words, tail) = z.as_chunks::<8>();
    let mut n = 0;
    // Bit 7 of the byte before the word (in byte 0's place).
    let mut carry = 0u64;
    let count = |x: u64, carry: u64| -> (usize, bool) {
        // The bytes before the first NUL.
        let zero = x.wrapping_sub(LO) & !x & HI;
        let (len, mask) = if zero == 0 {
            (8, HI)
        } else {
            let k = zero.trailing_zeros() as usize / 8;
            (k, HI & ((1u64 << (8 * k)) - 1))
        };
        // Continuation bytes (bit 7 set, bit 6 clear) after a byte with
        // bit 7 set.
        let cont = x & !(x << 1) & ((x << 8) | carry) & mask;
        (len - cont.count_ones() as usize, zero != 0)
    };
    for w in words {
        let x = u64::from_le_bytes(*w);
        if x & HI == 0 && x.wrapping_sub(LO) & HI == 0 {
            // Eight ASCII characters.
            n += 8;
            carry = 0;
            continue;
        }
        let (k, end) = count(x, carry);
        n += k;
        if end {
            return n;
        }
        carry = (x >> 56) & 0x80;
    }
    if !tail.is_empty() {
        let mut b = [0u8; 8];
        b[..tail.len()].copy_from_slice(tail);
        n += count(u64::from_le_bytes(b), carry).0;
    }
    n
}

#[cfg(test)]
mod tests {
    #[test]
    fn instr_bytes_matches_instrfunc_loop() {
        // instrFunc's loop, as written.
        let naive = |h: &[u8], n: &[u8], blob: bool| -> i64 {
            if n.is_empty() {
                return 1;
            }
            let (mut z, mut nh, mut r) = (0usize, h.len(), 1i64);
            while n.len() <= nh && h[z..z + n.len()] != *n {
                r += 1;
                loop {
                    nh -= 1;
                    z += 1;
                    if !(!blob && h.get(z).is_some_and(|&c| c & 0xc0 == 0x80)) {
                        break;
                    }
                }
            }
            if n.len() > nh { 0 } else { r }
        };
        let hays: [&[u8]; 5] = [
            b"",
            b"abcabcab",
            "\u{e9}a\u{e9}\u{20ac}b\u{e9}".as_bytes(),
            &[0x80, 0x80, 0x41, 0xc3, 0xa9, 0x41, 0xa9, 0x41],
            b"aaaaab",
        ];
        let needles: [&[u8]; 8] = [
            b"",
            b"a",
            b"b",
            b"ab",
            b"ca",
            &[0xa9],
            &[0xa9, 0x41],
            &[0x80],
        ];
        for h in hays {
            for n in needles {
                for blob in [false, true] {
                    assert_eq!(
                        crate::func::instr_bytes(h, n, blob),
                        naive(h, n, blob),
                        "{h:?} {n:?} {blob}"
                    );
                }
            }
        }
    }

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
        // Random bytes, mostly of the interesting kinds.
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        let mut buf = alloc::vec::Vec::new();
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            buf.clear();
            let len = (x % 40) as usize;
            let mut y = x;
            for _ in 0..len {
                y = y
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                let pick = [
                    0x41, 0x7f, 0x80, 0xbf, 0xc3, 0xe2, 0xf0, 0x00, 0x01, 0xff, 0x9f,
                ];
                let r = (y >> 33) as usize;
                buf.push(if r % 3 == 0 {
                    (r >> 8) as u8
                } else {
                    pick[r % pick.len()]
                });
            }
            assert_eq!(super::utf8_char_count(&buf), naive(&buf), "{buf:x?}");
        }
    }
}
