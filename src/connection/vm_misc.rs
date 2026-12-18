//! The connection side of the miscellaneous VM modules: `bytecode` /
//! `tables_used` / `sqlite_stmt` prepare statements without running them,
//! `carray` reads the arrays bound to parameters, and the `sqlite3` shell's
//! virtual tables are switched on per connection.

use super::Connection;
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::vdbe::Vdbe;
use crate::vtab::vm_carray::CArray;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// The text of the first statement of `sql` (through its `;`, if any).
fn first_statement(sql: &str) -> &str {
    let b = sql.as_bytes();
    for (i, _) in b.iter().enumerate().filter(|(_, c)| **c == b';') {
        if crate::util::complete::complete(&b[..=i]) {
            return &sql[..=i];
        }
    }
    sql
}

impl Connection {
    /// `sqlite3_prepare_v2(db, sql)` for the VM's virtual tables: the
    /// program of the first statement of `sql`, compiled but not run.
    pub(super) fn misc_vtab_prepare(&self, sql: &str) -> Result<Vdbe> {
        let invalid = || Error::Error(String::from("not a valid SQL statement"));
        let text = first_statement(sql);
        let stmt = crate::sql::parse(text)?
            .into_iter()
            .next()
            .ok_or_else(invalid)?;
        if super::vm_route_ddl::is_ddl_kind(&stmt) {
            self.vm_compile_ddl(&stmt, text, false)
        } else {
            self.vm_compile(&stmt)
        }
    }

    /// Run the query `sql` for a virtual table, not as a statement of its
    /// own (`sqlite_stmt` does not list it).
    pub(super) fn misc_vtab_query(&self, sql: &str) -> Result<Vec<Vec<Value>>> {
        let m = &self.misc;
        m.external.set(m.external.get() + 1);
        let r = self.query(sql).map(|r| r.rows);
        m.external.set(m.external.get() - 1);
        r
    }

    /// Bind `array` to the statement parameter `?param` (1-based; a named
    /// parameter has the number of its first appearance) for the
    /// `carray(?param)` table-valued function, like `sqlite3_carray_bind`.
    ///
    /// The binding belongs to the connection: it applies to every statement
    /// run with the parameter left unbound (NULL) until it is replaced or
    /// [cleared](Self::clear_carray_bindings). Elsewhere the parameter reads
    /// as NULL, as a pointer binding does in SQLite.
    ///
    /// ```
    /// use graphitesql::{CArray, Connection};
    /// let conn = Connection::open_memory().unwrap();
    /// conn.bind_carray(1, CArray::Int64(vec![10, 20, 30]));
    /// let r = conn.query("SELECT sum(value) FROM carray(?1)").unwrap();
    /// assert_eq!(r.rows[0][0], graphitesql::Value::Integer(60));
    /// ```
    pub fn bind_carray(&self, param: usize, array: CArray) {
        let var = param as i64;
        let mut b = self.misc.carrays.borrow_mut();
        b.retain(|(v, _)| *v != var);
        b.push((var, Rc::new(array)));
    }

    /// Remove every array bound with [`bind_carray`](Self::bind_carray).
    pub fn clear_carray_bindings(&self) {
        self.misc.carrays.borrow_mut().clear();
    }

    /// Register the `sqlite3` shell's eponymous virtual tables on this
    /// connection, as the shell's `open_db` does: `completion` (the
    /// candidates of the shell's tab completion) and, with `filesystem` (and
    /// the `std` feature), `fsdir` (a listing of a file or directory tree,
    /// contents included) and `zipfile` (ZIP archives: read, and written
    /// through `CREATE VIRTUAL TABLE … USING zipfile('x.zip')`). They are off
    /// by default: `fsdir` and `zipfile` give SQL access to the filesystem.
    pub fn register_shell_modules(&self, filesystem: bool) {
        self.misc.ext.shell_modules.set(true);
        if filesystem && cfg!(feature = "std") {
            self.misc.ext.shell_fsdir.set(true);
        }
    }

    /// The modules of the connection beyond graphitesql's own, for `PRAGMA
    /// module_list`.
    pub(super) fn misc_modules(&self) -> Vec<&'static str> {
        let mut out = Vec::new();
        if self.misc.ext.shell_modules.get() {
            out.push("completion");
        }
        if self.misc.ext.shell_fsdir.get() {
            out.push("fsdir");
            out.push("zipfile");
        }
        if self.misc.ext.carray_registered.get() {
            out.push("carray");
        }
        out
    }
}
