//! Shared-cache table locks: `OP_TableLock` (vdbe.c).

use super::VdbeOp;
use super::exec::VdbeEnv;
use crate::error::Result;
use alloc::string::String;

/// `case OP_TableLock`: take a read (`p3 == 0`) or write lock on the table
/// rooted at page `p2` of database `p1`, named `p4` (the name is what the
/// connection's shared-cache lock table keys on, and what the
/// `database table is locked: <name>` error reports). The connection skips
/// a read lock under `PRAGMA read_uncommitted` (`SQLITE_ReadUncommit`).
/// Only programs compiled for a shared-cache connection contain the opcode
/// (`sqlite3TableLock` is a no-op for an unsharable b-tree).
pub fn op_table_lock(op: &VdbeOp, env: &VdbeEnv<'_>) -> Result<()> {
    let Some(host) = env.func_host else {
        return Ok(());
    };
    let name = match &op.p4 {
        super::P4::Static(s) => String::from(*s),
        super::P4::Dynamic(z) => String::from_utf8_lossy(z).into_owned(),
        _ => String::new(),
    };
    host.table_lock(&name, op.p3 != 0)
}
