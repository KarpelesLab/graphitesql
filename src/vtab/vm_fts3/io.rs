//! The shadow-table statements of the FTS3 port.
//!
//! fts3_write.c reaches its shadow tables through prepared statements
//! (`fts3SqlStmt`'s `azSql[]`, plus the content-table statements of
//! fts3.c). The port runs the very same statements: each is compiled by
//! the VM against the table's database (named `main` in the program, the
//! database the module method runs on) and executed there, so the b-tree
//! operations — and the bytes they leave behind — are the ones SQLite's
//! statements make. Programs are cached per table by schema cookie
//! (`Fts3Table.aStmt[]`).
//!
//! Errors of a nested statement reach the user as SQLite reports them
//! from a module method: by result code only (the module sets no
//! `zErrMsg`), see [`super::rc_err`].

use super::{err_rc, quote_id, rc_err};
use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::codegen::vtab::VtabCtx;
use crate::vm::vdbe::Vdbe;
use crate::vm::vdbe::exec::{PagerRef, StepResult, VdbeEnv, VdbeExec};
use crate::vm::vdbe::mem::Mem;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

// fts3_write.c `SQL_*` statement numbers.
pub(crate) const SQL_DELETE_CONTENT: usize = 0;
pub(crate) const SQL_IS_EMPTY: usize = 1;
pub(crate) const SQL_DELETE_ALL_CONTENT: usize = 2;
pub(crate) const SQL_DELETE_ALL_SEGMENTS: usize = 3;
pub(crate) const SQL_DELETE_ALL_SEGDIR: usize = 4;
pub(crate) const SQL_DELETE_ALL_DOCSIZE: usize = 5;
pub(crate) const SQL_DELETE_ALL_STAT: usize = 6;
pub(crate) const SQL_SELECT_CONTENT_BY_ROWID: usize = 7;
pub(crate) const SQL_NEXT_SEGMENT_INDEX: usize = 8;
pub(crate) const SQL_INSERT_SEGMENTS: usize = 9;
pub(crate) const SQL_NEXT_SEGMENTS_ID: usize = 10;
pub(crate) const SQL_INSERT_SEGDIR: usize = 11;
pub(crate) const SQL_SELECT_LEVEL: usize = 12;
pub(crate) const SQL_SELECT_LEVEL_RANGE: usize = 13;
pub(crate) const SQL_SELECT_SEGDIR_MAX_LEVEL: usize = 15;
pub(crate) const SQL_DELETE_SEGDIR_LEVEL: usize = 16;
pub(crate) const SQL_DELETE_SEGMENTS_RANGE: usize = 17;
pub(crate) const SQL_CONTENT_INSERT: usize = 18;
pub(crate) const SQL_DELETE_DOCSIZE: usize = 19;
pub(crate) const SQL_REPLACE_DOCSIZE: usize = 20;
pub(crate) const SQL_SELECT_DOCSIZE: usize = 21;
pub(crate) const SQL_SELECT_STAT: usize = 22;
pub(crate) const SQL_REPLACE_STAT: usize = 23;
pub(crate) const SQL_DELETE_SEGDIR_RANGE: usize = 26;
pub(crate) const SQL_SELECT_ALL_LANGID: usize = 27;
pub(crate) const SQL_FIND_MERGE_LEVEL: usize = 28;
pub(crate) const SQL_MAX_LEAF_NODE_ESTIMATE: usize = 29;
pub(crate) const SQL_DELETE_SEGDIR_ENTRY: usize = 30;
pub(crate) const SQL_SHIFT_SEGDIR_ENTRY: usize = 31;
pub(crate) const SQL_SELECT_SEGDIR: usize = 32;
pub(crate) const SQL_CHOMP_SEGDIR: usize = 33;
pub(crate) const SQL_SEGMENT_IS_APPENDABLE: usize = 34;
pub(crate) const SQL_SELECT_INDEXES: usize = 35;
pub(crate) const SQL_SELECT_MXLEVEL: usize = 36;
pub(crate) const SQL_SELECT_LEVEL_RANGE2: usize = 37;
pub(crate) const SQL_UPDATE_LEVEL_IDX: usize = 38;
pub(crate) const SQL_UPDATE_LEVEL: usize = 39;

/// `azSql[]` of `fts3SqlStmt`, with `%Q.'%q_xxx'` written as the shadow
/// table's (double-quoted) name — the program runs on the table's
/// database — and `%s` the read / write expression lists.
pub(crate) fn sql_text(
    e: usize,
    z_name: &str,
    read_exprlist: &str,
    write_exprlist: &str,
) -> String {
    let t = |s: &str| quote_id(&format!("{z_name}_{s}"));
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

/// The compiled statements of one table, by schema cookie.
#[derive(Debug, Default)]
pub(crate) struct StmtCache {
    entries: Vec<(u32, u32, String, Rc<Vdbe>)>,
}

impl StmtCache {
    /// Forget every program.
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

/// The outcome of a nested statement: its rows and `nChange`.
#[derive(Debug, Default)]
pub(crate) struct Ran {
    pub rows: Vec<Vec<Value>>,
    pub n_change: i64,
}

/// Compile `sql` against the catalog of database `i_db` of the call's
/// connection (cached by cookie).
fn compile(ctx: &VtabCtx<'_, '_>, i_db: i32, cache: &mut StmtCache, sql: &str) -> Result<Rc<Vdbe>> {
    let Some(src) = ctx.src(i_db) else {
        return Err(rc_err(super::SQLITE_ERROR));
    };
    let cookie = src.header().schema_cookie;
    // sqlite3Fts3PrepareStmt: SQLITE_PREPARE_FROM_DDL, so the programs
    // depend on PRAGMA trusted_schema.
    let trusted = ctx.db_flags & crate::vm::codegen::vtab::SQLITE_TRUSTED_SCHEMA;
    if let Some((_, _, _, p)) = cache
        .entries
        .iter()
        .find(|(c, t, s, _)| *c == cookie && *t == trusted && s == sql)
    {
        return Ok(Rc::clone(p));
    }
    let prog = Rc::new(
        crate::vm::codegen::vtab::sqlite3_vtab_nested_prepare_from_ddl(src, sql, ctx.db_flags)?,
    );
    cache.entries.retain(|(c, _, _, _)| *c == cookie);
    cache
        .entries
        .push((cookie, trusted, String::from(sql), Rc::clone(&prog)));
    Ok(prog)
}

/// Run the nested statement `sql` with parameters `vars` on database
/// `i_db`: at most `limit` result rows.
pub(crate) fn run(
    ctx: &mut VtabCtx<'_, '_>,
    i_db: i32,
    cache: &mut StmtCache,
    sql: &str,
    vars: &[Value],
    limit: Option<usize>,
) -> Result<Ran> {
    let prog = compile(ctx, i_db, cache, sql).map_err(nested_err)?;
    run_prog(ctx, i_db, &prog, vars, limit).map_err(nested_err)
}

/// [`run`] of a statement whose prepare the authorizer answered with the
/// `SQLITE_IGNORE`s `ignores`: compiled as they made it (not cached).
pub(crate) fn run_ignoring(
    ctx: &mut VtabCtx<'_, '_>,
    i_db: i32,
    sql: &str,
    vars: &[Value],
    limit: Option<usize>,
    ignores: &[crate::vm::codegen::auth::AuthAnswer],
) -> Result<Ran> {
    let Some(src) = ctx.src(i_db) else {
        return Err(rc_err(super::SQLITE_ERROR));
    };
    let prog = crate::vm::codegen::vtab::sqlite3_vtab_nested_prepare_auth(
        src,
        sql,
        ctx.db_flags,
        Some(crate::vtab::vm_internal::replay_ignores(ignores)),
    )
    .map_err(nested_err)?;
    run_prog(ctx, i_db, &prog, vars, limit).map_err(nested_err)
}

/// A nested statement's error as the module method returns it.
fn nested_err(e: Error) -> Error {
    match e {
        Error::Unsupported(_) => e,
        e => rc_err(err_rc(&e)),
    }
}

/// Run the nested DDL statement `sql` (`CREATE TABLE`, `DROP TABLE`,
/// `ALTER TABLE … RENAME`) on database `i_db`: compiled by the VM with the
/// DDL context of that database's catalog, as `sqlite3_exec` compiles it.
pub(crate) fn run_ddl(ctx: &mut VtabCtx<'_, '_>, i_db: i32, sql: &str) -> Result<Ran> {
    let prog = {
        let Some(src) = ctx.src(i_db) else {
            return Err(rc_err(super::SQLITE_ERROR));
        };
        let schema = crate::schema::Schema::read(src)?;
        let cookie = src.header().schema_cookie;
        let vs = crate::vm::schema::VmSchema::of(&schema, cookie)?;
        let stmt = crate::sql::parse_one(sql).map_err(nested_err)?;
        let text = sql.trim().trim_end_matches(';').trim_end();
        let ddl = crate::vm::codegen::ddl::DdlParse {
            z_sql: Some(String::from(text)),
            objects: schema.objects().to_vec(),
            auto_vacuum: src.header().largest_root_page != 0,
            ..crate::vm::codegen::ddl::DdlParse::default()
        };
        let pctx = crate::vm::codegen::PrepareCtx {
            db_flags: crate::vm::codegen::resolve::SQLITE_DqsDML
                | crate::vm::codegen::resolve::SQLITE_DqsDDL,
            ddl,
            ..crate::vm::codegen::PrepareCtx::default()
        };
        crate::vm::codegen::sqlite3_prepare_ctx(&stmt, vs, pctx).map_err(nested_err)?
    };
    run_prog(ctx, i_db, &prog, &[], None).map_err(nested_err)
}

/// Run `prog` on database `i_db` (`sqlite3_step` until done or `limit`
/// rows, then `sqlite3_reset`).
pub(crate) fn run_prog(
    ctx: &mut VtabCtx<'_, '_>,
    i_db: i32,
    prog: &Vdbe,
    vars: &[Value],
    limit: Option<usize>,
) -> Result<Ran> {
    // A statement that writes, on a database read here: the write fails
    // (a read-only database), or the SELECT moves to the write path.
    if !prog.read_only && matches!(ctx.env.db(i_db), PagerRef::Read(_)) {
        ctx.writer(i_db)?;
    }
    let env = &mut *ctx.env;
    let last = env.last_insert_rowid;
    let host = env.func_host;
    let main = match env.db_mut(i_db) {
        PagerRef::Read(p) => PagerRef::Read(*p),
        PagerRef::Write(w) => PagerRef::Write(w),
    };
    let mut sub = VdbeEnv {
        main,
        vars,
        last_insert_rowid: last,
        func_host: host,
        row_changes: None,
        aux: Vec::new(),
    };
    let mut exec = VdbeExec::new(prog);
    let mut rows = Vec::new();
    loop {
        if limit.is_some_and(|n| rows.len() >= n) {
            break;
        }
        match exec.step(&mut sub)? {
            StepResult::Row => rows.push(exec.result_row().iter().map(Mem::to_value).collect()),
            StepResult::Done => break,
        }
    }
    Ok(Ran {
        rows,
        n_change: exec.n_change,
    })
}

/// The first column of the first row, if any.
pub(crate) fn first(r: &Ran) -> Option<&Value> {
    r.rows.first().and_then(|row| row.first())
}

/// `sqlite3_column_int64` of a value.
pub(crate) fn v_int(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Integer(i)) => *i,
        Some(Value::Null) | None => 0,
        Some(v) => {
            let mut m = Mem::null();
            m.set_value(v);
            m.int_value()
        }
    }
}

/// `sqlite3_column_blob` of a value (`None` for NULL).
pub(crate) fn v_blob(v: Option<&Value>) -> Option<Vec<u8>> {
    match v {
        Some(Value::Blob(b)) => Some(b.clone()),
        Some(Value::Text(t)) => Some(t.as_bytes().to_vec()),
        Some(Value::Integer(i)) => Some(format!("{i}").into_bytes()),
        Some(Value::Real(_)) => {
            let mut m = Mem::null();
            m.set_value(v.unwrap());
            m.stringify(false);
            Some(m.z.clone())
        }
        _ => None,
    }
}
