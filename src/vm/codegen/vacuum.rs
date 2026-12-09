//! `VACUUM` (vacuum.c `sqlite3Vacuum`).
//!
//! The statement compiles to one `OP_Vacuum`; at run time the opcode hands
//! the request to the connection, which runs graphitesql's journaled VACUUM
//! (`sqlite3RunVacuum`).

use super::Parse;
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::opcodes::*;
use alloc::format;
use alloc::vec::Vec;

/// `sqlite3FindDb` for the databases the VM knows (`main`, `temp`).
pub fn sqlite3_find_db(z_name: &str) -> Option<i32> {
    if z_name.eq_ignore_ascii_case("main") {
        Some(0)
    } else if z_name.eq_ignore_ascii_case("temp") {
        Some(1)
    } else {
        None
    }
}

/// `sqlite3Vacuum`.
pub fn sqlite3_vacuum(p: &mut Parse, nm: Option<&str>, into: Option<&ast::Expr>) -> Result<()> {
    let mut i_db = 0;
    if let Some(nm) = nm {
        // sqlite3TwoPartName(pNm, pNm) → sqlite3FindDb.
        i_db = match sqlite3_find_db(nm).or_else(|| p.find_db_name(nm)) {
            Some(i) => i,
            None => {
                p.error_msg(format!("unknown database {nm}"));
                return Ok(());
            }
        };
    }
    if i_db != 1 || into.is_some() {
        if i_db == 1 {
            // sqlite3OpenTempDatabase. The connection's OP_Vacuum request
            // handler rebuilds main for iDb 1 (it swaps in attached
            // databases only): declined until it handles TEMP.
            return Err(Error::Unsupported("vm: VACUUM temp INTO"));
        }
        let mut i_into_reg = 0;
        if let Some(e) = into {
            // sqlite3ResolveSelfReference(pParse, 0, 0, pInto, 0): no
            // table, NC_IsDDL.
            use super::resolve::{NC_IsDDL, NameContext, sqlite3_resolve_expr_names};
            let mut x = super::tree::expr_from_ast(e, &mut p.vars)?;
            let mut src = super::tree::SrcList { a: Vec::new() };
            let mut nc = NameContext {
                p_src_list: Some(&mut src),
                nc_flags: NC_IsDDL,
            };
            sqlite3_resolve_expr_names(p, &mut nc, &mut x)?;
            p.n_mem += 1;
            i_into_reg = p.n_mem;
            super::expr::sqlite3_expr_code(p, &x, i_into_reg)?;
        }
        p.v.add_op2(OP_Vacuum, i_db, i_into_reg);
    }
    Ok(())
}
