//! Extended result codes for uniqueness conflicts. SQLite words a `PRIMARY
//! KEY`, a rowid and a `UNIQUE` conflict identically (`UNIQUE constraint
//! failed: t.a`) but reports `SQLITE_CONSTRAINT_PRIMARYKEY` (1555) when the
//! violated index is the table's primary key (an `INTEGER PRIMARY KEY` rowid
//! alias included), `SQLITE_CONSTRAINT_ROWID` (2579) for an explicit rowid on a
//! table without one, and `SQLITE_CONSTRAINT_UNIQUE` (2067) otherwise
//! (`sqlite3UniqueConstraint` / `sqlite3RowidConstraint` in build.c). The
//! message names the table and columns, so the code is recovered from the
//! schema once the error reaches the public API.

use super::Connection;
use crate::error::Error;
use crate::schema::Schema;
use crate::sql::ast::{ColumnConstraint, Statement, TableConstraint};
use alloc::string::String;
use alloc::vec::Vec;

const PRIMARYKEY: i32 = 1555;
const ROWID: i32 = 2579;

/// The declared primary-key columns of `table` in `schema` (empty when it has
/// none), or `None` when the table is unknown there.
fn pk_columns(schema: &Schema, table: &str) -> Option<Vec<String>> {
    let obj = schema.table(table)?;
    let parsed = schema.parse_sql(obj.sql.as_deref()?).ok()?;
    let Statement::CreateTable(ct) = &*parsed else {
        return None;
    };
    let mut pk = Vec::new();
    for c in &ct.columns {
        if c.constraints
            .iter()
            .any(|k| matches!(k, ColumnConstraint::PrimaryKey { .. }))
        {
            pk.push(c.name.clone());
        }
    }
    for tc in &ct.constraints {
        if let TableConstraint::PrimaryKey(cols, _) = tc {
            pk.extend(cols.iter().map(|(n, _)| n.clone()));
        }
    }
    Some(pk)
}

impl Connection {
    /// Give a uniqueness conflict its exact extended code (see the module
    /// docs). Every other error passes through unchanged.
    pub(super) fn classify_constraint(&self, e: Error) -> Error {
        let Error::Constraint(m) = &e else { return e };
        let Some(detail) = m.strip_prefix("UNIQUE constraint failed: ") else {
            return e;
        };
        // `T.c1, T.c2` — an expression index is reported as `index 'name'`,
        // which can never be the primary key.
        let mut table = None;
        let mut cols = Vec::new();
        for part in detail.split(", ") {
            let Some((t, c)) = part.split_once('.') else {
                return e;
            };
            table.get_or_insert(t);
            cols.push(c);
        }
        let Some(table) = table else { return e };
        let schemas = core::iter::once(&self.schema)
            .chain(self.temp_db.as_ref().map(|d| &d.schema))
            .chain(self.attached.iter().map(|d| &d.schema));
        let Some(pk) = schemas.into_iter().find_map(|s| pk_columns(s, table)) else {
            return e;
        };
        let code = if pk.len() == cols.len()
            && pk.iter().zip(&cols).all(|(p, c)| p.eq_ignore_ascii_case(c))
        {
            PRIMARYKEY
        } else if cols.len() == 1 && cols[0] == "rowid" {
            ROWID
        } else {
            return e;
        };
        let Error::Constraint(m) = e else {
            unreachable!()
        };
        Error::ConstraintCode(m, code)
    }
}
