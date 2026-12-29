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
    /// The in-memory schemas the ALTER TABLE functions see (every
    /// database): read from the databases at the first call and again after
    /// each `OP_ParseSchema` (the catalogs of the connection, which the
    /// program's own `sqlite_schema` writes do not change until then).
    pub rename_schema: Option<alloc::rc::Rc<crate::vm::rename::RenameDbs>>,
    // PRAGMA area (added at the end).
    /// Input (`OP_JournalMode`): the journal of each database, by `iDb`
    /// (`None`: not open, or not supplied: `journal_mode` is main's).
    pub journal_dbs: alloc::vec::Vec<Option<JournalDb>>,
    /// Output: the journal-mode changes `OP_JournalMode` made, `(iDb,
    /// mode)`, for the caller to carry out on the pagers.
    pub journal_changes: alloc::vec::Vec<(i32, &'static str)>,
    /// Output: the statements `OP_SqlExec` ran, `(P1, P2, SQL)`, for the
    /// caller to run once the program halts (`PRAGMA optimize`'s
    /// `ANALYZE`s, which change nothing the rest of the program reads).
    pub sql_exec: alloc::vec::Vec<(i32, i32, String)>,
    /// Input (`OP_ReadCookie` of `BTREE_DATA_VERSION`, `PRAGMA
    /// data_version`): the connection's data-version counter of each
    /// database, by `iDb` (`None`: not supplied). (Added at the end.)
    pub data_versions: alloc::vec::Vec<Option<i64>>,
}

/// The journal of one database, as `OP_JournalMode` reads it from its
/// pager.
#[derive(Debug, Clone, Copy)]
pub struct JournalDb {
    /// `sqlite3PagerGetJournalMode`: the mode's name.
    pub mode: &'static str,
    /// `pPager->memDb` (or a temporary file: no WAL).
    pub mem: bool,
    /// `sqlite3PagerWalSupported`: the pager can open a WAL.
    pub wal_ok: bool,
    /// `sqlite3PagerOkToChangeJournalMode`: no write transaction has
    /// changed the database yet.
    pub can_change: bool,
}

impl DdlExec {
    /// The state of a fresh execution ([`Default`]), keeping the
    /// allocations.
    pub(super) fn reset(&mut self) {
        self.auto_commit = true;
        self.journal_mode = "delete";
        if self.request.is_some() {
            self.request = None;
        }
        self.schema_changed = false;
        if !self.stat_accums.is_empty() {
            self.stat_accums.clear();
        }
        self.rename_flags = Default::default();
        if self.rename_schema.is_some() {
            self.rename_schema = None;
        }
        if !self.journal_dbs.is_empty() {
            self.journal_dbs.clear();
        }
        if !self.journal_changes.is_empty() {
            self.journal_changes.clear();
        }
        if !self.sql_exec.is_empty() {
            self.sql_exec.clear();
        }
        if !self.data_versions.is_empty() {
            self.data_versions.clear();
        }
    }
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
            journal_dbs: alloc::vec::Vec::new(),
            journal_changes: alloc::vec::Vec::new(),
            sql_exec: alloc::vec::Vec::new(),
            data_versions: alloc::vec::Vec::new(),
        }
    }
}

impl VdbeExec<'_> {
    /// `case OP_AutoCommit`: the checks of vdbe.c; the commit / rollback
    /// itself is the caller's (`sqlite3VdbeHalt`). Always halts.
    pub(super) fn op_auto_commit(&mut self, op: &VdbeOp) -> Result<StepResult> {
        let desired = op.p1 != 0;
        let rollback = op.p2 != 0;
        if desired != self.s.ddl.auto_commit {
            self.s.ddl.request = Some(DdlRequest::AutoCommit {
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
        use super::mem::{MEM_BLOB, MEM_NULL, MEM_STR};
        // (`is_attach_call` matched the P4 of the call.)
        let P4::FuncCtx(def, n_arg) = &op.p4 else {
            return Err(crate::vm::codegen::internal_error(
                "sqlite_attach call without P4_FUNCCTX",
            ));
        };
        // sqlite3_value_text of each argument, read as the C string
        // attachFunc / detachFunc take: a number's text, a blob's bytes, up
        // to the first NUL.
        let mut args = alloc::vec::Vec::new();
        for i in 0..n_arg.argc {
            let m = &self.a_mem[(op.p2 + i) as usize];
            args.push(if m.flags & MEM_NULL != 0 {
                None
            } else {
                let mut t = m.clone();
                if t.flags & (MEM_STR | MEM_BLOB) == 0 {
                    t.stringify(false);
                } else {
                    t.expand_blob();
                }
                let z = t.z.split(|&b| b == 0).next().unwrap_or_default();
                Some(String::from_utf8_lossy(z).into_owned())
            });
        }
        let mut args = args.into_iter();
        self.s.ddl.request = Some(if def.name == crate::vm::codegen::attach::ATTACH_FUNC {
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
        self.s.ddl.request = Some(DdlRequest::Savepoint { op: op.p1, name });
    }

    /// `case OP_ReadCookie` of the fields the generic arm does not model:
    /// `BTREE_FREE_PAGE_COUNT` (0) from the header, and
    /// `BTREE_DATA_VERSION` (15), a per-connection counter the connection
    /// answers ([`FuncHost::data_version`](super::host::FuncHost::data_version))
    /// or the caller supplies in [`DdlExec::data_versions`].
    pub(super) fn op_read_cookie_ddl(
        &mut self,
        op: &VdbeOp,
        env: &super::exec::VdbeEnv,
    ) -> Result<()> {
        /// `BTREE_DATA_VERSION`.
        const BTREE_DATA_VERSION: i32 = 15;
        let host_version = (op.p3 == BTREE_DATA_VERSION)
            .then(|| env.func_host.and_then(|h| h.data_version(op.p1)))
            .flatten();
        let v = if let Some(v) = host_version {
            v
        } else if op.p3 == BTREE_DATA_VERSION {
            match self
                .s
                .ddl
                .data_versions
                .get(op.p1 as usize)
                .copied()
                .flatten()
            {
                Some(v) => v,
                // TEMP is private to the connection: no other connection
                // ever changes it, so its counter keeps its first value.
                None if op.p1 == 1 => 1,
                None => {
                    return Err(Error::Unsupported(
                        "vm: data_version the router did not supply",
                    ));
                }
            }
        } else if !env.has_db(op.p1) {
            // The TEMP database graphitesql has not created yet: empty.
            0
        } else {
            let n = match env.db(op.p1) {
                super::exec::PagerRef::Read(p) => p.header().freelist_count,
                super::exec::PagerRef::Write(w) => w.header().freelist_count,
            };
            i64::from(n as i32)
        };
        self.a_mem[op.p2 as usize].set_int(v);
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
            // (The caller supplies every attached database.)
            return if op.p1 == 1 {
                Ok(())
            } else {
                Err(crate::vm::codegen::internal_error(
                    "OP_Transaction of an attached database not supplied",
                ))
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
        // newDatabase: a write transaction on a file of no pages
        // initializes page 1, which its commit then writes.
        if op.p2 != 0
            && let PagerRef::Write(w) = env.db_mut(op.p1)
            && w.is_unwritten()
        {
            w.page_mut(1)?;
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
        if !self.s.ddl.auto_commit {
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
        self.s.ddl.request = Some(DdlRequest::Vacuum { i_db: op.p1, into });
        Ok(())
    }

    /// `case OP_ParseSchema` / `OP_DropTable` / `OP_DropIndex` /
    /// `OP_DropTrigger`: the catalog is re-read by the caller.
    pub(super) fn op_schema_changed(&mut self) {
        self.s.ddl.schema_changed = true;
        self.s.ddl.rename_schema = None;
    }

    /// `case OP_Function` of the ALTER TABLE functions of alter.c
    /// ([`crate::vm::rename`]), which read the connection's schema.
    pub(super) fn op_rename_func(&mut self, op: &VdbeOp, env: &super::exec::VdbeEnv) -> Result<()> {
        let P4::FuncCtx(def, n_arg) = &op.p4 else {
            // OP_Function always carries its FuncDef (P4_FUNCCTX).
            return Err(crate::vm::codegen::internal_error("ALTER function call"));
        };
        let schema = match &self.s.ddl.rename_schema {
            Some(s) => s.clone(),
            None => {
                let read =
                    |p: &super::exec::PagerRef| -> Result<alloc::rc::Rc<crate::schema::Schema>> {
                        Ok(alloc::rc::Rc::new(match p {
                            super::exec::PagerRef::Read(p) => crate::schema::Schema::read(*p)?,
                            super::exec::PagerRef::Write(w) => crate::schema::Schema::read(&**w)?,
                        }))
                    };
                // db->aDb: main, then TEMP and the attached databases.
                let mut schemas = alloc::vec![Some(read(&env.main)?)];
                for a in &env.aux {
                    schemas.push(match a {
                        Some(p) => Some(read(p)?),
                        None => None,
                    });
                }
                // SQLITE_TrustedSchema of db->flags when prepared.
                let trusted = u64::from(self.p.vtab_db_flags)
                    & crate::vm::codegen::pragma::db_flags::SQLITE_TrustedSchema
                    != 0;
                let s = alloc::rc::Rc::new(
                    crate::vm::rename::RenameDbs::new(schemas, self.p.vtab_db_names.clone())
                        .with_trusted_schema(trusted),
                );
                self.s.ddl.rename_schema = Some(s.clone());
                s
            }
        };
        let args: alloc::vec::Vec<crate::value::Value> = (0..n_arg.argc)
            .map(|i| self.a_mem[(op.p2 + i) as usize].to_value())
            .collect();
        let v = crate::vm::rename::call(&def.name, &args, &schema, self.s.ddl.rename_flags)?;
        self.a_mem[op.p3 as usize].set_value(&v);
        Ok(())
    }

    /// `case OP_SqlExec`: record the statement in P4 (with the
    /// `SQLITE_LIMIT`-style flags P1 / analysis limit P2) for the caller.
    pub(super) fn op_sql_exec(&mut self, op: &VdbeOp) -> Result<()> {
        let z = match &op.p4 {
            P4::Dynamic(z) => String::from_utf8_lossy(z).into_owned(),
            P4::Static(z) => String::from(*z),
            _ => return Err(Error::Error("vm: OP_SqlExec without P4".into())),
        };
        self.s.ddl.sql_exec.push((op.p1, op.p2, z));
        Ok(())
    }

    /// `case OP_JournalMode`: `r[P2]` = the journal mode of database P1
    /// after changing it to P3 (`PAGER_JOURNALMODE_QUERY`, -1: no
    /// change). The checks are vdbe.c's and `sqlite3PagerSetJournalMode`'s;
    /// the change itself is recorded in [`DdlExec::journal_changes`] for
    /// the caller.
    pub(super) fn op_journal_mode(&mut self, op: &VdbeOp) -> Result<()> {
        const NAMES: [&str; 6] = ["delete", "persist", "off", "truncate", "memory", "wal"];
        const OFF: usize = 2;
        const MEMORY: usize = 4;
        const WAL: usize = 5;
        let db = match self
            .s
            .ddl
            .journal_dbs
            .get(op.p1 as usize)
            .copied()
            .flatten()
        {
            Some(db) => db,
            None if op.p1 == 0 && op.p3 == -1 => JournalDb {
                mode: self.s.ddl.journal_mode,
                mem: false,
                wal_ok: false,
                can_change: false,
            },
            // The TEMP database the pragma named, which graphitesql has not
            // created yet: a new temporary file's pager (DELETE mode, no
            // WAL).
            None if op.p1 == 1 => JournalDb {
                mode: "delete",
                mem: false,
                wal_ok: false,
                can_change: true,
            },
            // The router describes no database in its read-only pragma path
            // (`DdlExec::journal_mode` is main's answer alone).
            None => {
                return Err(Error::Unsupported(
                    "vm: journal mode of a database the router did not describe",
                ));
            }
        };
        let e_old = NAMES.iter().position(|n| *n == db.mode).unwrap_or(0);
        let mut e_new = if op.p3 < 0 { e_old } else { op.p3 as usize };
        if !db.can_change {
            e_new = e_old;
        }
        // No WAL for an in-memory / temporary database or without
        // shared-memory support.
        if e_new == WAL && (db.mem || !db.wal_ok) {
            e_new = e_old;
        }
        let mut err = None;
        // Leaving WAL (sqlite3PagerCloseWal + sqlite3BtreeSetVersion) is the
        // caller's, with the change recorded below.
        if e_new != e_old && (e_old == WAL || e_new == WAL) && !self.s.ddl.auto_commit {
            err = Some(alloc::format!(
                "cannot change {} wal mode from within a transaction",
                if e_new == WAL { "into" } else { "out of" }
            ));
            e_new = e_old;
        }
        // sqlite3PagerSetJournalMode: an in-memory database only takes
        // MEMORY or OFF.
        if db.mem && e_new != MEMORY && e_new != OFF {
            e_new = e_old;
        }
        if e_new != e_old {
            self.s.ddl.journal_changes.push((op.p1, NAMES[e_new]));
        }
        self.a_mem[op.p2 as usize].set_str(NAMES[e_new].as_bytes());
        match err {
            Some(e) => Err(Error::Error(e)),
            None => Ok(()),
        }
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
