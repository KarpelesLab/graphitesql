//! The statements FTS3/FTS4 prepares, for the authorizer (see
//! [`crate::vtab::vm_internal`]).
//!
//! fts3.c / fts3_write.c reach the shadow tables through statements
//! prepared with `sqlite3_prepare_v3`: those of `fts3SqlStmt` are cached in
//! `Fts3Table.aStmt[]` until the table is disconnected, the content-row
//! lookup in `pSeekStmt` (lent to the cursor that uses it), the rest are
//! prepared each time they are run (`sqlite3_exec` of the DDL, the
//! full-scan `SELECT`, `PRAGMA page_size`, …). The port runs equivalent
//! statements (see [`super::io`]); here each C statement is a
//! [`StmtSlot`] marked prepared where the C code prepares it, so the
//! authorizer sees the very texts the C module prepares, at the same
//! points.

use super::table::Fts3Tab;
use crate::error::Result;
use crate::value::Value;
use crate::vm::codegen::vtab::VtabCtx;
use crate::vtab::vm_internal::StmtSlot;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// The parameters of `aStmt[e]` whose binding steers the query plan, so
/// that a new binding expires the statement and its next step prepares it
/// again (`sqlite3VdbeReprepareOnBind`, observed on SQLite 3.55 for each
/// statement): `(index, smallint)` — a `smallint` parameter only when its
/// value moves to or from an integer 0 or 1 (an equality whose truth
/// estimate uses the value), any other when its value changes (`LIMIT ?`).
fn bind_sensitive(e: usize) -> &'static [(usize, bool)] {
    match e {
        // SQL_NEXT_SEGMENT_INDEX, SQL_SELECT_LEVEL, SQL_SELECT_INDEXES
        8 | 12 | 35 => &[(0, true)],
        // SQL_MAX_LEAF_NODE_ESTIMATE: `level = ?` … `LIMIT ?`.
        29 => &[(0, true), (1, false)],
        _ => &[],
    }
}

/// An integer 0 or 1.
fn is01(v: &Option<Value>) -> bool {
    matches!(v, Some(Value::Integer(0 | 1)))
}

/// The statements of an `Fts3Table` (`aStmt[]`, `pSeekStmt`) and the
/// column list of its `zReadExprlist` as the C code writes it.
#[derive(Debug, Default)]
pub(crate) struct Fts3AuthStmts {
    /// `aStmt[]`, by `SQL_*` number.
    stmts: Vec<StmtSlot>,
    /// The values last bound to the parameters of `aStmt[]` that steer
    /// the query plan (see [`bind_sensitive`]).
    binds: Vec<Vec<Option<Value>>>,
    /// `pSeekStmt`.
    pub seek: StmtSlot,
    /// `zReadExprlist` up to its ` FROM` (`docid,(x.'c0a'),…`).
    pub read_cols: String,
    /// The columns were read from the `content=` table
    /// (`fts3ContentColumns`, at xCreate / xConnect).
    pub content_cols: bool,
    /// The statements xConnect prepares (`fts3ContentColumns`,
    /// `fts3DatabasePageSize`) were prepared when a statement being
    /// compiled reached the table (`VtabModule::connect_prepare`).
    pub connect_prepared: bool,
    /// The authorizer answered `SQLITE_IGNORE` to fts3DatabasePageSize's
    /// `PRAGMA page_size`: C reads a page size of 0 and fails to allocate
    /// the first segment's leaf (`SQLITE_NOMEM`). (The port keeps the real
    /// page size otherwise.)
    pub pgsz_ignored: bool,
    /// The `SQLITE_IGNORE` answers of the last prepare of `aStmt[e]`, by
    /// `e`: the statement reads NULL for an ignored column, or does
    /// nothing for an ignored write, until it is prepared again.
    pub stmt_ign: Vec<Vec<AuthAnswer>>,
    /// The same, of `pSeekStmt`.
    pub seek_ign: Vec<AuthAnswer>,
    /// The same, of the last statement prepared to be run once.
    pub once_ign: Vec<AuthAnswer>,
}

type AuthAnswer = crate::vm::codegen::auth::AuthAnswer;

/// The `SQLITE_IGNORE` answers among `answers`.
fn ignores(answers: Vec<AuthAnswer>) -> Vec<AuthAnswer> {
    answers
        .into_iter()
        .filter(|a| a.4 == crate::vm::codegen::auth::SQLITE_IGNORE)
        .collect()
}

/// `%q`: `z` with its single quotes doubled.
pub(crate) fn q(z: &str) -> String {
    z.replace('\'', "''")
}

/// `%Q`: `z` single-quoted.
pub(crate) fn qq(z: &str) -> String {
    format!("'{}'", q(z))
}

/// `fts3QuoteId`: `z` double-quoted.
fn quote_id(z: &str) -> String {
    format!("\"{}\"", z.replace('"', "\"\""))
}

/// The columns of `fts3ReadExprList` (`zFunc`: the `uncompress=`
/// function), up to the ` FROM`.
pub(crate) fn read_cols(p: &Fts3Tab, z_func: Option<&str>) -> String {
    let mut z = String::new();
    match &p.z_content_tbl {
        None => {
            let f = z_func.map(quote_id).unwrap_or_default();
            z.push_str("docid");
            for (i, c) in p.az_column.iter().enumerate() {
                z.push_str(&format!(",{f}(x.'c{i}{}')", q(c)));
            }
            if p.z_languageid.is_some() {
                z.push_str(", x.'langid'");
            }
        }
        Some(_) => {
            z.push_str("rowid");
            for c in &p.az_column {
                z.push_str(&format!(", x.'{}'", q(c)));
            }
            if let Some(l) = &p.z_languageid {
                z.push_str(&format!(", x.{}", qq(l)));
            }
        }
    }
    z
}

impl Fts3Tab {
    /// `zDb`: the name of the table's database.
    pub(crate) fn auth_db(&self, ctx: &VtabCtx<'_, '_>) -> String {
        match ctx.db_names.get(self.i_db as usize) {
            Some(n) if !n.is_empty() => n.clone(),
            _ if self.i_db == 1 => String::from("temp"),
            _ if self.i_db == 0 => String::from("main"),
            _ => self.z_db.clone(),
        }
    }

    /// `zReadExprlist` as fts3ReadExprList writes it.
    pub(crate) fn auth_read_exprlist(&self, ctx: &VtabCtx<'_, '_>) -> String {
        let tbl = match &self.z_content_tbl {
            Some(c) => q(c),
            None => format!("{}_content", q(&self.z_name)),
        };
        format!(
            "{} FROM '{}'.'{tbl}' AS x",
            self.auth.read_cols,
            q(&self.auth_db(ctx))
        )
    }

    /// `fts3SqlStmt(p, e, …)`: statement `e` of `aStmt[]` is used
    /// (prepared, for the authorizer, unless prepared and current).
    ///
    /// A denied prepare fails it with `SQLITE_AUTH`: fts3 reports the code
    /// alone, whose message is `authorization denied`.
    pub(crate) fn auth_stmt(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        e: usize,
        vars: &[Value],
    ) -> Result<()> {
        if self.auth.stmts.len() <= e {
            self.auth.stmts.resize(40, StmtSlot::default());
            self.auth.binds.resize(40, Vec::new());
            self.auth.stmt_ign.resize(40, Vec::new());
        }
        let db = self.auth_db(ctx);
        let sql = sql_text(
            e,
            &db,
            &self.z_name,
            &self.auth_read_exprlist(ctx),
            &self.z_write_exprlist,
        );
        let i_db = self.i_db;
        // A statement prepared afresh has no bindings; one prepared again
        // after it expired keeps them (sqlite3Reprepare).
        if !self.auth.stmts[e].is_prepared() {
            self.auth.binds[e].clear();
        }
        if let Some(answers) = self.auth.stmts[e]
            .prepare_answers(ctx, i_db, || sql.clone())
            .map_err(auth_denied)?
        {
            self.auth.stmt_ign[e] = ignores(answers);
        }
        let sens = bind_sensitive(e);
        if sens.is_empty() {
            return Ok(());
        }
        let old = &mut self.auth.binds[e];
        old.resize(vars.len().max(old.len()), None);
        let mut expired = false;
        for &(i, smallint) in sens {
            let new = vars.get(i).cloned();
            let was = &old[i];
            if (smallint && is01(was) != is01(&new)) || (!smallint && *was != new) {
                expired = true;
            }
            old[i] = new;
        }
        if expired {
            let answers = crate::vtab::vm_internal::auth_prepare_answers(ctx, &sql, true)
                .map_err(auth_denied)?;
            self.auth.stmt_ign[e] = ignores(answers);
        }
        Ok(())
    }

    /// `fts3ContentColumns`'s `SELECT * FROM %Q.%Q` (xCreate / xConnect
    /// of a `content=` table declared without columns).
    pub(crate) fn auth_content_cols(&self, ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        if let (true, Some(c)) = (self.auth.content_cols, &self.z_content_tbl) {
            let sql = format!("SELECT * FROM {}.{}", qq(&self.auth_db(ctx)), qq(c));
            auth_exec(ctx, &sql)?;
        }
        Ok(())
    }

    /// A statement prepared to be run once (`sqlite3Fts3PrepareStmt`).
    /// Its `SQLITE_IGNORE` answers are kept for the run that follows
    /// ([`Fts3AuthStmts::once_ign`]).
    pub(crate) fn auth_once(&mut self, ctx: &mut VtabCtx<'_, '_>, sql: &str) -> Result<()> {
        let answers =
            crate::vtab::vm_internal::auth_prepare_answers(ctx, sql, true).map_err(auth_denied)?;
        self.auth.once_ign = ignores(answers);
        Ok(())
    }

    /// A statement run by `sqlite3_exec` (or a plain `sqlite3_prepare`).
    /// (fts3DbExec keeps the code of a failure alone.)
    pub(crate) fn auth_exec(&self, ctx: &mut VtabCtx<'_, '_>, sql: &str) -> Result<()> {
        auth_exec(ctx, sql).map_err(auth_denied)
    }

    /// [`auth_exec`](Self::auth_exec): whether the authorizer answered
    /// `SQLITE_IGNORE` to the statement-level action (the statement does
    /// nothing).
    pub(crate) fn auth_exec_ignored(&self, ctx: &mut VtabCtx<'_, '_>, sql: &str) -> Result<bool> {
        let answers = crate::vtab::vm_internal::auth_compile_answers(ctx, |ctx, auth| {
            compile_exec(ctx, sql, auth)
        })
        .map_err(auth_denied)?;
        Ok(crate::vtab::vm_internal::ign_flags(&answers)
            & (crate::vtab::vm_internal::IGN_WRITE | crate::vtab::vm_internal::IGN_OTHER)
            != 0)
    }

    /// `fts3CursorSeekStmt`: the cursor holding `held` (its statement, if
    /// it has one) needs the content-row lookup: take `pSeekStmt`, or
    /// prepare a new statement when it is lent out.
    pub(crate) fn auth_seek_take(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        held: &mut Option<StmtSlot>,
    ) -> Result<()> {
        let mut s = match held.take() {
            Some(s) => s,
            None => core::mem::take(&mut self.auth.seek),
        };
        let sql = format!("SELECT {} WHERE rowid = ?", self.auth_read_exprlist(ctx));
        let r = s
            .prepare_answers(ctx, self.i_db, || sql)
            .map_err(auth_denied);
        *held = Some(s);
        if let Ok(Some(answers)) = &r {
            self.auth.seek_ign = ignores(answers.clone());
        }
        r.map(|_| ())
    }

    /// `fts3CursorFinalizeStmt`: the cursor's lookup statement goes back
    /// to `pSeekStmt` when that is empty, else is finalized.
    pub(crate) fn auth_seek_release(&mut self, held: &mut Option<StmtSlot>) {
        if let Some(s) = held.take()
            && !self.auth.seek.is_prepared()
        {
            self.auth.seek = s;
        }
    }
}

/// A statement fts3 failed to prepare: its result code, which fts3 returns
/// without a message of its own (`SQLITE_AUTH`, or `SQLITE_ERROR` for a
/// function the authorizer refused).
pub(crate) fn auth_denied(e: crate::error::Error) -> crate::error::Error {
    let refused_function = matches!(
        &e,
        crate::error::Error::Error(m) | crate::error::Error::ErrorAt(m, _)
            if m.starts_with("not authorized to use function")
    );
    crate::error::Error::Error(String::from(if refused_function {
        "SQL logic error"
    } else {
        "authorization denied"
    }))
}

/// `azSql[e]` of `fts3SqlStmt`, as the C code formats it.
fn sql_text(e: usize, db: &str, name: &str, read_exprlist: &str, write_exprlist: &str) -> String {
    let t = |s: &str| format!("{}.'{}_{s}'", qq(db), q(name));
    match e {
        0 => format!("DELETE FROM {} WHERE rowid = ?", t("content")),
        1 => format!(
            "SELECT NOT EXISTS(SELECT docid FROM {} WHERE rowid!=?)",
            t("content")
        ),
        2 => format!("DELETE FROM {}", t("content")),
        3 => format!("DELETE FROM {}", t("segments")),
        4 => format!("DELETE FROM {}", t("segdir")),
        5 => format!("DELETE FROM {}", t("docsize")),
        6 => format!("DELETE FROM {}", t("stat")),
        7 => format!("SELECT {read_exprlist} WHERE rowid=?"),
        8 => format!(
            "SELECT (SELECT max(idx) FROM {} WHERE level = ?) + 1",
            t("segdir")
        ),
        9 => format!(
            "REPLACE INTO {}(blockid, block) VALUES(?, ?)",
            t("segments")
        ),
        10 => format!(
            "SELECT coalesce((SELECT max(blockid) FROM {}) + 1, 1)",
            t("segments")
        ),
        11 => format!("REPLACE INTO {} VALUES(?,?,?,?,?,?)", t("segdir")),
        12 => format!(
            "SELECT idx, start_block, leaves_end_block, end_block, root FROM {} \
             WHERE level = ? ORDER BY idx ASC",
            t("segdir")
        ),
        13 => format!(
            "SELECT idx, start_block, leaves_end_block, end_block, root FROM {} \
             WHERE level BETWEEN ? AND ?ORDER BY level DESC, idx ASC",
            t("segdir")
        ),
        14 => format!("SELECT count(*) FROM {} WHERE level = ?", t("segdir")),
        15 => format!(
            "SELECT max(level) FROM {} WHERE level BETWEEN ? AND ?",
            t("segdir")
        ),
        16 => format!("DELETE FROM {} WHERE level = ?", t("segdir")),
        17 => format!(
            "DELETE FROM {} WHERE blockid BETWEEN ? AND ?",
            t("segments")
        ),
        18 => format!("INSERT INTO {} VALUES({write_exprlist})", t("content")),
        19 => format!("DELETE FROM {} WHERE docid = ?", t("docsize")),
        20 => format!("REPLACE INTO {} VALUES(?,?)", t("docsize")),
        21 => format!("SELECT size FROM {} WHERE docid=?", t("docsize")),
        22 => format!("SELECT value FROM {} WHERE id=?", t("stat")),
        23 => format!("REPLACE INTO {} VALUES(?,?)", t("stat")),
        26 => format!("DELETE FROM {} WHERE level BETWEEN ? AND ?", t("segdir")),
        27 => format!(
            "SELECT ? UNION SELECT level / (1024 * ?) FROM {}",
            t("segdir")
        ),
        28 => format!(
            "SELECT level, count(*) AS cnt FROM {}   GROUP BY level HAVING cnt>=?  \
             ORDER BY (level % 1024) ASC, 2 DESC LIMIT 1",
            t("segdir")
        ),
        29 => format!(
            "SELECT 2 * total(1 + leaves_end_block - start_block)   FROM \
             (SELECT * FROM {}         WHERE level = ? ORDER BY idx ASC LIMIT ?  )",
            t("segdir")
        ),
        30 => format!("DELETE FROM {} WHERE level = ? AND idx = ?", t("segdir")),
        31 => format!("UPDATE {} SET idx = ? WHERE level=? AND idx=?", t("segdir")),
        32 => format!(
            "SELECT idx, start_block, leaves_end_block, end_block, root FROM {} \
             WHERE level = ? AND idx = ?",
            t("segdir")
        ),
        33 => format!(
            "UPDATE {} SET start_block = ?, root = ?WHERE level = ? AND idx = ?",
            t("segdir")
        ),
        34 => format!(
            "SELECT 1 FROM {} WHERE blockid=? AND block IS NULL",
            t("segments")
        ),
        35 => format!(
            "SELECT idx FROM {} WHERE level=? ORDER BY 1 ASC",
            t("segdir")
        ),
        36 => format!("SELECT max( level % 1024 ) FROM {}", t("segdir")),
        37 => format!(
            "SELECT level, idx, end_block FROM {} WHERE level BETWEEN ? AND ? \
             ORDER BY level DESC, idx ASC",
            t("segdir")
        ),
        38 => format!(
            "UPDATE OR FAIL {} SET level=-1,idx=? WHERE level=? AND idx=?",
            t("segdir")
        ),
        39 => format!("UPDATE OR FAIL {} SET level=? WHERE level=-1", t("segdir")),
        _ => String::new(),
    }
}

/// `sqlite3_exec` (or a plain `sqlite3_prepare`) of `sql` by the module of
/// a table in database `i_db`, for its authorizer calls: like
/// [`auth_prepare`], but without `SQLITE_PREPARE_FROM_DDL` (the DDL
/// fts3DbExec runs, `ALTER TABLE … RENAME` included, uses the internal
/// functions a statement from the schema may not).
pub(crate) fn auth_exec(ctx: &mut VtabCtx<'_, '_>, sql: &str) -> Result<()> {
    crate::vtab::vm_internal::auth_compile(ctx, |ctx, auth| compile_exec(ctx, sql, auth))
}

/// Compile `sql` against the schemas of the module call's databases, as
/// `sqlite3_exec` does.
fn compile_exec(
    ctx: &VtabCtx<'_, '_>,
    sql: &str,
    auth: crate::vm::codegen::auth::Authorizer,
) -> crate::error::Result<crate::vm::vdbe::Vdbe> {
    use crate::schema::Schema;
    use crate::vm::codegen::{PrepareCtx, VmDb, ddl::DdlParse, resolve};
    use crate::vm::schema::VmSchema;
    let Some(src) = ctx.src(0) else {
        return Err(crate::error::Error::Error(String::from("no main database")));
    };
    let main = Schema::read(src)?;
    let schema = VmSchema::of(&main, src.header().schema_cookie)?;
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
    let text = sql.trim().trim_end_matches(';').trim_end();
    let pctx = PrepareCtx {
        db_flags: resolve::SQLITE_DqsDML | resolve::SQLITE_DqsDDL,
        auth: Some(auth),
        ddl: DdlParse {
            z_sql: Some(String::from(text)),
            objects: main.objects().to_vec(),
            temp_open: ctx.src(1).is_some(),
            auto_vacuum: src.header().largest_root_page != 0,
            aux_objects,
            ..DdlParse::default()
        },
        a_db,
        ..PrepareCtx::default()
    };
    crate::vm::codegen::sqlite3_prepare_ctx(&stmt, alloc::rc::Rc::clone(&schema), pctx)
}
