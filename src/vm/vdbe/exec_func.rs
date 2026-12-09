//! `OP_Function` / `OP_PureFunc` (vdbe.c): calling a scalar SQL function.
//!
//! The `P4_FUNCCTX` operand names the `FuncDef` resolved at compile time
//! (`codegen::func`) and the argument count; the arguments are the registers
//! `p2..p2+argc-1` and the result goes to `p3`. The function *bodies* are
//! graphitesql's existing built-in implementations (`crate::exec::func`),
//! invoked through the expression evaluator with the argument registers bound
//! as `?1..?N`, so every built-in behaves exactly as it does elsewhere.
//!
//! Three kinds of `FuncDef` have their own bodies: a function a virtual
//! table overloaded (`FuncDef::vtab_func`, from `xFindFunction`), which is
//! called with a `VtabCtx`; a placeholder of `sqlite3_overload_function`,
//! which fails; and the geopoly functions (`crate::vtab::vm_geopoly`).
//!
//! Subtypes: an argument register carrying the JSON subtype (`'J'`, set by
//! a JSON function with `SQLITE_RESULT_SUBTYPE`) is passed as `json(?N)`, the
//! form the built-ins recognise as JSON-subtyped; a result is given the JSON
//! subtype when the function has `SQLITE_RESULT_SUBTYPE` and the evaluator
//! reports the value as carrying it.

use super::exec::{VdbeEnv, VdbeExec};
use super::mem::{
    MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, MEM_SUBTYPE, MEM_ZERO, Mem,
};
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::exec::eval::{self, EvalCtx, Params};
use crate::sql::ast;
use crate::sql::token::Param;
use crate::value::{Collation, Value, cmp_values_coll};
use crate::vm::codegen::func::{SQLITE_FUNC_BUILTIN, SQLITE_FUNC_NEEDCOLL, SQLITE_RESULT_SUBTYPE};
use crate::vm::codegen::vtab::VtabCtx;
use crate::vm::opcodes::OP_CollSeq;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

/// `JSON_SUBTYPE` (json.c): the subtype of JSON text values (`'J'`).
const JSON_SUBTYPE: u8 = 74;

fn param(i: usize) -> ast::Expr {
    ast::Expr::Parameter(Param::Numbered(i as u32 + 1))
}

/// The call `def(?1, …, ?argc)` as an AST expression for the evaluator.
fn call_expr(name: &str, args: Vec<ast::Expr>) -> ast::Expr {
    match name {
        "->" | "->>" => {
            let mut it = args.into_iter();
            let left = it.next().unwrap_or(ast::Expr::Literal(ast::Literal::Null));
            let right = it.next().unwrap_or(ast::Expr::Literal(ast::Literal::Null));
            ast::Expr::Binary {
                op: if name == "->" {
                    ast::BinaryOp::JsonExtract
                } else {
                    ast::BinaryOp::JsonExtractText
                },
                left: Box::new(left),
                right: Box::new(right),
            }
        }
        _ => ast::Expr::Function {
            name: String::from(name),
            distinct: false,
            args,
            star: false,
            filter: None,
            order_by: Vec::new(),
            over: None,
            span: ast::Span::none(),
        },
    }
}

impl VdbeExec<'_> {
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
            (f.0)(&mut ctx, &args, &mut out)?;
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
                return Err(Error::Error(alloc::format!(
                    "unable to use function {} in the requested context",
                    def.name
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
                let end = m.z.iter().position(|&b| b == 0).unwrap_or(m.z.len());
                let n = m.z[..end].iter().filter(|&&b| (b & 0xc0) != 0x80).count();
                Some(n as i64)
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
        let mut positional = Vec::with_capacity(argc);
        let mut args = Vec::with_capacity(argc);
        for i in 0..argc {
            let m = &self.a_mem[p2 + i];
            positional.push(m.to_value());
            let a = param(i);
            args.push(
                if m.flags & MEM_SUBTYPE != 0
                    && m.e_subtype == JSON_SUBTYPE
                    && m.flags & MEM_STR != 0
                {
                    call_expr("json", alloc::vec![a])
                } else {
                    a
                },
            );
        }
        // `pCtx->pColl` of a SQLITE_FUNC_NEEDCOLL function: the collation
        // of the OP_CollSeq just before this instruction.
        let p_coll = (def.func_flags & SQLITE_FUNC_NEEDCOLL != 0)
            .then(|| {
                (self.pc as usize)
                    .checked_sub(2)
                    .and_then(|i| self.p.a_op.get(i))
            })
            .flatten()
            .filter(|prev| prev.opcode == OP_CollSeq)
            .and_then(|prev| match &prev.p4 {
                P4::CollSeq(c) => Some(c.clone()),
                _ => None,
            });
        if let Some(coll) = &p_coll
            && (def.name == "min" || def.name == "max")
            && matches!(
                coll.coll,
                Collation::Binary | Collation::NoCase | Collation::RTrim
            )
        {
            // minmaxFunc (func.c), honouring the collation.
            let mask = if def.name == "min" { 0 } else { -1 };
            let v = if positional.iter().any(|v| matches!(v, Value::Null)) {
                Value::Null
            } else {
                let mut best = 0;
                for i in 1..positional.len() {
                    let cmp = match cmp_values_coll(&positional[best], &positional[i], coll.coll) {
                        core::cmp::Ordering::Less => -1,
                        core::cmp::Ordering::Equal => 0,
                        core::cmp::Ordering::Greater => 1,
                    };
                    if (cmp ^ mask) >= 0 {
                        best = i;
                    }
                }
                positional.swap_remove(best)
            };
            let out = &mut self.a_mem[op.p3 as usize];
            out.set_value(&v);
            out.flags &= !MEM_SUBTYPE;
            return Ok(());
        }
        // Otherwise the collation reaches the built-in as an explicit
        // COLLATE on its first argument.
        if let Some(coll) = &p_coll
            && !coll.name.eq_ignore_ascii_case("BINARY")
            && let Some(a0) = args.first_mut()
        {
            let e = core::mem::replace(a0, ast::Expr::Literal(ast::Literal::Null));
            *a0 = ast::Expr::Collate {
                expr: Box::new(e),
                collation: coll.name.clone(),
            };
        }
        let call = call_expr(&def.name, args);
        let params = Params {
            positional,
            named: Vec::new(),
        };
        let ctx = EvalCtx {
            row: &[],
            columns: &[],
            rowid: None,
            params: &params,
            anon_counter: core::cell::Cell::new(0),
            subqueries: env.func_host,
        };
        let v = eval::eval(&call, &ctx)?;
        let subtype = def.func_flags & SQLITE_RESULT_SUBTYPE != 0
            && crate::exec::func::carries_json_subtype(&call, &ctx);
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
