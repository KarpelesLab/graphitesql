//! Canonical object names. SQLite matches table/index/view/trigger names ASCII
//! case-insensitively and, once a statement has resolved its target, works with
//! the name *as declared* (`pTab->zName`): that spelling is what lands in
//! `sqlite_schema.tbl_name`, `sqlite_sequence`, constraint messages
//! (`UNIQUE constraint failed: MixedCase.Val`) and the update hook. The
//! schema lookups fold case; this pass rewrites a statement's target name to
//! the declared spelling before it runs, so every downstream use agrees.

use super::Connection;
use crate::schema::ObjectType;
use crate::sql::ast::Statement;
use alloc::string::String;

impl Connection {
    /// The declared spelling of the table or view `name` in the active `main`
    /// catalog, when it differs from `name` only by ASCII case.
    fn declared_table_name(&self, name: &str) -> Option<String> {
        let obj = self.schema.objects().iter().find(|o| {
            matches!(o.obj_type, ObjectType::Table | ObjectType::View)
                && o.name.eq_ignore_ascii_case(name)
        })?;
        (obj.name != name).then(|| obj.name.clone())
    }

    /// Rewrite the target table name of a DML/DDL statement to its declared
    /// spelling (see the module docs). A no-op when the name is already exact
    /// or names no table/view (the statement then reports its usual error).
    pub(super) fn canonicalize_target_name(&self, stmt: &mut Statement) {
        let slot: &mut String = match stmt {
            Statement::Insert(s) => &mut s.table,
            Statement::Update(s) => &mut s.table,
            Statement::Delete(s) => &mut s.table,
            Statement::CreateIndex(s) => &mut s.table,
            // (A trigger keeps its `ON` table as written, like SQLite.) `RENAME TO` keeps the new spelling verbatim; only the target being
            // altered is canonicalized.
            Statement::Alter(s) => &mut s.table,
            _ => return,
        };
        if let Some(declared) = self.declared_table_name(slot) {
            *slot = declared;
        }
    }
}
