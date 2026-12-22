//! The internal statements of the virtual-table modules, for the
//! authorizer.
//!
//! In SQLite, FTS3/FTS4 and FTS5 reach their shadow tables through SQL
//! statements they prepare with `sqlite3_prepare_v3`, most of them once
//! and cached on the table object until it is disconnected. Preparing a
//! statement consults the connection's authorizer, so the module's
//! statements show up in the authorizer's calls: each the first time it is
//! prepared, and again whenever it is re-prepared because it expired — the
//! schema of its database changed (`SQLITE_SCHEMA` → `sqlite3Reprepare`) or
//! the authorizer was set (`sqlite3_set_authorizer` expires every
//! statement).
//!
//! The ports run those statements directly on the b-trees. To make the same
//! authorizer calls, each cached statement of the C module is a
//! [`StmtSlot`] of the port, marked prepared at the point the C code
//! prepares it; [`auth_prepare`] then compiles the statement's text — the
//! very text the C code prepares — with the authorizer consulted, against
//! the current schema of the module call's connection, and drops the
//! program.

// Some helpers serve FTS5 only.
#![cfg_attr(not(feature = "fts5"), allow(dead_code))]

use crate::error::Result;
use crate::vm::codegen::vtab::VtabCtx;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// One cached internal statement of a module's table object (a
/// `sqlite3_stmt *` member): unprepared, or the statement-expiry epoch and
/// the schema cookie of its database it was prepared at, plus which of its
/// parameters are bound to an integer 0 or 1 (see
/// [`prepare_bound`](Self::prepare_bound)).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StmtSlot {
    stamp: Option<(u64, u32)>,
    small: u32,
}

impl StmtSlot {
    /// Use the statement on database `i_db`: prepare it (consulting the
    /// authorizer, see [`auth_prepare`]) unless it is prepared and has not
    /// expired since. `sql` builds its text.
    ///
    /// A prepare the authorizer denies fails (the statement stays
    /// unprepared, as the C module's `sqlite3_stmt *` stays NULL): see
    /// [`auth_prepare`].
    pub fn prepare(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        i_db: i32,
        sql: impl FnOnce() -> String,
    ) -> Result<()> {
        self.prepare_bound(ctx, i_db, sql, 0, 0)
    }

    /// [`prepare`](Self::prepare) for a statement whose plan depends on
    /// whether parameters `tracked` (bit `i`: parameter `i + 1`) are bound
    /// to an integer 0 or 1: the planner's `whereLoopOutputAdjust` marks
    /// such a `col = ?` (`sqlite3VdbeReprepareOnBind` with `bSmallint`), and
    /// binding a value that moves between "0 or 1" and anything else
    /// (`NULL` included, the value before the first bind) expires the
    /// statement, which `sqlite3_step` then prepares again. `small` has the
    /// bits of the values about to be bound that are 0 or 1.
    pub fn prepare_bound(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        i_db: i32,
        sql: impl FnOnce() -> String,
        tracked: u32,
        small: u32,
    ) -> Result<()> {
        self.use_stmt(ctx, i_db, sql, tracked, small, true)
    }

    /// [`prepare`](Self::prepare) for a statement whose program does not
    /// check the schema cookie (the `OP_Transaction` of a header-value
    /// `PRAGMA` such as `data_version` has no P5): a schema change does not
    /// expire it, only `sqlite3_set_authorizer` (and the like) does.
    pub fn prepare_no_cookie(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        i_db: i32,
        sql: impl FnOnce() -> String,
    ) -> Result<()> {
        self.use_stmt(ctx, i_db, sql, 0, 0, false)
    }

    fn use_stmt(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        i_db: i32,
        sql: impl FnOnce() -> String,
        tracked: u32,
        small: u32,
        cookie: bool,
    ) -> Result<()> {
        let stamp = |ctx: &VtabCtx<'_, '_>| {
            let (e, c) = stamp(ctx, i_db);
            (e, if cookie { c } else { 0 })
        };
        let now = stamp(ctx);
        let changed = |was: u32| (was ^ small) & tracked != 0;
        let n_prepare = match self.stamp {
            // sqlite3_prepare, then a re-prepare if the first binding
            // expired it.
            None => 1 + usize::from(changed(0)),
            Some(s) => usize::from(s != now || changed(self.small)),
        };
        if n_prepare > 0 {
            let sql = sql();
            for _ in 0..n_prepare {
                if let Err(e) = auth_prepare(ctx, i_db, &sql) {
                    *self = StmtSlot::default();
                    return Err(e);
                }
            }
        }
        // The statement compiled against the schema as it is now.
        self.stamp = Some(stamp(ctx));
        self.small = small & tracked;
        Ok(())
    }

    /// `sqlite3_finalize`: the next use prepares it again.
    #[allow(dead_code)]
    pub fn finalize(&mut self) {
        *self = StmtSlot::default();
    }

    /// Whether the statement is prepared (expired or not).
    pub fn is_prepared(&self) -> bool {
        self.stamp.is_some()
    }
}

/// The expiry epoch of the connection and the schema cookie of `i_db`.
fn stamp(ctx: &VtabCtx<'_, '_>, i_db: i32) -> (u64, u32) {
    let epoch = ctx.env.func_host.map_or(0, |h| h.vtab_stmt_epoch());
    let cookie = ctx.src(i_db).map_or(0, |s| s.header().schema_cookie);
    (epoch, cookie)
}

/// `sqlite3_prepare_v3` of the internal statement `sql` of a module whose
/// table is in database `i_db`, for its authorizer calls: when the
/// connection has an authorizer, `sql` is compiled with it consulted (the
/// program is dropped).
///
/// An `SQLITE_DENY` (or a malfunctioning authorizer) fails the prepare
/// with its error (`not authorized`, `access to tbl.col is prohibited`),
/// which fails the module's operation as in SQLite; any other compile
/// error is the port's concern, not the authorizer's, and is ignored.
/// (`SQLITE_IGNORE` prepares a statement that reads NULL or does nothing,
/// which the ports, running on the b-trees, do not model.)
pub(crate) fn auth_prepare(ctx: &mut VtabCtx<'_, '_>, i_db: i32, sql: &str) -> Result<()> {
    auth_prepare_opts(ctx, i_db, sql, true)
}

/// [`auth_prepare`] of a statement prepared without
/// `SQLITE_PREPARE_FROM_DDL` (`sqlite3_exec` of DDL, the statements FTS5
/// prepares on its own table).
pub(crate) fn auth_prepare_exec(ctx: &mut VtabCtx<'_, '_>, i_db: i32, sql: &str) -> Result<()> {
    auth_prepare_opts(ctx, i_db, sql, false)
}

fn auth_prepare_opts(
    ctx: &mut VtabCtx<'_, '_>,
    i_db: i32,
    sql: &str,
    from_ddl: bool,
) -> Result<()> {
    let _ = i_db;
    auth_compile(ctx, |ctx, auth| compile(ctx, sql, auth, from_ddl))
}

/// Compile with the connection's authorizer lent to `compile` (when it has
/// one): `Err` when the authorizer denied a call and the compile failed.
pub(crate) fn auth_compile(
    ctx: &mut VtabCtx<'_, '_>,
    compile: impl FnOnce(
        &VtabCtx<'_, '_>,
        crate::vm::codegen::auth::Authorizer,
    ) -> Result<crate::vm::vdbe::Vdbe>,
) -> Result<()> {
    use crate::vm::codegen::auth::{SQLITE_IGNORE, SQLITE_OK};
    let Some(host) = ctx.env.func_host else {
        return Ok(());
    };
    let Some(cb) = host.vtab_auth_take() else {
        return Ok(());
    };
    let auth = crate::vm::codegen::auth::Authorizer::new(cb);
    let r = compile(ctx, auth.clone());
    let denied = auth
        .answers()
        .iter()
        .any(|a| a.4 != SQLITE_OK && a.4 != SQLITE_IGNORE);
    if let Some(cb) = auth.into_inner() {
        host.vtab_auth_restore(cb);
    }
    match r {
        Err(e) if denied => Err(e),
        _ => Ok(()),
    }
}

/// Compile `sql` against the schemas of the module call's databases.
fn compile(
    ctx: &VtabCtx<'_, '_>,
    sql: &str,
    auth: crate::vm::codegen::auth::Authorizer,
    from_ddl: bool,
) -> Result<crate::vm::vdbe::Vdbe> {
    use crate::schema::Schema;
    use crate::vm::codegen::{PrepareCtx, VmDb, ddl::DdlParse, resolve, vtab};
    use crate::vm::schema::VmSchema;
    let Some(src) = ctx.src(0) else {
        return Err(crate::error::Error::Error(String::from("no main database")));
    };
    let main = Schema::read(src)?;
    let schema = VmSchema::of(&main, src.header().schema_cookie)?;
    // TEMP and the attached databases, by `iDb`.
    let mut a_db = Vec::new();
    let mut aux_objects = Vec::new();
    for (i, name) in ctx.db_names.iter().enumerate().skip(1) {
        let i_db = i as i32;
        let (s, objects) = match ctx.src(i_db) {
            Some(src) => {
                let s = Schema::read(src)?;
                let objects = s.objects().to_vec();
                (
                    VmSchema::of_db(&s, src.header().schema_cookie, i_db)?,
                    objects,
                )
            }
            None => (VmSchema::empty(i_db), Vec::new()),
        };
        a_db.push(VmDb {
            z_db_s_name: name.clone(),
            schema: s,
            readonly: false,
        });
        aux_objects.push(objects);
    }
    let stmt = crate::sql::parse_one(sql)?;
    let ddl = !matches!(
        stmt,
        crate::sql::ast::Statement::Select(_)
            | crate::sql::ast::Statement::Insert(_)
            | crate::sql::ast::Statement::Update(_)
            | crate::sql::ast::Statement::Delete(_)
    );
    let pctx = PrepareCtx {
        db_flags: resolve::SQLITE_DqsDML
            | resolve::SQLITE_DqsDDL
            | (ctx.db_flags & vtab::SQLITE_TRUSTED_SCHEMA),
        from_ddl,
        auth: Some(auth),
        ddl: if ddl {
            DdlParse {
                z_sql: Some(String::from(sql)),
                objects: main.objects().to_vec(),
                temp_open: ctx.src(1).is_some(),
                aux_objects,
                ..DdlParse::default()
            }
        } else {
            DdlParse::default()
        },
        a_db,
        ..PrepareCtx::default()
    };
    crate::vm::codegen::sqlite3_prepare_ctx(&stmt, Rc::clone(&schema), pctx)
}
