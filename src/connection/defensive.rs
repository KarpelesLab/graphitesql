//! Defensive mode (`SQLITE_DBCONFIG_DEFENSIVE`): while it is on, the shadow
//! tables backing a virtual table (FTS5 `%_data`, R-Tree `%_node`, …) are
//! read-only to ordinary SQL — they may not be modified, dropped, altered,
//! indexed, given triggers, written by a trigger, or created by name. The
//! virtual-table module itself still maintains them (its internal writes do
//! not pass through these statement-level checks).

use super::{Connection, DbRef};
use crate::error::{Error, Result};
use crate::schema::{ObjectType, Schema};
use crate::sql::ast::{DropKind, Statement};
use alloc::format;
use alloc::string::String;

/// The shadow-table suffixes a virtual-table module claims (`xShadowName`).
fn module_shadow_names(module: &str) -> &'static [&'static str] {
    match module.to_ascii_lowercase().as_str() {
        "fts5" => &["config", "content", "data", "docsize", "idx"],
        "fts3" | "fts4" => &["content", "docsize", "segdir", "segments", "stat"],
        "rtree" | "rtree_i32" | "geopoly" => &["node", "parent", "rowid"],
        _ => &[],
    }
}

/// The module name of a `CREATE VIRTUAL TABLE … USING module(…)` statement.
fn vtab_module(sql: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let at = lower.find(" using ")? + " using ".len();
    let rest = sql[at..].trim_start();
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .unwrap_or(rest.len());
    (end > 0).then(|| String::from(&rest[..end]))
}

/// `sqlite3ShadowTableName`: whether `name` is (or would be) a shadow table of
/// a virtual table in `schema` — the text before its last `_` names a virtual
/// table whose module claims the suffix after it.
pub(super) fn is_shadow_name(schema: &Schema, name: &str) -> bool {
    let Some(us) = name.rfind('_') else {
        return false;
    };
    let (base, suffix) = (&name[..us], &name[us + 1..]);
    schema.objects().iter().any(|o| {
        o.obj_type == ObjectType::Table
            && o.name.eq_ignore_ascii_case(base)
            && o.sql.as_deref().is_some_and(|sql| {
                sql.get(..14)
                    .is_some_and(|p| p.eq_ignore_ascii_case("CREATE VIRTUAL"))
                    && vtab_module(sql).is_some_and(|m| {
                        module_shadow_names(&m)
                            .iter()
                            .any(|s| s.eq_ignore_ascii_case(suffix))
                    })
            })
    })
}

impl Connection {
    /// Turn defensive mode on or off (`SQLITE_DBCONFIG_DEFENSIVE`). Off by
    /// default for the library, as in SQLite; the `sqlite3` shell (and
    /// graphite's CLI) turn it on.
    pub fn set_defensive(&self, on: bool) {
        self.defensive.set(on);
    }

    /// Whether defensive mode is on.
    pub fn defensive(&self) -> bool {
        self.defensive.get()
    }

    /// Turn `PRAGMA writable_schema` on or off
    /// (`SQLITE_DBCONFIG_WRITABLE_SCHEMA`: `SQLITE_WriteSchema` and
    /// `SQLITE_NoSchemaError`). While it is on and defensive mode is off,
    /// `INSERT` / `UPDATE` / `DELETE` may change `sqlite_schema` directly;
    /// the connection keeps its catalog until the schema cookie changes, as
    /// SQLite does.
    pub fn set_writable_schema(&self, on: bool) {
        use crate::vm::codegen::pragma::db_flags::{SQLITE_NoSchemaError, SQLITE_WriteSchema};
        let bits = SQLITE_WriteSchema | SQLITE_NoSchemaError;
        let mut x = self.vm_pragma.borrow_mut();
        if on {
            x.flags |= bits;
        } else {
            x.flags &= !bits;
        }
    }

    /// Whether `PRAGMA writable_schema` is on (whatever defensive mode says).
    pub fn writable_schema(&self) -> bool {
        use crate::vm::codegen::pragma::db_flags::SQLITE_WriteSchema;
        self.vm_pragma.borrow().flags & SQLITE_WriteSchema != 0
    }

    /// The catalog a (possibly qualified) existing table reference resolves in.
    fn schema_for(&self, qual: Option<&str>, name: &str) -> Option<&Schema> {
        let db = match qual {
            None => self.unqualified_db(name),
            Some(q) => self.resolve_db(Some(q)).ok()?,
        };
        if db == DbRef::Temp && self.temp_db.is_none() {
            return None;
        }
        Some(self.db_parts(db).0)
    }

    /// `sqlite3ShadowTableName`: `name` is a shadow-table name of a virtual
    /// table in the main or TEMP database.
    fn shadow_name_anywhere(&self, name: &str) -> bool {
        is_shadow_name(&self.schema, name)
            || self
                .temp_db
                .as_ref()
                .is_some_and(|d| is_shadow_name(&d.schema, name))
    }

    fn is_shadow(&self, qual: Option<&str>, name: &str) -> bool {
        self.schema_for(qual, name)
            .is_some_and(|s| s.table(name).is_some() && is_shadow_name(s, name))
    }

    /// Reject a user statement that would touch a shadow table while defensive
    /// mode is on, with SQLite's messages.
    pub(super) fn check_defensive(&self, stmt: &Statement) -> Result<()> {
        if !self.defensive.get() || self.exec_depth.get() > 1 {
            return Ok(());
        }
        let err = |m: String| Err(Error::Error(m));
        match stmt {
            Statement::Insert(s) if self.is_shadow(s.schema.as_deref(), &s.table) => {
                err(format!("table {} may not be modified", s.table))
            }
            Statement::Update(s) if self.is_shadow(s.schema.as_deref(), &s.table) => {
                err(format!("table {} may not be modified", s.table))
            }
            Statement::Delete(s) if self.is_shadow(s.schema.as_deref(), &s.table) => {
                err(format!("table {} may not be modified", s.table))
            }
            Statement::Drop(d)
                if d.kind == DropKind::Table && self.is_shadow(d.schema.as_deref(), &d.name) =>
            {
                err(format!("table {} may not be dropped", d.name))
            }
            Statement::Alter(a) if self.is_shadow(a.schema.as_deref(), &a.table) => {
                err(format!("table {} may not be altered", a.table))
            }
            Statement::CreateIndex(ci) if self.is_shadow(ci.schema.as_deref(), &ci.table) => {
                err(format!("table {} may not be indexed", ci.table))
            }
            // sqlite3CheckObjectName (sqlite3ShadowTableName looks the
            // virtual table up in any database).
            Statement::CreateIndex(ci) if self.shadow_name_anywhere(&ci.name) => err(format!(
                "object name reserved for internal use: {}",
                ci.name
            )),
            Statement::CreateView(cv) if self.shadow_name_anywhere(&cv.name) => err(format!(
                "object name reserved for internal use: {}",
                cv.name
            )),
            Statement::CreateTrigger(ct) => {
                if self.is_shadow(None, &ct.table) {
                    return err("cannot create triggers on shadow tables".into());
                }
                if self.shadow_name_anywhere(&ct.name) {
                    return err(format!(
                        "object name reserved for internal use: {}",
                        ct.name
                    ));
                }
                for step in &ct.body {
                    let target = match step {
                        Statement::Insert(s) => Some((&s.schema, &s.table)),
                        Statement::Update(s) => Some((&s.schema, &s.table)),
                        Statement::Delete(s) => Some((&s.schema, &s.table)),
                        _ => None,
                    };
                    if let Some((q, t)) = target {
                        let shadow = match q {
                            Some(q) => self
                                .resolve_db(Some(q))
                                .ok()
                                .filter(|db| *db != DbRef::Temp || self.temp_db.is_some())
                                .is_some_and(|db| is_shadow_name(self.db_parts(db).0, t)),
                            None => {
                                is_shadow_name(&self.schema, t)
                                    || self
                                        .temp_db
                                        .as_ref()
                                        .is_some_and(|d| is_shadow_name(&d.schema, t))
                            }
                        };
                        if shadow {
                            return err(format!(
                                "trigger \"{}\" may not write to shadow table \"{}\"",
                                ct.name, t
                            ));
                        }
                    }
                }
                Ok(())
            }
            Statement::CreateTable(ct) => {
                let schema = match ct.schema.as_deref() {
                    Some(q) => self.resolve_db(Some(q)).ok().and_then(|db| {
                        (db != DbRef::Temp || self.temp_db.is_some()).then(|| self.db_parts(db).0)
                    }),
                    None => Some(&self.schema),
                };
                if schema.is_some_and(|s| is_shadow_name(s, &ct.name)) {
                    return err(format!(
                        "object name reserved for internal use: {}",
                        ct.name
                    ));
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }
}
