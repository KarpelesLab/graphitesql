//! The transaction methods of the VM's virtual tables (vtab.c
//! `sqlite3VtabSync` / `sqlite3VtabCommit` / `sqlite3VtabRollback` /
//! `sqlite3VtabSavepoint`), called by the connection's transaction control.
//!
//! The connected tables live in the catalogs' VM schemas (`VmSchema`); a
//! module keeps track of whether it is part of the open transaction
//! (`db->aVTrans`) and treats the calls for a table outside it as no-ops.

use super::vm_route_ddl::vm_aux_write;
use super::{Backend, Connection};
use crate::error::Result;
use crate::value::Value;
use crate::vm;
use crate::vm::codegen::vtab::{VTable, VtabCtx};
use crate::vm::vdbe::exec::{PagerRef, VdbeEnv};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// A transaction event.
#[derive(Debug, Clone, Copy)]
pub(super) enum VtabTxn {
    /// `xSync` (the commit is about to happen).
    Sync,
    /// `xCommit` (after the commit).
    Commit,
    /// `xRollback`.
    Rollback,
    /// `xSavepoint(i)`.
    Savepoint(i32),
    /// `xRelease(i)`.
    Release(i32),
    /// `xRollbackTo(i)`.
    RollbackTo(i32),
}

impl Connection {
    /// The connected virtual tables of every catalog, with their database
    /// names (`db->aDb[].zDbSName`).
    fn vm_vtabs(&self) -> (Vec<Rc<VTable>>, Vec<String>) {
        let mut out = Vec::new();
        let mut names = alloc::vec![String::from("main"), String::from("temp")];
        let cookie = self.backend.source().header().schema_cookie;
        if let Ok(s) = vm::schema::VmSchema::of(&self.schema, cookie) {
            out.extend(s.vtabs.iter().filter_map(|t| t.vtab.clone()));
        }
        if let Some(d) = &self.temp_db {
            let c = d.backend.source().header().schema_cookie;
            if let Ok(s) = vm::schema::VmSchema::of_db(&d.schema, c, 1) {
                out.extend(s.vtabs.iter().filter_map(|t| t.vtab.clone()));
            }
        }
        for (i, d) in self.attached.iter().enumerate() {
            names.push(d.name.clone());
            let c = d.backend.source().header().schema_cookie;
            if let Ok(s) = vm::schema::VmSchema::of_db(&d.schema, c, i as i32 + 2) {
                out.extend(s.vtabs.iter().filter_map(|t| t.vtab.clone()));
            }
        }
        (out, names)
    }

    /// Deliver `ev` to every connected virtual table.
    pub(super) fn vm_vtab_txn(&mut self, ev: VtabTxn) -> Result<()> {
        if !self.use_vm() {
            return Ok(());
        }
        let (tabs, names) = self.vm_vtabs();
        if tabs.is_empty() {
            return Ok(());
        }
        let vars: [Value; 0] = [];
        let last = &self.last_insert_rowid;
        let main = match &mut self.backend {
            Backend::Write(w) => PagerRef::Write(w.as_mut()),
            Backend::Read(r) => PagerRef::Read(&**r),
        };
        let mut env = VdbeEnv {
            main,
            vars: &vars,
            last_insert_rowid: last,
            func_host: None,
            row_changes: None,
            aux: vm_aux_write(&mut self.temp_db, &mut self.attached),
        };
        let mut first_err = None;
        for vt in &tabs {
            let mut ctx = VtabCtx {
                env: &mut env,
                db_names: &names,
                on_conflict: 0,
                nochange: false,
                db_flags: 0,
            };
            let m = &vt.module;
            let r = match ev {
                VtabTxn::Sync => m.sync(&mut ctx),
                VtabTxn::Commit => m.commit(&mut ctx),
                VtabTxn::Rollback => m.rollback(&mut ctx),
                VtabTxn::Savepoint(i) => m.savepoint(&mut ctx, i),
                VtabTxn::Release(i) => m.release(&mut ctx, i),
                VtabTxn::RollbackTo(i) => m.rollback_to(&mut ctx, i),
            };
            if let Err(e) = r
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}
