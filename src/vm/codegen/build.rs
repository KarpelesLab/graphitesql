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
        match sqlite3_key_info_of_index(pk) {
            Ok(k) => p.v.append_p4(P4::KeyInfo(Rc::new(k))),
            Err(e) => p.error_msg(e.to_string()),
        }
        p.v.comment(tab.name.clone());
    }
}

/// `sqlite3VdbeSetP4KeyInfo`: set the last op's P4 to the index's KeyInfo.
pub fn sqlite3_vdbe_set_p4_key_info(p: &mut Parse, idx: &Index) -> Result<()> {
    let k = sqlite3_key_info_of_index(idx)?;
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

/// `sqlite3LocateTableItem` + `sqlite3SrcListAppend` for a single named
/// main-database table: resolve `name` and allocate its cursor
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
    let l = sqlite3_src_list_single_dml(p, name, schema, alias, hint)?;
    let tab = l.a[0].p_tab.as_ref().expect("table");
    if tab.tab_flags & TF_HAS_VIRTUAL != 0 && !tab.p_index.is_empty() {
        return Err(Error::Unsupported("vm: VIRTUAL columns with indexes"));
    }
    Ok(l)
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
    if let Some(s) = schema
        && !s.eq_ignore_ascii_case("main")
    {
        return Err(Error::Unsupported("vm: attached / temp schemas"));
    }
    let tab = match p.schema.find_table(name) {
        Some(t) => t.clone(),
        None => {
            if p.schema.has_unported(name) {
                return Err(Error::Unsupported("vm: table shape not ported"));
            }
            return Err(Error::Error(format!("no such table: {name}")));
        }
    };
    let (not_indexed, z_indexed_by) = match hint {
        None => (false, None),
        Some(ast::IndexHint::NotIndexed) => (true, None),
        Some(ast::IndexHint::IndexedBy(z)) => {
            // sqlite3IndexedByLookup (planner package); an unknown index
            // ("no such index") is reported by the legacy engine.
            match tab
                .p_index
                .iter()
                .find(|ix| ix.name.eq_ignore_ascii_case(z))
            {
                Some(ix) => (false, Some(ix.name.clone())),
                None => return Err(Error::Unsupported("vm: INDEXED BY an unknown index")),
            }
        }
    };
    let i_cursor = p.n_tab;
    p.n_tab += 1;
    Ok(SrcList {
        a: alloc::vec![SrcItem {
            z_name: name.to_string(),
            z_alias: alias.map(|a| a.to_string()),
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
