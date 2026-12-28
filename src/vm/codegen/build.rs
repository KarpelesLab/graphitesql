//! Schema-object helpers used by every statement compiler (build.c, the
//! `sqlite3OpenTable` / affinity-string helpers of insert.c, and the
//! `FROM`-clause lookup of select.c / delete.c).

use super::Parse;
use super::tree::{SrcItem, SrcList};
use crate::error::{Error, Result};
use crate::sql::ast;
use crate::vm::schema::*;
use crate::vm::vdbe::P4;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// `struct TableLock`: one shared-cache table lock a statement takes.
#[derive(Debug, Clone)]
pub struct TableLock {
    /// `iDb`.
    pub i_db: i32,
    /// `iTab`: the table's root page.
    pub i_tab: u32,
    /// `isWriteLock`.
    pub is_write_lock: bool,
    /// `zLockName`.
    pub z_lock_name: String,
}

/// The table-lock state of a [`Parse`] (`aTableLock` of the top-level
/// parse, plus `sqlite3BtreeSharable` of the main database).
#[derive(Debug, Default)]
pub struct TableLocks {
    /// `sqlite3BtreeSharable(db->aDb[0].pBt)`: the connection is on a
    /// shared cache. Ordinary connections take no table locks, so their
    /// programs carry no `OP_TableLock`.
    pub sharable: bool,
    /// `aTableLock`, in the order the locks were first requested.
    pub a: Vec<TableLock>,
}

/// `sqlite3TableLock` / `lockTable` (build.c): record that the statement
/// needs a (read or write) lock on table `i_tab`, coded as an
/// `OP_TableLock` by `codeTableLocks` in `sqlite3FinishCoding`.
pub fn sqlite3_table_lock(p: &mut Parse, i_db: i32, i_tab: u32, is_write_lock: bool, z_name: &str) {
    if i_db == 1 || !p.table_locks.sharable {
        return;
    }
    if let Some(l) = p
        .table_locks
        .a
        .iter_mut()
        .find(|l| l.i_db == i_db && l.i_tab == i_tab)
    {
        l.is_write_lock |= is_write_lock;
        return;
    }
    p.table_locks.a.push(TableLock {
        i_db,
        i_tab,
        is_write_lock,
        z_lock_name: z_name.to_string(),
    });
}

/// `codeTableLocks` (build.c).
pub fn code_table_locks(p: &mut Parse) {
    for l in core::mem::take(&mut p.table_locks.a) {
        p.v.add_op4(
            crate::vm::opcodes::OP_TableLock,
            l.i_db,
            l.i_tab as i32,
            i32::from(l.is_write_lock),
            P4::Dynamic(l.z_lock_name.into_bytes()),
        );
    }
}

/// `SQLITE_WriteSchema` (`db->flags`) in `Parse::trig.db_flags`, set only
/// when `sqlite3WritableSchema(db)`: `PRAGMA writable_schema` on and
/// `SQLITE_DBCONFIG_DEFENSIVE` off.
pub const SQLITE_WriteSchema: u32 = 0x0000_0001;

/// `sqlite3IsReadOnly` (delete.c) of an ordinary table outside a nested
/// parse: the schema table (`TF_Readonly`, root page 1) may not be
/// modified unless `sqlite3WritableSchema(db)`.
pub fn sqlite3_is_read_only(p: &Parse, tab: &Table) -> Result<()> {
    if tab.tnum == 1 && !tab.is_virtual() && p.trig.db_flags & SQLITE_WriteSchema == 0 {
        return Err(Error::Error(format!(
            "table {} may not be modified",
            tab.name
        )));
    }
    Ok(())
}

/// `sqlite3OpenTable` (insert.c): open cursor `i_cur` on table `tab`.
///
/// A WITHOUT ROWID table opens its PRIMARY KEY index.
pub fn sqlite3_open_table(p: &mut Parse, i_cur: i32, i_db: i32, tab: &Table, opcode: u8) {
    sqlite3_table_lock(
        p,
        i_db,
        tab.tnum,
        opcode == crate::vm::opcodes::OP_OpenWrite,
        &tab.name,
    );
    if tab.has_rowid() {
        p.v.add_op4_int(opcode, i_cur, tab.tnum as i32, i_db, tab.n_nv_col());
        p.v.comment(tab.name.clone());
    } else {
        let pk = tab
            .pk_index()
            .expect("WITHOUT ROWID table has a PRIMARY KEY");
        p.v.add_op3(opcode, i_cur, pk.tnum as i32, i_db);
        match sqlite3_key_info_of_index(p, pk) {
            Ok(k) => p.v.append_p4(P4::KeyInfo(Rc::new(k))),
            Err(e) => p.error_msg(e.to_string()),
        }
        p.v.comment(tab.name.clone());
    }
}

/// `sqlite3VdbeSetP4KeyInfo`: set the last op's P4 to the index's KeyInfo.
pub fn sqlite3_vdbe_set_p4_key_info(p: &mut Parse, idx: &Index) -> Result<()> {
    let k = sqlite3_key_info_of_index(p, idx)?;
    p.v.append_p4(P4::KeyInfo(Rc::new(k)));
    Ok(())
}

/// `sqlite3IndexAffinityStr` (insert.c).
pub fn sqlite3_index_affinity_str(tab: &Table, idx: &Index) -> Vec<u8> {
    idx.ai_column
        .iter()
        .take(idx.n_column as usize)
        .map(|&x| {
            let aff = if x >= 0 {
                tab.a_col[x as usize].affinity
            } else {
                SQLITE_AFF_INTEGER
            };
            aff.clamp(SQLITE_AFF_BLOB, SQLITE_AFF_NUMERIC)
        })
        .collect()
}

/// `sqlite3TableAffinityStr` (insert.c): column affinities with trailing
/// BLOB/NONE entries trimmed.
pub fn sqlite3_table_affinity_str(tab: &Table) -> Vec<u8> {
    let mut z: Vec<u8> = tab
        .a_col
        .iter()
        .filter(|c| c.col_flags & COLFLAG_VIRTUAL == 0)
        .map(|c| c.affinity)
        .collect();
    while z.last().is_some_and(|&a| a <= SQLITE_AFF_BLOB) {
        z.pop();
    }
    z
}

/// `sqlite3PrimaryKeyIndex`.
pub fn sqlite3_primary_key_index(tab: &Table) -> Option<&Rc<Index>> {
    tab.p_index.iter().find(|i| i.is_primary_key())
}

/// What [`sqlite3_locate_db`] found for a name.
pub enum Located {
    /// A modelled table (its `i_db` is the database holding it).
    Table(Rc<Table>),
    /// A view of database `i` (whose schema is given).
    View(Rc<VmSchema>, i32),
    /// No such object: the `no such table` message.
    Missing(String),
}

/// `sqlite3LocateTable` (the lookup of `sqlite3FindTable`): the object
/// `z_db.z_name`, or for an unqualified name the first database holding it
/// (TEMP, main, then the attached ones; only [`Parse::fixed_db`] inside a
/// view or trigger of another database). `Unsupported` for an object this
/// port does not model.
pub fn sqlite3_locate_db(p: &Parse, z_db: Option<&str>, z_name: &str) -> Result<Located> {
    // `sqlite3ReadSchema` (a `SELECT` prepared once the encoding is fixed
    // reads a corrupt schema only here).
    for i_db in 0..p.n_db() {
        p.db_schema(i_db).check_loaded(false)?;
    }
    let order: Vec<i32> = match (z_db, p.fixed_db()) {
        (Some(z), _) => p.find_db_name(z).into_iter().collect(),
        (None, Some(i)) => alloc::vec![i],
        (None, None) => p.db_search_order(None),
    };
    for i_db in order {
        let s = p.db_schema(i_db);
        if let Some(t) = s.find_table(z_name) {
            return Ok(Located::Table(Rc::clone(t)));
        }
        if s.find_view(z_name).is_some() {
            return Ok(Located::View(s, i_db));
        }
        if s.has_unported(z_name) {
            // A virtual table without a connected instance
            // (sqlite3ViewGetColumnNames: sqlite3VtabCallConnect fails).
            if let Some(v) = s.unconnected_vtab(z_name) {
                return Err(Error::Error(VmSchema::vtab_connect_error(v)));
            }
            // A connected virtual table: every caller looks virtual tables
            // up first (`sqlite3_src_list_vtab`, …).
            if s.find_vtab(z_name).is_some() {
                return Err(super::internal_error("virtual table located as a table"));
            }
            // A table definition the schema load could not build: SQLite
            // refuses to load such a schema at all.
            return Err(Error::Corrupt(format!(
                "malformed database schema ({z_name})"
            )));
        }
    }
    // The schema tables (`sqlite3FindTable`'s `sqlite_` fallback): every
    // schema holds its own (`sqlite_master`, TEMP's `sqlite_temp_master`).
    if let Some(i_db) = schema_table_db(p, z_db, z_name) {
        return Ok(Located::Table(Rc::new(super::ddl::schema_table_of(i_db)?)));
    }
    let msg = match (z_db, p.fixed_db()) {
        (Some(z), _) => format!("no such table: {z}.{z_name}"),
        (None, Some(i)) => format!("no such table: {}.{z_name}", p.db_name(i)),
        (None, None) => format!("no such table: {z_name}"),
    };
    Ok(Located::Missing(msg))
}

/// The database whose schema table `z_db.z_name` names, if it names one
/// (`sqlite3FindTable`: the legacy and preferred names of `sqlite_master`
/// and `sqlite_temp_master`; inside a view or trigger an unqualified name
/// only finds its own database's).
pub fn schema_table_db(p: &Parse, z_db: Option<&str>, z_name: &str) -> Option<i32> {
    if z_name.len() < 7 || !z_name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return None;
    }
    let rest = &z_name[7..];
    let is = |w: &str| rest.eq_ignore_ascii_case(w);
    match (z_db, p.fixed_db()) {
        (Some(z), _) => {
            let i = p.find_db_name(z)?;
            if i == 1 {
                (is("temp_master") || is("temp_schema") || is("schema") || is("master"))
                    .then_some(1)
            } else {
                (is("schema") || is("master")).then_some(i)
            }
        }
        (None, fixed) => {
            let i = if is("master") || is("schema") {
                0
            } else if is("temp_master") || is("temp_schema") {
                1
            } else {
                return None;
            };
            // A view / trigger body only sees its own database.
            fixed.is_none_or(|f| f == i).then_some(i)
        }
    }
}

/// The `Table` of a view named as the target of an INSERT / UPDATE /
/// DELETE (`sqlite3LocateTable` finds the view's `Table`): its columns are
/// not known yet — [`sqlite3_view_get_column_names`] computes them where
/// the statement compiler calls `sqlite3ViewGetColumnNames`.
fn dml_view_stub(name: &str, i_db: i32) -> Table {
    let mut tab = super::subquery::ephemeral_table(String::from(name), Vec::new(), 0);
    tab.tab_flags = super::subquery::TF_IsView | super::subquery::TF_NoVisibleRowid;
    tab.i_db = i_db;
    tab
}

/// `IsView(pTab)`.
pub fn is_view(tab: &Table) -> bool {
    tab.tab_flags & super::subquery::TF_IsView != 0
}

/// `sqlite3ViewGetColumnNames` of the DML target `src.a[0]` (a no-op
/// unless it is a view): its columns, computed from the view's SELECT.
pub fn sqlite3_view_get_column_names(p: &mut Parse, src: &mut SrcList) -> Result<()> {
    let Some(stub) = src.a[0].p_tab.clone() else {
        return Ok(());
    };
    // A virtual table: sqlite3VtabCallConnect.
    if stub.vtab.is_some() {
        return super::vtab::sqlite3_vtab_call_connect(p, &stub);
    }
    if !is_view(&stub) || !stub.a_col.is_empty() {
        return Ok(());
    }
    let i_db = stub.i_db;
    let s = p.db_schema(i_db);
    let view = s
        .find_view(&stub.name)
        // `is_view(stub)`: the stub was made from this very view.
        .ok_or_else(|| super::internal_error("view not modelled"))?
        .clone();
    let saved = core::mem::replace(&mut p.vars.fixed_db, (i_db != 1).then_some(i_db));
    let r = super::subquery::view_get_column_names(p, &view);
    p.vars.fixed_db = saved;
    let mut tab = r?;
    tab.i_db = i_db;
    src.a[0].p_tab = Some(Rc::new(tab));
    Ok(())
}

/// `sqlite3IsReadOnly`'s view check: a view is writable only through
/// triggers (`pTrigger`, which must hold more than the statement's
/// RETURNING trigger).
pub fn sqlite3_is_read_only_view(
    p: &mut Parse,
    tab: &Table,
    p_trigger: Option<&super::trigger::TriggerList>,
) -> Result<()> {
    let writable = p_trigger
        .is_some_and(|l| !(l.len() == 1 && matches!(l[0], super::trigger::TrigRef::Returning)));
    if is_view(tab) && !writable {
        let msg = format!("cannot modify {} because it is a view", tab.name);
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    Ok(())
}

/// `sqlite3LocateTableItem` + `sqlite3SrcListAppend` for a single named
/// table: resolve `name` and allocate its cursor
/// (`sqlite3SrcListAssignCursors`).
///
/// Tables the read path does not handle yet are refused here: a table with
/// VIRTUAL generated columns and indexes (the covering-index rewrite of
/// `sqlite3WhereEnd` does not map storage columns yet). DML that does not
/// plan a scan uses [`sqlite3_src_list_single_dml`].
pub fn sqlite3_src_list_single(
    p: &mut Parse,
    name: &str,
    schema: Option<&str>,
    alias: Option<&str>,
    hint: Option<&ast::IndexHint>,
) -> Result<SrcList> {
    sqlite3_src_list_single_dml(p, name, schema, alias, hint)
}

/// [`sqlite3_src_list_single`] without the read-path restrictions, for the
/// statements that never plan a scan of the table (INSERT, the truncate
/// DELETE).
pub fn sqlite3_src_list_single_dml(
    p: &mut Parse,
    name: &str,
    schema: Option<&str>,
    alias: Option<&str>,
    hint: Option<&ast::IndexHint>,
) -> Result<SrcList> {
    // ALTER TABLE's nested statements over the TEMP schema table.
    let (name, schema) = if super::ddl::nested_temp_schema_name(p, schema, name) {
        ("sqlite_temp_master", None)
    } else {
        (name, schema)
    };
    let tab = match sqlite3_locate_db(p, schema, name)? {
        Located::Table(t) => t,
        Located::View(_, i_db) => Rc::new(dml_view_stub(name, i_db)),
        Located::Missing(msg) => return Err(Error::Error(msg)),
    };
    let (not_indexed, z_indexed_by) = match hint {
        None => (false, None),
        Some(ast::IndexHint::NotIndexed) => (true, None),
        Some(ast::IndexHint::IndexedBy(z)) => {
            // sqlite3IndexedByLookup (no error offset).
            match tab
                .p_index
                .iter()
                .find(|ix| ix.name.eq_ignore_ascii_case(z))
            {
                Some(ix) => (false, Some(ix.name.clone())),
                None => {
                    let msg = format!("no such index: {z}");
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
            }
        }
    };
    let i_cursor = p.n_tab;
    p.n_tab += 1;
    Ok(SrcList {
        a: alloc::vec![SrcItem {
            z_name: name.to_string(),
            z_alias: alias.map(|a| a.to_string()),
            // The database as written: UPDATE ... FROM re-locates the target
            // from a copy of this list (updateFromSelect).
            z_database: schema.map(|s| s.to_string()),
            fixed_schema: p.fixed_db(),
            p_tab: Some(tab),
            i_cursor,
            not_indexed,
            z_indexed_by,
            ..SrcItem::default()
        }],
    })
}

/// `sqlite3VdbeAddOp4` with a dynamic string P4 of exactly the affinity
/// bytes (`OP_Affinity`, `OP_MakeRecord`).
pub fn add_affinity_op(p: &mut Parse, op: u8, p1: i32, p2: i32, p3: i32, z_aff: &[u8]) -> i32 {
    p.v.add_op4(op, p1, p2, p3, P4::Dynamic(z_aff.to_vec()))
}
