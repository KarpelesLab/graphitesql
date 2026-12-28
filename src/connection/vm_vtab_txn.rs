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
    pub(super) fn vm_vtabs(&self) -> (Vec<Rc<VTable>>, Vec<String>) {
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

    /// `sqlite3VtabSavepoint(SAVEPOINT_BEGIN, iStatement-1)` of
    /// `OP_Transaction`: a statement that opens a statement journal inside
    /// a transaction opens a savepoint on every virtual table of the
    /// transaction (an FTS3 table flushes its pending terms there), not
    /// just on those it uses.
    ///
    /// `sp` is the statement's own pager savepoint, just opened (if any): as in
    /// `OP_Transaction`, the virtual tables' savepoint comes *before* the
    /// b-tree statement transaction, so what `xSavepoint` writes (FTS
    /// flushing its pending terms) outlives the statement's rollback. The
    /// pager savepoint is reopened after it.
    pub(super) fn vm_vtab_stmt_begin(
        &mut self,
        uses_stmt_journal: bool,
        sp: Option<&str>,
    ) -> Result<()> {
        if uses_stmt_journal && !self.is_autocommit() {
            let tabs = self.vm_vtabs();
            if tabs.0.is_empty() {
                return Ok(());
            }
            let depth = self.open_savepoints as i32;
            let Some(sp) = sp else {
                return self.vm_vtab_txn_on(tabs, VtabTxn::Savepoint(depth));
            };
            let main_has = self.backend.writer()?.savepoint_position(sp).is_some();
            if main_has {
                let _ = self.backend.writer()?.release_savepoint(sp);
            }
            self.release_attached(sp)?;
            let r = self.vm_vtab_txn_on(tabs, VtabTxn::Savepoint(depth));
            if main_has {
                self.backend.writer()?.savepoint(sp);
            }
            self.savepoint_attached(sp)?;
            r?;
        }
        Ok(())
    }

    /// The end of such a statement (`vdbeCloseStatement`'s
    /// `sqlite3VtabSavepoint` calls): `SAVEPOINT_RELEASE`, after
    /// `SAVEPOINT_ROLLBACK` when the statement is undone; nothing when the
    /// whole transaction is rolled back (`xRollback` reaches the tables).
    pub(super) fn vm_vtab_stmt_end(&mut self, uses_stmt_journal: bool, op: super::HaltOp) {
        if uses_stmt_journal && !self.is_autocommit() {
            let depth = self.open_savepoints as i32;
            if op == super::HaltOp::RollbackAll {
                return;
            }
            if op == super::HaltOp::Rollback {
                let _ = self.vm_vtab_txn(VtabTxn::RollbackTo(depth));
            }
            let _ = self.vm_vtab_txn(VtabTxn::Release(depth));
        }
    }

    /// Deliver `ev` to every connected virtual table.
    pub(super) fn vm_vtab_txn(&mut self, ev: VtabTxn) -> Result<()> {
        let tabs = self.vm_vtabs();
        self.vm_vtab_txn_on(tabs, ev)
    }

    /// Deliver `ev` to the tables of a [`vm_vtabs`](Self::vm_vtabs) taken
    /// earlier: committing / rolling back TEMP and the attached databases
    /// reloads their catalogs (and so reconnects their virtual tables), so
    /// `xCommit` / `xRollback` must reach the instances of the transaction.
    pub(super) fn vm_vtab_txn_on(
        &mut self,
        (tabs, names): (Vec<Rc<VTable>>, Vec<String>),
        ev: VtabTxn,
    ) -> Result<()> {
        if tabs.is_empty() {
            return Ok(());
        }
        let vars: [Value; 0] = [];
        let last = &self.last_insert_rowid;
        // The modules' internal statements (an FTS3 xSync flushing its
        // pending terms) consult the authorizer.
        let host = TxnHost {
            authorizer: &self.authorizer,
            misc: &self.misc,
        };
        let main = match &mut *self.backend {
            Backend::Write(w) => PagerRef::Write(w.as_mut()),
            Backend::Read(r) => PagerRef::Read(&**r),
        };
        let mut env = VdbeEnv {
            main,
            vars: &vars,
            last_insert_rowid: last,
            func_host: Some(&host),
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
            // The rows the module's nested statements changed (an FTS3
            // xSync flushing its pending terms) count in total_changes().
            let n = m.take_shadow_changes();
            if n != 0 {
                self.total_changes.set(self.total_changes.get() + n);
            }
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

/// The connection services a virtual table's transaction method reaches:
/// the authorizer, for its internal statements.
struct TxnHost<'a> {
    authorizer: &'a super::auth::AuthSlot,
    misc: &'a crate::vtab::vm_stmt::ConnMisc,
}

impl crate::vm::vdbe::host::FuncHost for TxnHost<'_> {
    fn vtab_auth_take(&self) -> Option<alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>> {
        super::auth::auth_lend(self.authorizer, self.misc)
    }
    fn vtab_auth_restore(&self, cb: alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>) {
        super::auth::auth_unlend(self.authorizer, self.misc, cb);
    }
    fn vtab_stmt_epoch(&self) -> u64 {
        self.misc.stmt_epoch.get()
    }
    fn vtab_conn_ext(&self) -> Option<alloc::rc::Rc<crate::vtab::vm_stmt::VmConnExt>> {
        Some(alloc::rc::Rc::clone(&self.misc.ext))
    }
}
