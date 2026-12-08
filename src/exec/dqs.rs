//! SQLite's double-quoted string literal fallback ("DQS"). A double-quoted
//! bare identifier that names no column in any enclosing scope is taken as a
//! string literal (`SELECT "abc"` yields `'abc'`), controlled per connection by
//! `SQLITE_DBCONFIG_DQS_DML` (DML statements) and `SQLITE_DBCONFIG_DQS_DDL`
//! (`CREATE`/`ALTER`). Both default to on, as in the default library build
//! (`SQLITE_DQS=3`); the `sqlite3` shell is built with `SQLITE_DQS=0`, so
//! graphite's CLI turns both off.

use super::Connection;
use crate::sql::ast::Statement;
use core::cell::Cell;

/// Restores the enclosing statement's DQS setting when dropped.
pub(super) struct DqsScope<'a> {
    cell: &'a Cell<bool>,
    prev: bool,
}

impl Drop for DqsScope<'_> {
    fn drop(&mut self) {
        self.cell.set(self.prev);
    }
}

impl Connection {
    /// Enable or disable double-quoted string literals in DML statements —
    /// `sqlite3_db_config(db, SQLITE_DBCONFIG_DQS_DML, on, …)`. On by default.
    pub fn set_dqs_dml(&self, on: bool) {
        self.dqs_dml.set(on);
    }

    /// Whether double-quoted string literals are accepted in DML statements.
    pub fn dqs_dml(&self) -> bool {
        self.dqs_dml.get()
    }

    /// Enable or disable double-quoted string literals in DDL statements
    /// (`CREATE …`, `ALTER TABLE`) — `SQLITE_DBCONFIG_DQS_DDL`. On by default.
    pub fn set_dqs_ddl(&self, on: bool) {
        self.dqs_ddl.set(on);
    }

    /// Whether double-quoted string literals are accepted in DDL statements.
    pub fn dqs_ddl(&self) -> bool {
        self.dqs_ddl.get()
    }

    /// Put the DQS setting for `stmt` (DDL or DML) in force until the returned
    /// scope drops (restoring the enclosing statement's).
    pub(super) fn dqs_scope(&self, stmt: &Statement) -> DqsScope<'_> {
        DqsScope {
            cell: &self.dqs_now,
            prev: self.dqs_enter(stmt),
        }
    }

    pub(super) fn dqs_enter(&self, stmt: &Statement) -> bool {
        let ddl = matches!(
            stmt,
            Statement::CreateTable(_)
                | Statement::CreateIndex(_)
                | Statement::CreateView(_)
                | Statement::CreateTrigger(_)
                | Statement::Alter(_)
        );
        let on = if ddl {
            self.dqs_ddl.get()
        } else {
            self.dqs_dml.get()
        };
        self.dqs_now.replace(on)
    }

    /// Whether an unresolved column reference is instead a DQS string literal:
    /// unqualified, written in double quotes, and DQS in force.
    pub(super) fn dqs_string(&self, table: Option<&str>, quoted: bool) -> bool {
        quoted && table.is_none() && self.dqs_now.get()
    }
}
