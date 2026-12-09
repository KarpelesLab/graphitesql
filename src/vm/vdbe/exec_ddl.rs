//! The schema- and transaction-changing opcodes of vdbe.c (DDL area):
//! `OP_AutoCommit`, `OP_Savepoint`, `OP_Transaction` on a database other
//! than `main`, `OP_Vacuum`, `OP_ParseSchema`, `OP_DropTable` /
//! `OP_DropIndex` / `OP_DropTrigger` and `OP_JournalMode` (query form).
//!
//! In SQLite these opcodes reach into the connection (`db->autoCommit`,
//! `sqlite3VdbeHalt`'s commit, `sqlite3RunVacuum`, the in-memory schema
//! hashes). Here the connection is outside the interpreter: the opcode checks
//! what vdbe.c checks against the state the caller supplied in [`DdlExec`],
//! then records a [`DdlRequest`] the caller (`exec::vm_route_ddl`) carries
//! out once the program halts — exactly where `sqlite3VdbeHalt` would commit
//! or roll back. Catalog edits (`OP_ParseSchema`, `OP_Drop*`) set
//! [`DdlExec::schema_changed`]: the caller re-reads the schema from the
//! (already written) `sqlite_schema` table, which is what `OP_ParseSchema`
//! does row by row.

use super::exec::{StepResult, VdbeExec};
use super::{P4, VdbeOp};
use crate::error::{Error, Result};
use crate::pager::PageSource;
use alloc::string::String;

/// A connection-level action requested by a running program.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DdlRequest {
    /// `OP_AutoCommit`: set `db->autoCommit` to `auto_commit`, committing
    /// (or, with `rollback`, rolling back) the open transaction.
    AutoCommit {
        /// The desired `db->autoCommit`.
        auto_commit: bool,
        /// `ROLLBACK` rather than `COMMIT`.
        rollback: bool,
    },
    /// `OP_Savepoint`: `op` is `SAVEPOINT_BEGIN` / `_RELEASE` / `_ROLLBACK`.
    Savepoint {
        /// P1.
        op: i32,
        /// P4: the savepoint name.
        name: String,
    },
    /// `sqlite_attach(file, name, key)` (`attachFunc`): the text of the
    /// file and schema-name arguments (`None` for NULL).
    Attach {
        /// `argv[0]`.
        file: Option<String>,
        /// `argv[1]`.
        name: Option<String>,
    },
    /// `sqlite_detach(name)` (`detachFunc`).
    Detach {
        /// `argv[0]`.
        name: Option<String>,
    },
    /// `OP_Vacuum` of database `i_db`.
    Vacuum {
        /// P1.
        i_db: i32,
        /// The `VACUUM INTO` file name (the text in register P2).
        into: Option<String>,
    },
}

/// The DDL area's run-time state of one program execution.
#[derive(Debug, Clone)]
pub struct DdlExec {
    /// Input: `db->autoCommit` when the program starts.
    pub auto_commit: bool,
    /// Input: the journal mode name `OP_JournalMode` reports (`"delete"`,
    /// `"wal"`, …).
    pub journal_mode: &'static str,
    /// Output: the connection-level action to carry out after the halt.
    pub request: Option<DdlRequest>,
    /// Output: the program changed the catalog (`OP_ParseSchema`,
    /// `OP_DropTable`, …): the caller reloads its schema.
    pub schema_changed: bool,
    /// `ANALYZE`: the `StatAccum` objects `stat_init` allocated.
    pub stat_accums: alloc::vec::Vec<super::exec_analyze::StatAccum>,
    // ALTER TABLE area (added at the end).
    /// Input: the `db->flags` bits the ALTER TABLE functions read.
    pub rename_flags: crate::vm::rename::RenameFlags,
    /// The in-memory schema the ALTER TABLE functions see: read from the
    /// database at the first call and again after each `OP_ParseSchema`
    /// (the catalog of the connection, which the program's own
    /// `sqlite_schema` writes do not change until then).
    pub rename_schema: Option<alloc::rc::Rc<crate::schema::Schema>>,
}

impl Default for DdlExec {
    fn default() -> DdlExec {
        DdlExec {
            auto_commit: true,
            journal_mode: "delete",
            request: None,
            schema_changed: false,
            stat_accums: alloc::vec::Vec::new(),
            rename_flags: Default::default(),
            rename_schema: None,
        }
    }
}

impl VdbeExec<'_> {
    /// `case OP_AutoCommit`: the checks of vdbe.c; the commit / rollback
    /// itself is the caller's (`sqlite3VdbeHalt`). Always halts.
    pub(super) fn op_auto_commit(&mut self, op: &VdbeOp) -> Result<StepResult> {
        let desired = op.p1 != 0;
        let rollback = op.p2 != 0;
        if desired != self.ddl.auto_commit {
            self.ddl.request = Some(DdlRequest::AutoCommit {
                auto_commit: desired,
                rollback,
            });
            self.halted = true;
            self.rc = 0;
            return Ok(StepResult::Done);
        }
        self.halted = true;
        self.rc = 1;
        Err(Error::Error(
            if !desired {
                "cannot start a transaction within a transaction"
            } else if rollback {
                "cannot rollback - no transaction is active"
            } else {
                "cannot commit - no transaction is active"
            }
            .into(),
        ))
    }

    /// `case OP_Function` of the internal `sqlite_attach` /
    /// `sqlite_detach`: recorded for the caller, which opens or closes the
    /// database.
    pub(super) fn op_attach(&mut self, op: &VdbeOp) -> Result<()> {
        use super::mem::{MEM_INT, MEM_NULL, MEM_STR};
        let P4::FuncCtx(def, n_arg) = &op.p4 else {
            return Err(Error::Unsupported("vm: attach call"));
        };
        // sqlite3_value_text of each argument.
        let mut args = alloc::vec::Vec::new();
        for i in 0..*n_arg {
            let m = &self.a_mem[(op.p2 + i) as usize];
            args.push(if m.flags & MEM_NULL != 0 {
                None
            } else if m.flags & MEM_STR != 0 {
                Some(String::from_utf8_lossy(&m.z).into_owned())
            } else if m.flags & MEM_INT != 0 {
                Some(alloc::format!("{}", m.i))
            } else {
                return Err(Error::Unsupported("vm: attach argument type"));
            });
        }
        let mut args = args.into_iter();
        self.ddl.request = Some(if def.name == crate::vm::codegen::attach::ATTACH_FUNC {
            DdlRequest::Attach {
                file: args.next().flatten(),
                name: args.next().flatten(),
            }
        } else {
            DdlRequest::Detach {
                name: args.next().flatten(),
            }
        });
        Ok(())
    }

    /// `case OP_Savepoint`: recorded for the caller, which owns the pager
    /// savepoint stack.
    pub(super) fn op_savepoint(&mut self, op: &VdbeOp) {
        let name = match &op.p4 {
            P4::Dynamic(z) => String::from_utf8_lossy(z).into_owned(),
            P4::Static(s) => String::from(*s),
            _ => String::new(),
        };
        self.ddl.request = Some(DdlRequest::Savepoint { op: op.p1, name });
    }

    /// `case OP_ReadCookie` of the fields the generic arm does not model:
    /// `BTREE_FREE_PAGE_COUNT` (0) from the header; `BTREE_DATA_VERSION`
    /// (15) is a per-connection counter the VM cannot see.
    pub(super) fn op_read_cookie_ddl(
        &mut self,
        op: &VdbeOp,
        env: &super::exec::VdbeEnv,
    ) -> Result<()> {
        if !env.has_db(op.p1) || op.p3 != 0 {
            return Err(Error::Unsupported("vm: ReadCookie field"));
        }
        let v = match env.db(op.p1) {
            super::exec::PagerRef::Read(p) => p.header().freelist_count,
            super::exec::PagerRef::Write(w) => w.header().freelist_count,
        };
        self.a_mem[op.p2 as usize].set_int(i64::from(v as i32));
        Ok(())
    }

    /// `case OP_Transaction`: the connection already holds the locks (the
    /// router runs the program inside its statement transaction), so what
    /// is left is the read-only check of a write transaction (P2) and, with
    /// P5, the schema-cookie check of database P1 (`SQLITE_SCHEMA`).
    ///
    /// graphitesql creates its TEMP database lazily: until then TEMP is
    /// empty (cookie 0) and has no b-tree to lock (its schema table opens
    /// as an empty cursor; any other TEMP cursor declines at its open).
    pub(super) fn op_transaction(
        &mut self,
        op: &VdbeOp,
        env: &mut super::exec::VdbeEnv,
    ) -> Result<()> {
        use super::exec::PagerRef;
        if !env.has_db(op.p1) {
            return if op.p1 == 1 {
                Ok(())
            } else {
                Err(Error::Unsupported("vm: attached/temp databases"))
            };
        }
        let db = env.db(op.p1);
        if op.p2 != 0 && matches!(db, PagerRef::Read(_)) {
            return Err(Error::Error("attempt to write a readonly database".into()));
        }
        // sqlite3BtreeBeginTrans(WRITE) on a TEMP / attached database (the
        // connection takes main's before the statement runs).
        if op.p2 != 0
            && op.p1 != 0
            && let PagerRef::Write(w) = env.db_mut(op.p1)
        {
            w.begin_write()?;
        }
        let h = match env.db(op.p1) {
            PagerRef::Read(p) => p.header(),
            PagerRef::Write(w) => w.header(),
        };
        if op.p5 != 0 && h.schema_cookie != op.p3 as u32 {
            return Err(Error::Error("database schema has changed".into()));
        }
        Ok(())
    }

    /// `case OP_Vacuum`: recorded for the caller, which runs the journaled
    /// VACUUM (`sqlite3RunVacuum`).
    pub(super) fn op_vacuum(&mut self, op: &VdbeOp) -> Result<()> {
        // sqlite3RunVacuum
        let fail = |this: &mut Self, msg: &str| {
            this.halted = true;
            this.rc = 1;
            Err(Error::Error(msg.into()))
        };
        if !self.ddl.auto_commit {
            return fail(self, "cannot VACUUM from within a transaction");
        }
        let mut into = None;
        if op.p2 != 0 {
            use super::mem::{MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR};
            let m = &self.a_mem[op.p2 as usize];
            // sqlite3_value_type(pOut) != SQLITE_TEXT
            if m.flags & MEM_STR == 0
                || m.flags & (MEM_NULL | MEM_INT | MEM_REAL | MEM_INTREAL | MEM_BLOB) != 0
            {
                return fail(self, "non-text filename");
            }
            into = Some(String::from_utf8_lossy(&m.z).into_owned());
        }
        self.ddl.request = Some(DdlRequest::Vacuum { i_db: op.p1, into });
        Ok(())
    }

    /// `case OP_ParseSchema` / `OP_DropTable` / `OP_DropIndex` /
    /// `OP_DropTrigger`: the catalog is re-read by the caller.
    pub(super) fn op_schema_changed(&mut self) {
        self.ddl.schema_changed = true;
        self.ddl.rename_schema = None;
    }

    /// `case OP_Function` of the ALTER TABLE functions of alter.c
    /// ([`crate::vm::rename`]), which read the connection's schema.
    pub(super) fn op_rename_func(&mut self, op: &VdbeOp, env: &super::exec::VdbeEnv) -> Result<()> {
        let P4::FuncCtx(def, n_arg) = &op.p4 else {
            return Err(Error::Unsupported("vm: ALTER function call"));
        };
        let schema = match &self.ddl.rename_schema {
            Some(s) => s.clone(),
            None => {
                let s = alloc::rc::Rc::new(match &env.main {
                    super::exec::PagerRef::Read(p) => crate::schema::Schema::read(*p)?,
                    super::exec::PagerRef::Write(w) => crate::schema::Schema::read(&**w)?,
                });
                self.ddl.rename_schema = Some(s.clone());
                s
            }
        };
        let args: alloc::vec::Vec<crate::value::Value> = (0..*n_arg)
            .map(|i| self.a_mem[(op.p2 + i) as usize].to_value())
            .collect();
        let v = crate::vm::rename::call(&def.name, &args, &schema, self.ddl.rename_flags)?;
        self.a_mem[op.p3 as usize].set_value(&v);
        Ok(())
    }

    /// `case OP_JournalMode` with `P3 == PAGER_JOURNALMODE_QUERY` (the form
    /// `sqlite3ForceNotReadOnly` emits): store the current mode in P2.
    pub(super) fn op_journal_mode(&mut self, op: &VdbeOp) -> Result<()> {
        if op.p3 != -1 || op.p1 != 0 {
            return Err(Error::Unsupported("vm: journal mode change"));
        }
        self.a_mem[op.p2 as usize].set_str(self.ddl.journal_mode.as_bytes());
        Ok(())
    }
}

/// `btreeDropTable` on an auto-vacuum database (the `OP_Destroy` of
/// `destroyRootPage`): free b-tree `i_table`; unless it is the last root
/// page, move the last root page (`BTREE_LARGEST_ROOT_PAGE`) into its slot
/// (`relocatePage`) and free the old location. Returns the page number that
/// moved (`*piMoved`, 0 when none), which the program then fixes in
/// `sqlite_schema`. The pointer map is rebuilt from the b-tree forest when
/// the transaction commits.
pub(crate) fn btree_drop_table_autovacuum(
    wp: &mut crate::pager::WritePager,
    i_table: u32,
) -> Result<i64> {
    use crate::btree::page::BtreePage;
    let max_root = wp.header().largest_root_page;
    if i_table < 2 || i_table > max_root {
        return Err(Error::Corrupt(alloc::format!(
            "OP_Destroy of page {i_table} beyond the largest root page {max_root}"
        )));
    }
    let moved = if i_table == max_root {
        crate::btree::index_writer::free_tree(wp, i_table)?;
        0
    } else {
        // sqlite3BtreeClearTable: free everything below the root.
        let is_table = BtreePage::parse(wp.page(i_table)?)?.page_type().is_table();
        if is_table {
            crate::btree::clear_table(wp, i_table)?;
        } else {
            crate::btree::index_writer::clear_index(wp, i_table)?;
        }
        // relocatePage(pMove = maxRootPgno → iTable), then freePage(pMove).
        let bytes = wp.read_page(max_root)?;
        wp.write_page(i_table, bytes)?;
        wp.free_page(max_root)?;
        i64::from(max_root)
    };
    // The new largest root page skips the pending-byte and pointer-map
    // pages.
    let usable = wp.usable_size() as u32;
    let page_size = wp.header().page_size.max(1);
    let pending = (0x4000_0000u64 / u64::from(page_size) + 1) as u32;
    let mut new_max = max_root - 1;
    while new_max == pending || crate::btree::ptrmap::is_ptrmap_page(usable, new_max) {
        new_max -= 1;
    }
    wp.header_mut().largest_root_page = new_max;
    Ok(moved)
}

/// Whether `op` calls the internal `sqlite_attach` / `sqlite_detach`.
pub(super) fn is_attach_call(op: &VdbeOp) -> bool {
    use crate::vm::codegen::attach::{ATTACH_FUNC, DETACH_FUNC};
    matches!(&op.p4, P4::FuncCtx(def, _) if def.name == ATTACH_FUNC || def.name == DETACH_FUNC)
}
