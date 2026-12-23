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
    /// What the authorizer's `SQLITE_IGNORE` answers at its last prepare
    /// made of the statement ([`IGN_READ`], [`IGN_WRITE`], …): a cached
    /// statement keeps its program until it is prepared again.
    ign: u8,
    /// The column reads of its last prepare answered `SQLITE_IGNORE`, by
    /// ordinal (bit `k`: the `k`-th `SQLITE_READ` call, in the order the
    /// compile resolves the references — result columns first, then the
    /// `WHERE` clause). Such a reference reads NULL.
    reads: u128,
}

/// What `SQLITE_IGNORE` answers made of a statement at its last prepare
/// ([`StmtSlot::ign_info`]).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IgnInfo {
    /// The [`IGN_READ`]… flags.
    pub flags: u8,
    /// The ignored column reads, by ordinal (see [`StmtSlot`]).
    pub reads: u128,
}

impl IgnInfo {
    /// What the authorizer's `answers` at a prepare make of the statement.
    pub fn of(answers: &[crate::vm::codegen::auth::AuthAnswer]) -> IgnInfo {
        IgnInfo {
            flags: ign_flags(answers),
            reads: ign_reads(answers),
        }
    }

    /// Whether the `k`-th column read of the statement reads NULL.
    pub fn read_ignored(&self, k: usize) -> bool {
        k < 128 && self.reads & (1u128 << k) != 0
    }

    /// Whether a column read from the `k`-th on reads NULL.
    pub fn read_ignored_from(&self, k: usize) -> bool {
        k < 128 && self.reads >> k != 0
    }
}

/// The ordinals of the `SQLITE_READ` calls of `answers` answered
/// `SQLITE_IGNORE` (see [`StmtSlot`]).
fn ign_reads(answers: &[crate::vm::codegen::auth::AuthAnswer]) -> u128 {
    use crate::vm::codegen::auth::{SQLITE_IGNORE, action};
    answers
        .iter()
        .filter(|a| a.0 == action::READ)
        .enumerate()
        .filter(|(k, a)| *k < 128 && a.4 == SQLITE_IGNORE)
        .fold(0, |m, (k, _)| m | (1u128 << k))
}

/// [`StmtSlot::ign_info`]: a column read was answered `SQLITE_IGNORE` (it
/// reads NULL, in the `WHERE` clause too).
pub(crate) const IGN_READ: u8 = 1;
/// The statement-level `SQLITE_INSERT` was answered `SQLITE_IGNORE`: the
/// statement does nothing. (An ignored `SQLITE_DELETE` still deletes, row
/// by row; an ignored `SQLITE_UPDATE` of a column leaves that column
/// alone.)
pub(crate) const IGN_WRITE: u8 = 2;
/// The `SQLITE_SELECT` was answered `SQLITE_IGNORE`: no rows.
pub(crate) const IGN_SELECT: u8 = 4;
/// Another statement-level action (`ALTER TABLE`, `PRAGMA`, …) was
/// answered `SQLITE_IGNORE`: the statement does nothing.
pub(crate) const IGN_OTHER: u8 = 8;

/// The [`IGN_READ`]… flags of a prepare the authorizer answered `answers`.
pub(crate) fn ign_flags(answers: &[crate::vm::codegen::auth::AuthAnswer]) -> u8 {
    use crate::vm::codegen::auth::{SQLITE_IGNORE, action};
    answers
        .iter()
        .filter(|a| a.4 == SQLITE_IGNORE)
        .fold(0, |f, a| {
            f | match a.0 {
                action::READ => IGN_READ,
                action::INSERT => IGN_WRITE,
                action::UPDATE | action::DELETE => 0,
                action::SELECT => IGN_SELECT,
                action::FUNCTION => 0,
                _ => IGN_OTHER,
            }
        })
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

    /// [`prepare`](Self::prepare) returning the authorizer's answers when
    /// the statement was prepared now (`None`: it was prepared already).
    pub fn prepare_answers(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        i_db: i32,
        sql: impl FnOnce() -> String,
    ) -> Result<Option<Vec<crate::vm::codegen::auth::AuthAnswer>>> {
        self.use_stmt(ctx, i_db, sql, 0, 0, true)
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
            .map(|_| ())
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
        self.use_stmt(ctx, i_db, sql, 0, 0, false).map(|_| ())
    }

    fn use_stmt(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        i_db: i32,
        sql: impl FnOnce() -> String,
        tracked: u32,
        small: u32,
        cookie: bool,
    ) -> Result<Option<Vec<crate::vm::codegen::auth::AuthAnswer>>> {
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
        let mut last = None;
        if n_prepare > 0 {
            let sql = sql();
            for _ in 0..n_prepare {
                match auth_prepare_answers(ctx, &sql, true) {
                    Ok(answers) => {
                        self.ign = ign_flags(&answers);
                        self.reads = ign_reads(&answers);
                        last = Some(answers);
                    }
                    Err(e) => {
                        *self = StmtSlot::default();
                        return Err(e);
                    }
                }
            }
        }
        // The statement compiled against the schema as it is now.
        self.stamp = Some(stamp(ctx));
        self.small = small & tracked;
        Ok(last)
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

    /// The flags and ignored column reads of the statement as last
    /// prepared.
    pub fn ign_info(&self) -> IgnInfo {
        IgnInfo {
            flags: self.ign,
            reads: self.reads,
        }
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
/// (`SQLITE_IGNORE` prepares a statement that reads NULL or does nothing:
/// the ports model it per operation, from the answers kept by the
/// statement's [`StmtSlot`], see [`StmtSlot::ign_info`] and
/// [`replay_ignores`].)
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

/// [`auth_prepare`] (`from_ddl`) / [`auth_prepare_exec`] returning the
/// authorizer's answers (none without an authorizer).
pub(crate) fn auth_prepare_answers(
    ctx: &mut VtabCtx<'_, '_>,
    sql: &str,
    from_ddl: bool,
) -> Result<Vec<crate::vm::codegen::auth::AuthAnswer>> {
    auth_compile_answers(ctx, |ctx, auth| compile(ctx, sql, auth, from_ddl))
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
    auth_compile_answers(ctx, compile).map(|_| ())
}

/// [`auth_compile`] returning the authorizer's answers.
pub(crate) fn auth_compile_answers(
    ctx: &mut VtabCtx<'_, '_>,
    compile: impl FnOnce(
        &VtabCtx<'_, '_>,
        crate::vm::codegen::auth::Authorizer,
    ) -> Result<crate::vm::vdbe::Vdbe>,
) -> Result<Vec<crate::vm::codegen::auth::AuthAnswer>> {
    use crate::vm::codegen::auth::{SQLITE_IGNORE, SQLITE_OK};
    let Some(host) = ctx.env.func_host else {
        return Ok(Vec::new());
    };
    let Some(cb) = host.vtab_auth_take() else {
        return Ok(Vec::new());
    };
    let auth = crate::vm::codegen::auth::Authorizer::new(cb);
    let r = compile(ctx, auth.clone());
    let answers = auth.answers();
    let denied = answers
        .iter()
        .any(|a| a.4 != SQLITE_OK && a.4 != SQLITE_IGNORE);
    if let Some(cb) = auth.into_inner() {
        host.vtab_auth_restore(cb);
    }
    match r {
        Err(e) if denied => Err(e),
        _ => Ok(answers),
    }
}

/// An authorizer answering `SQLITE_IGNORE` to the calls of `ignores` (by
/// action and arguments, the database aside) and `SQLITE_OK` to the others:
/// the compile of a module's internal statement as the authorizer's
/// answers at its prepare made it (a column read as NULL, a write that
/// does nothing).
pub(crate) fn replay_ignores(
    ignores: &[crate::vm::codegen::auth::AuthAnswer],
) -> crate::vm::codegen::auth::Authorizer {
    use crate::vm::codegen::auth::{SQLITE_IGNORE, SQLITE_OK};
    let ignores = ignores.to_vec();
    let same = |a: &Option<String>, b: Option<&str>| match (a.as_deref(), b) {
        (None, None) => true,
        (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
        _ => false,
    };
    crate::vm::codegen::auth::Authorizer::new(alloc::boxed::Box::new(
        move |code, a1, a2, _db, _ctx| {
            if ignores
                .iter()
                .any(|a| a.0 == code && same(&a.1, a1) && same(&a.2, a2))
            {
                SQLITE_IGNORE
            } else {
                SQLITE_OK
            }
        },
    ))
}

/// Whether the authorizer answered `SQLITE_IGNORE` to any of the calls
/// `answers` of a prepare.
pub(crate) fn any_ignored(answers: &[crate::vm::codegen::auth::AuthAnswer]) -> bool {
    answers
        .iter()
        .any(|a| a.4 == crate::vm::codegen::auth::SQLITE_IGNORE)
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
