//! Transaction control (build.c `sqlite3BeginTransaction`,
//! `sqlite3EndTransaction`, `sqlite3Savepoint`).
//!
//! These statements compile to a single `OP_AutoCommit` / `OP_Savepoint`
//! (plus, for `BEGIN IMMEDIATE` / `BEGIN EXCLUSIVE`, one `OP_Transaction` per
//! database). The opcodes run in `vdbe::exec_ddl`; the connection then applies
//! the transaction-state change (`sqlite3VdbeHalt`'s commit / rollback).

use super::Parse;
use super::auth::{action, auth_check};
use crate::error::Result;
use crate::sql::ast::TransactionType;
use crate::vm::opcodes::*;
use crate::vm::vdbe::P4;

/// `SAVEPOINT_BEGIN`.
pub const SAVEPOINT_BEGIN: i32 = 0;
/// `SAVEPOINT_RELEASE`.
pub const SAVEPOINT_RELEASE: i32 = 1;
/// `SAVEPOINT_ROLLBACK`.
pub const SAVEPOINT_ROLLBACK: i32 = 2;

/// `sqlite3BeginTransaction`.
pub fn sqlite3_begin_transaction(p: &mut Parse, ty: TransactionType) -> Result<()> {
    if !auth_check(p, action::TRANSACTION, Some("BEGIN"), None, None)? {
        return Ok(());
    }
    if ty != TransactionType::Deferred {
        for i in 0..p.n_db() {
            // `sqlite3BtreeIsReadonly` (the TEMP database is always
            // writable).
            let readonly = if i == 0 {
                p.ddl.main_readonly
            } else {
                p.a_db().get(i as usize - 1).is_some_and(|d| d.readonly)
            };
            let e_txn_type = if readonly {
                0
            } else if ty == TransactionType::Exclusive {
                2
            } else {
                1
            };
            p.v.add_op2(OP_Transaction, i, e_txn_type);
        }
    }
    p.v.add_op0(OP_AutoCommit);
    Ok(())
}

/// `sqlite3EndTransaction`: `COMMIT` / `END` (`is_rollback` false) or
/// `ROLLBACK`.
pub fn sqlite3_end_transaction(p: &mut Parse, is_rollback: bool) -> Result<()> {
    let z = if is_rollback { "ROLLBACK" } else { "COMMIT" };
    if auth_check(p, action::TRANSACTION, Some(z), None, None)? {
        p.v.add_op2(OP_AutoCommit, 1, i32::from(is_rollback));
    }
    Ok(())
}

/// `sqlite3Savepoint`: `op` is `SAVEPOINT_BEGIN`, `SAVEPOINT_RELEASE` or
/// `SAVEPOINT_ROLLBACK`.
pub fn sqlite3_savepoint(p: &mut Parse, op: i32, name: &str) -> Result<()> {
    const AZ: [&str; 3] = ["BEGIN", "RELEASE", "ROLLBACK"];
    if !auth_check(
        p,
        action::SAVEPOINT,
        Some(AZ[op as usize]),
        Some(name),
        None,
    )? {
        return Ok(());
    }
    p.v.add_op4(
        OP_Savepoint,
        op,
        0,
        0,
        P4::Dynamic(name.as_bytes().to_vec()),
    );
    Ok(())
}
