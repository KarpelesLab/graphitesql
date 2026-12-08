//! `ATTACH` / `DETACH` (attach.c `codeAttach`).
//!
//! The statement compiles to a call of the internal `sqlite_attach(file,
//! name, key)` / `sqlite_detach(name)` function and an `OP_Expire`. At run
//! time the function call hands the request to the connection, which opens
//! or closes the database (`attachFunc` / `detachFunc`).

use super::Parse;
use crate::error::{Error, Result};
use crate::sql::ast::{self, Expr, Literal};
use crate::vm::opcodes::*;
use crate::vm::schema::FuncDef;
use alloc::rc::Rc;
use alloc::string::String;

/// The name of the `attach_func` `FuncDef`.
pub const ATTACH_FUNC: &str = "sqlite_attach";
/// The name of the `detach_func` `FuncDef`.
pub const DETACH_FUNC: &str = "sqlite_detach";

/// `resolveAttachExpr` for the shapes this port takes: a bare identifier
/// becomes a string; a literal is coded as is. Anything else (parameters,
/// expressions) stays on the legacy engine.
fn attach_arg(e: &Expr) -> Result<Expr> {
    match e {
        Expr::Column {
            schema: None,
            table: None,
            column,
            ..
        } => Ok(Expr::Literal(Literal::Str(column.clone()))),
        Expr::Literal(_) => Ok(e.clone()),
        _ => Err(Error::Unsupported("vm: ATTACH argument shape")),
    }
}

/// `codeAttach`: code `args` (`None` is a NULL expression) into a 4-register
/// range, call `func` on the last `n_arg` of the first three, then
/// `OP_Expire expire`.
fn code_attach(
    p: &mut Parse,
    func: &str,
    n_arg: i32,
    args: [Option<Expr>; 3],
    expire: i32,
) -> Result<()> {
    let reg_args = p.get_temp_range(4);
    for (i, a) in args.iter().enumerate() {
        let reg = reg_args + i as i32;
        match a {
            Some(e) => {
                let x = super::tree::expr_from_ast(e, &mut p.vars)?;
                super::expr::sqlite3_expr_code(p, &x, reg)?;
            }
            None => {
                p.v.add_op2(OP_Null, 0, reg);
            }
        }
    }
    let def = Rc::new(FuncDef {
        name: String::from(func),
        n_arg: n_arg as i16,
        // SQLITE_UTF8 (the attach_func / detach_func FUNCTION definitions).
        func_flags: 1,
        i_arg: 0,
        x_finalize: false,
        x_value: false,
    });
    super::expr::sqlite3_vdbe_add_function_call(
        p,
        0,
        reg_args + 3 - n_arg,
        reg_args + 3,
        n_arg,
        def,
        0,
    );
    p.v.add_op1(OP_Expire, expire);
    Ok(())
}

/// `ATTACH [DATABASE] file AS name` (`sqlite3Attach`).
pub fn sqlite3_attach(p: &mut Parse, file: &ast::Expr, name: &str) -> Result<()> {
    let file = attach_arg(file)?;
    let name = Expr::Literal(Literal::Str(String::from(name)));
    code_attach(p, ATTACH_FUNC, 3, [Some(file), Some(name), None], 1)
}

/// `DETACH [DATABASE] name` (`sqlite3Detach`).
pub fn sqlite3_detach(p: &mut Parse, name: &str) -> Result<()> {
    let name = Expr::Literal(Literal::Str(String::from(name)));
    code_attach(p, DETACH_FUNC, 1, [None, None, Some(name)], 0)
}
