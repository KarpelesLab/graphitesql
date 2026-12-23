//! The authorizer calls of VACUUM's internal statements.
//!
//! `sqlite3RunVacuum` does its work with SQL: it attaches the transient
//! database as `vacuum_XXXXXXXXXXXXXXXX`, begins a transaction, reads the
//! schema, replays each `CREATE TABLE` / `CREATE INDEX` into the transient
//! database, copies each table with `INSERT INTO … SELECT*FROM …`, and copies
//! the view, trigger and virtual-table rows of `sqlite_schema` (`execSql`).
//! Each statement is prepared with the connection's authorizer in place, so
//! the application sees every one of those actions, and a denial fails the
//! VACUUM.
//!
//! graphitesql rebuilds the database natively
//! ([`exec_vacuum`](super::Connection::exec_vacuum)); with an authorizer
//! registered, [`vacuum_authorize`](super::Connection::vacuum_authorize)
//! first makes the same calls, in the same order, by running the same
//! statements against an empty in-memory stand-in attached under the
//! transient name: the `CREATE` statements run there (the later statements
//! see their tables), the copies are only prepared. Nothing reaches the
//! application but the authorizer calls: the stand-in is attached and
//! detached with the authorizer set aside, and the commit and rollback hooks
//! are held back meanwhile.

use super::{Connection, auth_action as a};
use crate::error::{Error, Result};
use crate::vm::codegen::auth::AuthFn;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::RefCell;

/// `sqlite3_snprintf(.., "vacuum_%016llx", iRandom)`.
fn transient_name(conn: &Connection) -> String {
    let s = conn.rng_state.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
    conn.rng_state.set(s);
    let mut z = s;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    format!("vacuum_{:016x}", z ^ (z >> 31))
}

/// `"name"` (`%w` inside double quotes).
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The `CREATE …` text of a schema row, redirected into database `db` (the
/// `db->init.iDb = nDb` of the replay): the stored text names the object
/// right after its `CREATE TABLE` / `CREATE [UNIQUE] INDEX` keywords.
fn redirect_create(sql: &str, db: &str) -> Option<String> {
    let upper = sql.to_ascii_uppercase();
    let mut prefix = ["CREATE TABLE ", "CREATE UNIQUE INDEX ", "CREATE INDEX "]
        .iter()
        .find(|p| upper.starts_with(*p))?
        .len();
    if upper[prefix..].starts_with("IF NOT EXISTS ") {
        prefix += "IF NOT EXISTS ".len();
    }
    Some(format!(
        "{}{}.{}",
        &sql[..prefix],
        quoted(db),
        &sql[prefix..]
    ))
}

/// The text of the rows of a one-column result.
fn texts(r: &super::QueryResult) -> Vec<String> {
    r.rows
        .iter()
        .filter_map(|row| match row.first() {
            Some(crate::Value::Text(t)) => Some(t.to_string()),
            _ => None,
        })
        .collect()
}

impl Connection {
    /// Call the authorizer once, as `sqlite3AuthCheck` does: `Ok(true)` for
    /// `SQLITE_OK`, `Ok(false)` for `SQLITE_IGNORE`, the error of a denial
    /// (`not authorized`) or of any other answer (`authorizer
    /// malfunction`).
    fn vacuum_auth_check(
        &self,
        code: i32,
        a1: Option<&str>,
        a2: Option<&str>,
        db: Option<&str>,
    ) -> Result<bool> {
        let taken = self.authorizer.borrow_mut().take();
        let Some(mut cb) = taken else {
            return Ok(true);
        };
        let rc = cb(code, a1, a2, db, None);
        {
            let mut slot = self.authorizer.borrow_mut();
            if slot.is_none() {
                *slot = Some(cb);
            }
        }
        match rc {
            0 => Ok(true),
            2 => Ok(false),
            1 => Err(Error::Error("authorization denied".into())),
            _ => Err(Error::Error("authorizer malfunction".into())),
        }
    }

    /// The authorizer calls of `sqlite3RunVacuum` for database `i_db` (into
    /// the file `into`, for `VACUUM INTO`): see the module docs. A denial
    /// fails the VACUUM with its error; any other failure of the replay only
    /// ends it (the native rebuild reports the VACUUM's own errors).
    pub(super) fn vacuum_authorize(&mut self, i_db: i32, into: Option<&str>) -> Result<()> {
        if !self.has_authorizer() {
            return Ok(());
        }
        let z_db_main = match i_db {
            0 => String::from("main"),
            1 => String::from("temp"),
            i => match self.attached.get(i as usize - 2) {
                Some(d) => d.name.clone(),
                None => return Ok(()),
            },
        };
        let name = transient_name(self);
        // execSqlF("ATTACH %Q AS %s", zOut, zDbVacuum)
        if !self.vacuum_auth_check(a::ATTACH, Some(into.unwrap_or("")), None, None)? {
            return Ok(());
        }
        // A VACUUM INTO an existing file stops there ("output file already
        // exists", or the ATTACH's "file is not a database").
        #[cfg(feature = "std")]
        if let Some(path) = into
            && std::fs::metadata(path).is_ok_and(|m| m.len() > 0)
        {
            return Ok(());
        }
        let attach = format!("ATTACH ':memory:' AS {}", quoted(&name));
        if self.without_authorizer(|c| c.execute(&attach)).is_err() {
            return Ok(());
        }
        let commit_hook = self.commit_hook.borrow_mut().take();
        let rollback_hook = self.rollback_hook.borrow_mut().take();
        let saved = (
            self.last_insert_rowid.get(),
            self.changes.get(),
            self.total_changes.get(),
            self.foreign_keys,
            self.ignore_check_constraints,
        );
        // The stand-in holds the `sqlite_`-named tables (`sqlite_stat1`, …;
        // the schema is writable while vacuuming) under an alias, which
        // the authorizer sees as the real name.
        let aliases: Rc<RefCell<Vec<(String, String)>>> = Rc::default();
        let inner: Rc<RefCell<Option<Box<AuthFn>>>> =
            Rc::new(RefCell::new(self.authorizer.borrow_mut().take()));
        // Whether an answer failed a statement (neither OK nor IGNORE).
        // (The action of the answer that failed a statement, if any: a
        // denied FUNCTION fails it with SQLITE_ERROR, any other SQLITE_AUTH.)
        let denied: Rc<core::cell::Cell<Option<i32>>> = Rc::default();
        {
            let (aliases, inner) = (Rc::clone(&aliases), Rc::clone(&inner));
            let denied = Rc::clone(&denied);
            *self.authorizer.borrow_mut() = Some(Box::new(move |code, a1, a2, db, ctx| {
                let map = aliases.borrow();
                let real = |z: Option<&str>| -> Option<String> {
                    z.map(|z| {
                        map.iter()
                            .find(|(al, _)| al.eq_ignore_ascii_case(z))
                            .map_or(z, |(_, real)| real.as_str())
                            .to_string()
                    })
                };
                let (a1, a2) = (real(a1), real(a2));
                let rc = match inner.borrow_mut().as_mut() {
                    Some(cb) => cb(code, a1.as_deref(), a2.as_deref(), db, ctx),
                    None => 0,
                };
                if rc != 0 && rc != 2 {
                    denied.set(Some(code));
                }
                rc
            }));
        }
        let r = self.vacuum_auth_replay(&z_db_main, &name, &aliases);
        // (The application's callback back in place, unless the replay
        // replaced the wrapper.)
        let wrapper_in_place = self.authorizer.borrow_mut().take().is_some();
        let cb = inner.borrow_mut().take();
        if wrapper_in_place {
            *self.authorizer.borrow_mut() = cb;
        }
        let detach = format!("DETACH {}", quoted(&name));
        self.without_authorizer(|c| {
            if !c.is_autocommit() {
                let _ = c.execute("ROLLBACK");
            }
            let _ = c.execute(&detach);
        });
        self.foreign_keys = saved.3;
        self.ignore_check_constraints = saved.4;
        self.last_insert_rowid.set(saved.0);
        self.changes.set(saved.1);
        self.total_changes.set(saved.2);
        if self.commit_hook.borrow().is_none() {
            *self.commit_hook.borrow_mut() = commit_hook;
        }
        if self.rollback_hook.borrow().is_none() {
            *self.rollback_hook.borrow_mut() = rollback_hook;
        }
        match r {
            // A statement `sqlite3RunVacuum` prepares itself fails it with
            // the code's own message (`execSql` returns before recording
            // one); one run from the rows of its SELECT, with the message
            // of the failed prepare.
            Err((nested, e)) if denied.get().is_some() => {
                let msg = e.to_string();
                let msg = msg.strip_prefix("error: ").unwrap_or(&msg);
                // (The statement fails with SQLITE_ERROR: the shell shows no
                // code.)
                let auth = denied.get() != Some(a::FUNCTION);
                Err(Error::Error(match (nested, auth) {
                    (true, _) => msg.into(),
                    (false, true) => "authorization denied".into(),
                    (false, false) => "SQL logic error".into(),
                }))
            }
            _ => Ok(()),
        }
    }

    /// The statements of `sqlite3RunVacuum` after its ATTACH, run against
    /// the stand-in `vac` (see [`vacuum_authorize`](Self::vacuum_authorize)).
    fn vacuum_auth_replay(
        &mut self,
        main: &str,
        vac: &str,
        aliases: &RefCell<Vec<(String, String)>>,
    ) -> core::result::Result<(), (bool, Error)> {
        let top = |e: Error| (false, e);
        let nested = |e: Error| (true, e);
        // `db->flags &= ~SQLITE_ForeignKeys; |= SQLITE_IgnoreChecks`.
        self.foreign_keys = false;
        self.ignore_check_constraints = true;
        self.execute("BEGIN").map_err(top)?;
        // Mirror the schema: the tables, then the indexes.
        let tables = self.query(&format!(
            "SELECT sql FROM {}.sqlite_schema WHERE type='table'AND name<>'sqlite_sequence' AND coalesce(rootpage,1)>0",
            quoted(main)
        )).map_err(top)?;
        for sql in texts(&tables) {
            let sql = match crate::sql::parse_one(&sql) {
                Ok(crate::sql::ast::Statement::CreateTable(ct))
                    if ct.name.len() >= 7 && ct.name[..7].eq_ignore_ascii_case("sqlite_") =>
                {
                    let alias = format!("graphitesql_vacuum_{}", ct.name);
                    aliases.borrow_mut().push((alias.clone(), ct.name.clone()));
                    // `CREATE TABLE <name>…`: the name is the third word.
                    match sql.find(&ct.name) {
                        Some(i) => format!("{}{}{}", &sql[..i], alias, &sql[i + ct.name.len()..]),
                        None => continue,
                    }
                }
                _ => sql,
            };
            if let Some(z) = redirect_create(&sql, vac) {
                self.execute(&z).map_err(nested)?;
            }
        }
        let indexes = self
            .query(&format!(
                "SELECT sql FROM {}.sqlite_schema WHERE type='index'",
                quoted(main)
            ))
            .map_err(top)?;
        for sql in texts(&indexes) {
            if let Some(z) = redirect_create(&sql, vac) {
                self.execute(&z).map_err(nested)?;
            }
        }
        // Copy each table (prepared: the stand-in stays empty).
        let copies = self.query(&format!(
            "SELECT'INSERT INTO {vac}.'||quote(name)||' SELECT*FROM{}.'||quote(name)FROM {vac}.sqlite_schema WHERE type='table'AND coalesce(rootpage,1)>0",
            quoted(main)
        )).map_err(top)?;
        for sql in texts(&copies) {
            // (An aliased table is copied from its real name.)
            let sql = aliases.borrow().iter().fold(sql, |z, (al, real)| {
                let src = format!("FROM{}.'{}'", quoted(main), al);
                z.replace(&src, &format!("FROM{}.'{}'", quoted(main), real))
            });
            if sql.starts_with("INS") {
                let stmt = crate::sql::parse_one(&sql).map_err(nested)?;
                self.misc.ext.vacuum.set(true);
                let r = self.vm_authorize(&stmt, &sql);
                self.misc.ext.vacuum.set(false);
                r.map_err(nested)?;
            }
        }
        // `INSERT INTO vac.sqlite_schema SELECT*FROM "main".sqlite_schema
        // WHERE …`: the INSERT on the schema table (writable while
        // vacuuming), then its SELECT.
        if self
            .vacuum_auth_check(a::INSERT, Some("sqlite_master"), None, Some(vac))
            .map_err(top)?
        {
            let sql = format!(
                "SELECT*FROM {}.sqlite_schema WHERE type IN('view','trigger') OR(type='table'AND rootpage=0)",
                quoted(main)
            );
            let stmt = crate::sql::parse_one(&sql).map_err(top)?;
            self.vm_authorize(&stmt, &sql).map_err(top)?;
        }
        Ok(())
    }
}
