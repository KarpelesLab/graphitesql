//! Schema-changing statements (build.c): `CREATE TABLE` / `VIEW` / `INDEX`
//! / `TRIGGER`, `DROP …`, and the dispatcher for every statement kind that
//! is not a query or DML (transactions, `VACUUM`, …).
//!
//! The programs are SQLite's: `sqlite3StartTable` reserves the
//! `sqlite_schema` row and creates the b-tree, `sqlite3EndTable` fills the
//! row in through a nested `UPDATE` ([`sqlite3_nested_parse`]), bumps the
//! schema cookie (`sqlite3ChangeCookie`) and ends with `OP_ParseSchema`.
//! The schema-changing opcodes run in `vdbe::exec_ddl`; the connection
//! reloads its catalog once the program halts (the effect of
//! `OP_ParseSchema` / `OP_DropTable`).
//!
//! build.c validates a definition while it compiles it, and so does this
//! port; a shape it does not reproduce returns [`Error::Unsupported`].

use super::Parse;
use super::auth::{action, auth_check};
use super::txn::{self, SAVEPOINT_BEGIN, SAVEPOINT_RELEASE, SAVEPOINT_ROLLBACK};
use super::vacuum;
use crate::error::{Error, Result};
use crate::schema::{ObjectType, SchemaObject};
use crate::sql::ast::{self, ColumnConstraint, Statement};
use crate::sql::token::Token;
use crate::vm::opcodes::*;
use crate::vm::schema::{
    Index, OE_ABORT, SQLITE_AFF_BLOB, SQLITE_AFF_FLEXNUM, SQLITE_AFF_INTEGER, SQLITE_AFF_NUMERIC,
    SQLITE_AFF_REAL, SQLITE_AFF_TEXT, Table, VmSchema, sqlite3_key_info_of_index,
};
use crate::vm::vdbe::P4;
use crate::vm::vdbe::{OPFLAG_BULKCSR, OPFLAG_P2ISREG, OPFLAG_USESEEKRESULT};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// `BTREE_INTKEY`: `OP_CreateBtree` flag for a table b-tree.
pub const BTREE_INTKEY: i32 = 1;
/// `BTREE_BLOBKEY`: `OP_CreateBtree` flag for an index b-tree.
pub const BTREE_BLOBKEY: i32 = 2;
/// `BTREE_SCHEMA_VERSION`.
pub const BTREE_SCHEMA_VERSION: i32 = 1;
/// `BTREE_FILE_FORMAT`.
pub const BTREE_FILE_FORMAT: i32 = 2;
/// `BTREE_TEXT_ENCODING`.
pub const BTREE_TEXT_ENCODING: i32 = 5;
/// `SQLITE_MAX_FILE_FORMAT`.
const SQLITE_MAX_FILE_FORMAT: i32 = 4;
/// `SCHEMA_ROOT`.
const SCHEMA_ROOT: i32 = 1;
/// `PAGER_JOURNALMODE_QUERY`.
const PAGER_JOURNALMODE_QUERY: i32 = -1;

/// The DDL compilers' share of `Parse` and of the connection (`db`).
#[derive(Debug, Clone)]
pub struct DdlParse {
    /// The text of the statement being compiled (from its first token, no
    /// trailing `;`): `CREATE` statements store a slice of it in
    /// `sqlite_schema.sql` (`sNameToken` … `sLastToken`).
    pub z_sql: Option<String>,
    /// The byte offset of [`z_sql`](Self::z_sql) in the text handed to
    /// prepare (past a leading `EXPLAIN [QUERY PLAN]`): the error offsets
    /// taken from `z_sql` are shifted by it.
    pub z_sql_ofs: usize,
    /// `sqlite3BtreeIsReadonly(db->aDb[0].pBt)`.
    pub main_readonly: bool,
    /// `db->nDb` (main + temp, no attached databases).
    pub n_db: i32,
    /// `db->flags & SQLITE_LegacyFileFmt`.
    pub legacy_file_fmt: bool,
    /// The main database is in auto-vacuum mode (`OP_Destroy` may move a
    /// root page; `destroyRootPage`'s nested `UPDATE` then fixes
    /// `sqlite_schema`).
    pub auto_vacuum: bool,
    /// `u1.cr.regRowid`: the `sqlite_schema` rowid of the table under
    /// construction.
    pub reg_rowid: i32,
    /// `u1.cr.regRoot`: its root page.
    pub reg_root: i32,
    /// `u1.cr.addrCrTab`: the `OP_CreateBtree` of the table.
    pub addr_cr_tab: i32,
    /// Every object of the main schema (`tblHash`, `idxHash`, `trigHash`),
    /// including those the VM's own schema does not model.
    pub objects: Vec<SchemaObject>,
    /// `PRAGMA`: the connection's answer for a pragma whose program returns
    /// a value `sqlite3Pragma` reads from `db` at compile time (see
    /// `pragma::pragma_reads_connection`), one entry per result row.
    pub pragma_rows: Option<Vec<Vec<crate::value::Value>>>,
    /// `db->nAnalysisLimit` (`PRAGMA analysis_limit`), for `ANALYZE`.
    pub analysis_limit: i32,
    /// The catalog objects of the other databases, by `i_db - 1` (TEMP,
    /// then the attached ones), like [`objects`](Self::objects).
    pub aux_objects: Vec<Vec<SchemaObject>>,
    /// Whether the TEMP database is open (`db->aDb[1].pBt != 0`).
    pub temp_open: bool,
    /// `PRAGMA`: the connection state `sqlite3Pragma` reads (`None`: the
    /// defaults of a new connection).
    pub pragma_conn: Option<super::pragma::PragmaConn>,
    /// The iteration order of each database's `tblHash` (by `iDb`), as
    /// the connection's history left it (`None`: a fresh load's).
    pub tbl_hash_order: Vec<Option<Vec<String>>>,
    /// `db->aLimit[SQLITE_LIMIT_COLUMN]` (added at the end).
    pub column_limit: i32,
    /// `db->aLimit[SQLITE_LIMIT_TRIGGER_STEPS]` (added at the end).
    pub trigger_steps_limit: i32,
    /// Compiling for `EXPLAIN QUERY PLAN` (`pParse->explain == 2`; added at
    /// the end).
    pub eqp: bool,
    /// Compiling for `EXPLAIN` (nothing runs; added at the end).
    pub explain: bool,
    /// Set when the compile opened the TEMP database although nothing runs
    /// (output): `sqlite3OpenTempDatabase` skips the open under `EXPLAIN`,
    /// but a nested statement (`sqlite3NestedParse` zeroes
    /// `pParse->explain`) that names TEMP opens it at once.
    pub temp_opened: Rc<core::cell::Cell<bool>>,
}

impl Default for DdlParse {
    fn default() -> DdlParse {
        DdlParse {
            z_sql: None,
            z_sql_ofs: 0,
            main_readonly: false,
            n_db: 2,
            legacy_file_fmt: false,
            auto_vacuum: false,
            reg_rowid: 0,
            reg_root: 0,
            addr_cr_tab: 0,
            objects: Vec::new(),
            pragma_rows: None,
            analysis_limit: 0,
            aux_objects: Vec::new(),
            temp_open: false,
            pragma_conn: None,
            tbl_hash_order: Vec::new(),
            column_limit: 2000,
            trigger_steps_limit: 1_000_000,
            eqp: false,
            explain: false,
            temp_opened: Rc::default(),
        }
    }
}

/// Compile a statement that is neither a query nor DML (the remaining
/// actions of parse.y).
pub fn sqlite3_prepare_ddl(p: &mut Parse, stmt: &Statement) -> Result<()> {
    // The DDL compilers read the catalog and connection facts of the DDL
    // context, which the connection always fills in.
    if p.ddl.z_sql.is_none() {
        return Err(super::internal_error("DDL without its context"));
    }
    if p.ddl.eqp {
        p.explain = 2;
        p.explain_top = 2;
    }
    match stmt {
        Statement::Begin(ty) => txn::sqlite3_begin_transaction(p, *ty)?,
        Statement::Commit => txn::sqlite3_end_transaction(p, false)?,
        Statement::Rollback => txn::sqlite3_end_transaction(p, true)?,
        Statement::Savepoint(n) => txn::sqlite3_savepoint(p, SAVEPOINT_BEGIN, n)?,
        Statement::Release(n) => txn::sqlite3_savepoint(p, SAVEPOINT_RELEASE, n)?,
        Statement::RollbackTo(n) => txn::sqlite3_savepoint(p, SAVEPOINT_ROLLBACK, n)?,
        Statement::Vacuum { schema, into } => {
            vacuum::sqlite3_vacuum(p, schema.as_deref(), into.as_deref())?
        }
        Statement::CreateTable(ct) => sqlite3_create_table(p, ct)?,
        Statement::CreateIndex(ci) => sqlite3_create_index(p, ci)?,
        Statement::CreateView(cv) => sqlite3_create_view(p, cv)?,
        Statement::CreateTrigger(ct) => sqlite3_create_trigger(p, ct)?,
        Statement::CreateVirtualTable(cvt) => super::vtab::sqlite3_create_virtual_table(p, cvt)?,
        Statement::Pragma(pr) => super::pragma::sqlite3_pragma(p, pr)?,
        Statement::Alter(a) => super::alter::sqlite3_alter(p, a)?,
        Statement::Attach {
            file,
            name,
            name_expr,
            key,
        } => super::attach::sqlite3_attach(p, file, name, name_expr.as_ref(), key.as_ref())?,
        Statement::Detach(name) => super::attach::sqlite3_detach(p, name)?,
        Statement::DetachExpr(e) => super::attach::sqlite3_detach_expr(p, e)?,
        Statement::Analyze(name) => super::analyze::sqlite3_analyze(p, name.as_deref())?,
        Statement::Reindex { schema, name } => {
            sqlite3_reindex(p, schema.as_deref(), name.as_deref())?
        }
        Statement::Drop(d) => match d.kind {
            ast::DropKind::Table => sqlite3_drop_table(p, d, false)?,
            ast::DropKind::View => sqlite3_drop_table(p, d, true)?,
            ast::DropKind::Index => sqlite3_drop_index(p, d)?,
            ast::DropKind::Trigger => sqlite3_drop_trigger(p, d)?,
        },
        // Queries and DML are compiled by the caller; EXPLAIN is stripped
        // before compiling.
        Statement::Select(_)
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Explain { .. } => {
            return Err(super::internal_error(
                "statement kind routed to the DDL compiler",
            ));
        }
    }
    Ok(())
}

/// The statement text the `CREATE` compilers slice from.
pub(super) fn z_sql(p: &Parse) -> Result<&str> {
    p.ddl
        .z_sql
        .as_deref()
        .ok_or_else(|| super::internal_error("DDL without its statement text"))
}

/// The error of resolving a PRIMARY KEY / UNIQUE term of a CREATE TABLE
/// (whose list starts at byte `start` of [`z_sql`]), with its offset in the
/// prepared text: the expression's, or a parameter's (the first in the
/// list: graphitesql's parse tree keeps no position for one).
///
/// `temp`: the table is TEMP's, whose calls carry their position (no
/// NC_FromDDL).
fn pk_term_error(p: &Parse, e: Error, start: usize, temp: bool) -> Error {
    match super::resolve::error_with_offset(p, e) {
        // (As for a CREATE INDEX term: no position.)
        Error::ErrorAt(m, _) if m.starts_with("non-deterministic") && !temp => {
            Error::ErrorAt(m, usize::MAX)
        }
        Error::ErrorAt(m, o) if o != usize::MAX => {
            Error::ErrorAt(m, z_sql_at(p, qualifier_start(p, o)))
        }
        Error::Error(m) if m.starts_with("parameters prohibited") => {
            let at = z_sql(p).ok().and_then(|z| {
                crate::sql::token::tokenize(z).ok()?.iter().find_map(|t| {
                    (t.start >= start && matches!(t.token, Token::Param(_))).then_some(t.start)
                })
            });
            match at {
                Some(o) => Error::ErrorAt(m, z_sql_at(p, o)),
                None => Error::Error(m),
            }
        }
        e => e,
    }
}

/// The offset of the error at `o` in [`z_sql`]: a `tbl.col` reference is
/// recorded at its column name, and SQLite's TK_DOT node starts at its
/// qualifier.
fn qualifier_start(p: &Parse, o: usize) -> usize {
    if let Ok(z) = z_sql(p)
        && let Ok(toks) = crate::sql::token::tokenize(z)
        && let Some(mut i) = toks.iter().position(|t| t.start == o)
    {
        while i >= 2 && toks[i - 1].token == Token::Dot {
            i -= 2;
        }
        return toks[i].start;
    }
    o
}

/// An error offset into [`z_sql`] as an offset into the prepared text
/// (`usize::MAX`, no offset, stays as is).
pub(super) fn z_sql_at(p: &Parse, ofs: usize) -> usize {
    if ofs == usize::MAX {
        ofs
    } else {
        ofs + p.ddl.z_sql_ofs
    }
}

/// `sNameToken` … `sLastToken`: the text from the object name that follows
/// keyword `kw` (skipping `IF NOT EXISTS` and a `schema.` qualifier) to the
/// end of the statement's last token.
pub(super) fn name_to_end(z: &str, kw: &str) -> Result<String> {
    // The statement parsed: its keyword and name are there.
    let bad = || super::internal_error("cannot locate the object name");
    let toks = crate::sql::token::tokenize(z).map_err(|_| bad())?;
    let word = |i: usize, w: &str| {
        toks.get(i)
            .is_some_and(|t| z[t.start..t.end].eq_ignore_ascii_case(w))
    };
    let mut i = (0..toks.len()).find(|&i| word(i, kw)).ok_or_else(bad)? + 1;
    if word(i, "if") && word(i + 1, "not") && word(i + 2, "exists") {
        i += 3;
    }
    if toks.get(i + 1).is_some_and(|t| t.token == Token::Dot) {
        i += 2;
    }
    let start = toks.get(i).ok_or_else(bad)?.start;
    // `z` is a single statement: a trigger body's `;` are part of it.
    let end = toks
        .iter()
        .rev()
        .find(|t| t.token != Token::Semicolon)
        .ok_or_else(bad)?
        .end;
    Ok(String::from(&z[start..end]))
}

/// `%Q`: an SQL string literal (or `NULL`).
pub(super) fn quote_q(z: Option<&str>) -> String {
    match z {
        Some(z) => format!("'{}'", z.replace('\'', "''")),
        None => String::from("NULL"),
    }
}

/// `db->aDb[i_db]`'s catalog objects (`tblHash`, `idxHash`, `trigHash`).
pub(super) fn db_objects(p: &Parse, i_db: i32) -> &[SchemaObject] {
    if i_db <= 0 {
        return &p.ddl.objects;
    }
    p.ddl
        .aux_objects
        .get(i_db as usize - 1)
        .map_or(&[], |v| &v[..])
}

/// `sqlite3FindTable(db, z, zDb)` on the catalog of database `i_db`: a
/// table or view named `z`.
pub(super) fn find_table_obj_in<'a>(p: &'a Parse, i_db: i32, z: &str) -> Option<&'a SchemaObject> {
    db_objects(p, i_db).iter().find(|o| {
        matches!(o.obj_type, ObjectType::Table | ObjectType::View) && o.name.eq_ignore_ascii_case(z)
    })
}

/// `sqlite3FindIndex` in database `i_db`.
pub(super) fn find_index_obj_in<'a>(p: &'a Parse, i_db: i32, z: &str) -> Option<&'a SchemaObject> {
    db_objects(p, i_db)
        .iter()
        .find(|o| o.obj_type == ObjectType::Index && o.name.eq_ignore_ascii_case(z))
}

/// `sqlite3FindIndex(db, z, zDb)`: the database (`zDb`, else TEMP, main,
/// then the attached ones) holding an index named `z`, and the index.
fn locate_index_obj<'a>(
    p: &'a Parse,
    z_db: Option<&str>,
    z: &str,
) -> Option<(i32, &'a SchemaObject)> {
    p.db_search_order(z_db)
        .into_iter()
        .find_map(|i| find_index_obj_in(p, i, z).map(|o| (i, o)))
}

/// `trigHash` lookup in database `i_db`.
fn find_trigger_obj_in<'a>(p: &'a Parse, i_db: i32, z: &str) -> Option<&'a SchemaObject> {
    db_objects(p, i_db)
        .iter()
        .find(|o| o.obj_type == ObjectType::Trigger && o.name.eq_ignore_ascii_case(z))
}

/// `SCHEMA_TABLE(iDb)`.
pub(super) fn schema_table_name(i_db: i32) -> &'static str {
    if i_db == 1 {
        "sqlite_temp_master"
    } else {
        "sqlite_master"
    }
}

/// `%w`: an identifier for a double-quoted context.
pub(super) fn quote_w(z: &str) -> String {
    z.replace('"', "\"\"")
}

/// `"%w"` of the name of database `i_db` (the `%Q.` prefix of the nested
/// statements).
pub(super) fn db_prefix(p: &Parse, i_db: i32) -> String {
    format!("\"{}\"", quote_w(p.db_name(i_db)))
}

/// `sqlite3TwoPartName`: the database a `schema.` qualifier names (main
/// without one): `unknown database %T`, at the qualifier (the first token
/// of the statement followed by a `.`).
pub(super) fn two_part_name(p: &Parse, schema: Option<&str>) -> Result<i32> {
    match schema {
        None => Ok(0),
        Some(z) => p.find_db_name(z).ok_or_else(|| {
            let at = p.ddl.z_sql.as_deref().and_then(|sql| {
                let toks = crate::sql::token::tokenize(sql).ok()?;
                let i = toks.windows(2).position(|w| w[1].token == Token::Dot)?;
                Some((
                    String::from(&sql[toks[i].start..toks[i].end]),
                    toks[i].start,
                ))
            });
            match at {
                Some((raw, ofs)) => {
                    Error::ErrorAt(format!("unknown database {raw}"), z_sql_at(p, ofs))
                }
                None => Error::Error(format!("unknown database {z}")),
            }
        }),
    }
}

/// `sqlite3TwoPartName`'s `unknown database %T` for the name `z` written as
/// token `i` of the statement (`VACUUM nm`, `REINDEX nm.x`, `ANALYZE nm.x`,
/// `PRAGMA nm.x`): the token as written, and its offset.
pub(super) fn unknown_database(p: &mut Parse, z: &str, i: usize) -> Error {
    let at = p.ddl.z_sql.as_deref().and_then(|sql| {
        let toks = crate::sql::token::tokenize(sql).ok()?;
        let t = toks.get(i)?;
        let raw = &sql[t.start..t.end];
        crate::vtab::vm_dbstat::sqlite3_dequote(raw)
            .eq_ignore_ascii_case(z)
            .then(|| (String::from(raw), t.start))
    });
    match at {
        Some((raw, ofs)) => {
            let msg = format!("unknown database {raw}");
            p.error_msg(msg.clone());
            Error::ErrorAt(msg, z_sql_at(p, ofs))
        }
        None => {
            let msg = format!("unknown database {z}");
            p.error_msg(msg.clone());
            Error::Error(msg)
        }
    }
}

/// Whether the statement was written `CREATE TEMP …` / `CREATE TEMPORARY
/// …` (`isTemp`; the parse tree folds the keyword into a `temp`
/// qualifier).
fn temp_keyword(p: &Parse) -> bool {
    if p.nested != 0 {
        return false;
    }
    let Ok(z) = z_sql(p) else { return false };
    let Ok(toks) = crate::sql::token::tokenize(z) else {
        return false;
    };
    toks.get(1).is_some_and(|t| {
        let w = &z[t.start..t.end];
        w.eq_ignore_ascii_case("temp") || w.eq_ignore_ascii_case("temporary")
    })
}

/// `sqlite3CheckObjectName`: a user object may not use the `sqlite_`
/// prefix.
pub(super) fn check_object_name(z: &str) -> Result<()> {
    if z.len() >= 7 && z.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return Err(Error::Error(format!(
            "object name reserved for internal use: {z}"
        )));
    }
    Ok(())
}

/// ALTER TABLE area: inside a nested parse, `temp.sqlite_master` /
/// `sqlite_temp_schema` / `sqlite_temp_master` name the TEMP schema table
/// (`sqlite3FindTable`'s schema-table aliases), which the nested parse
/// adds to the catalog as `sqlite_temp_master` (TEMP database 1).
pub(super) fn nested_temp_schema_name(p: &Parse, schema: Option<&str>, name: &str) -> bool {
    let is = |z: &str, names: &[&str]| names.iter().any(|n| z.eq_ignore_ascii_case(n));
    p.nested > 0
        && match schema {
            Some(s) if s.eq_ignore_ascii_case("temp") => is(
                name,
                &[
                    "sqlite_master",
                    "sqlite_schema",
                    "sqlite_temp_master",
                    "sqlite_temp_schema",
                ],
            ),
            None => is(name, &["sqlite_temp_master", "sqlite_temp_schema"]),
            _ => false,
        }
}

/// `sqlite3ForceNotReadOnly`.
pub(super) fn sqlite3_force_not_read_only(p: &mut Parse) {
    let i_reg = p.alloc_mem();
    p.v.add_op3(OP_JournalMode, 0, i_reg, PAGER_JOURNALMODE_QUERY);
}

/// `sqlite3OpenSchemaTable`.
fn sqlite3_open_schema_table(p: &mut Parse, i_db: i32) {
    super::build::sqlite3_table_lock(p, i_db, SCHEMA_ROOT as u32, true, schema_table_name(i_db));
    p.v.add_op4_int(OP_OpenWrite, 0, SCHEMA_ROOT, i_db, 5);
    if p.n_tab == 0 {
        p.n_tab = 1;
    }
}

/// `sqlite3ChangeCookie`.
pub fn sqlite3_change_cookie(p: &mut Parse, i_db: i32) {
    let cookie = 1u32.wrapping_add(p.db_schema(i_db).schema_cookie) as i32;
    p.v.add_op3(OP_SetCookie, i_db, BTREE_SCHEMA_VERSION, cookie);
}

/// The `OP_ParseSchema` that follows the write of `z_stmt` (the `sql` of
/// object `z_name`) re-parses it, and text that does not parse is a corrupt
/// schema (`corruptSchema`: "malformed database schema (NAME) - near …"),
/// failing the statement as it runs. That happens to a name the grammar
/// reads differently once the text is cut at it: `CREATE VIEW IF NOT EXISTS
/// IF AS …` stores `CREATE VIEW IF AS …`. Checked here, as the program is
/// coded (no `EXPLAIN` runs it).
pub(super) fn stored_sql_parses(p: &Parse, z_name: &str, z_stmt: &str) -> Result<()> {
    if p.nested != 0 || p.ddl.explain || p.ddl.eqp {
        return Ok(());
    }
    match crate::sql::parse_one(z_stmt) {
        // A too-big hex literal the statement never codes (a view's
        // SELECT, a trigger's WHEN clause): SQLite raises it only once the
        // object is used, but graphitesql cannot store a schema text that
        // does not parse back. Reported as the statement's own error.
        Err(Error::ParseAt(m, _)) if m.starts_with("hex literal too big") => {
            match z_sql(p)
                .ok()
                .and_then(crate::sql::parser::hex_literal_error_at)
            {
                Some((m, o)) => Err(Error::ParseAt(m, z_sql_at(p, o))),
                None => Err(Error::Parse(m)),
            }
        }
        Err(Error::Parse(m) | Error::ParseAt(m, _)) => Err(Error::Corrupt(format!(
            "malformed database schema ({z_name}) - {m}"
        ))),
        _ => Ok(()),
    }
}

/// `sqlite3VdbeAddParseSchemaOp`.
pub fn sqlite3_vdbe_add_parse_schema_op(p: &mut Parse, i_db: i32, z_where: String, p5: u16) {
    p.v.add_op4(
        OP_ParseSchema,
        i_db,
        0,
        0,
        P4::Dynamic(z_where.into_bytes()),
    );
    p.v.change_p5(p5);
    p.may_abort();
}

/// The schema table of database `i_db` as `sqlite3InitOne` builds it:
/// `sqlite_master` (root page 1), named `sqlite_temp_master` in TEMP.
pub fn schema_table_of(i_db: i32) -> Result<Table> {
    let mut t = schema_table()?;
    if i_db == 1 {
        t.name = String::from("sqlite_temp_master");
    }
    t.i_db = i_db;
    Ok(t)
}

/// `sqlite_schema` as a table (`sqlite3InitOne` parses this definition).
fn schema_table() -> Result<Table> {
    const DEF: &str =
        "CREATE TABLE sqlite_master(type text,name text,tbl_name text,rootpage int,sql text)";
    match crate::sql::parse_one(DEF)? {
        // A constant definition: always a table.
        Statement::CreateTable(ct) => crate::vm::schema::start_table(&ct, SCHEMA_ROOT as u32)
            .ok_or_else(|| super::internal_error("schema table")),
        _ => Err(super::internal_error("schema table")),
    }
}

/// `sqlite3NestedParse`: compile `sql` (with `#N` register references) into
/// the program under construction. No `OP_Init` / `OP_Halt` / prologue are
/// added: those belong to the outermost statement.
pub fn sqlite3_nested_parse(p: &mut Parse, sql: &str) -> Result<()> {
    if p.z_err_msg.is_some() {
        return Ok(());
    }
    let stmt = crate::sql::parser::parse_nested(sql)?;
    // PARSE_TAIL: the variable list; the schema gains `sqlite_master`
    // (nested parses may write it).
    let save_vars = core::mem::take(&mut p.vars);
    p.vars.a_db = save_vars.a_db.clone();
    p.vars.like_case = save_vars.like_case;
    p.vars.colls = save_vars.colls.clone();
    let save_schema = Rc::clone(&p.schema);
    let mut tables = save_schema.tables.clone();
    tables.push(Rc::new(schema_table()?));
    // ALTER TABLE area: the TEMP schema table, `temp.sqlite_master`.
    let mut temp_master = schema_table()?;
    temp_master.name = String::from("sqlite_temp_master");
    temp_master.i_db = 1;
    tables.push(Rc::new(temp_master));
    p.schema = Rc::new(VmSchema {
        tables,
        schema_cookie: save_schema.schema_cookie,
        unported: save_schema.unported.clone(),
        has_stat: save_schema.has_stat,
        stat1_loaded: save_schema.stat1_loaded,
        triggers: save_schema.triggers.clone(),
        fk_unmodelled_parents: save_schema.fk_unmodelled_parents.clone(),
        i_db: save_schema.i_db,
        cross_triggers: save_schema.cross_triggers.clone(),
        views: save_schema.views.clone(),
        vtabs: save_schema.vtabs.clone(),
        enc: save_schema.enc,
        generation: save_schema.generation,
        vtab_unconnected: save_schema.vtab_unconnected.clone(),
        corrupt: save_schema.corrupt.clone(),
        corrupt_objects: save_schema.corrupt_objects.clone(),
        corrupt_accepted: save_schema.corrupt_accepted.clone(),
    });
    // sNameToken / sLastToken: the nested statement's own text.
    let save_sql = p.ddl.z_sql.replace(String::from(sql));
    let save_sql_ofs = core::mem::take(&mut p.ddl.z_sql_ofs);
    // PARSE_TAIL is zeroed: a nested statement has no plan lines.
    let save_explain = core::mem::take(&mut p.explain);
    let save_explain_top = core::mem::take(&mut p.explain_top);
    p.nested += 1;
    let r = match &stmt {
        Statement::Insert(i) => super::insert::sqlite3_insert(p, i),
        Statement::Update(u) => super::update::sqlite3_update(p, u),
        Statement::Delete(d) => super::delete::sqlite3_delete_from(p, d),
        Statement::CreateTable(ct) => sqlite3_create_table(p, ct),
        Statement::Select(s) => {
            // ALTER TABLE's renameTestSchema: `pParse->colNamesSet = 1`, so
            // the nested SELECT names no result columns (`SRT_Output`).
            let unset = p.v.a_col_name.is_empty();
            if unset {
                p.v.a_col_name.push(String::new());
            }
            let r = super::select::sqlite3_select_stmt(p, s);
            if unset {
                p.v.a_col_name.clear();
            }
            r
        }
        // sqlite3NestedParse runs this port's own fixed statements.
        _ => Err(super::internal_error("nested statement kind")),
    };
    p.nested -= 1;
    p.explain = save_explain;
    p.explain_top = save_explain_top;
    p.ddl.z_sql = save_sql;
    p.ddl.z_sql_ofs = save_sql_ofs;
    p.schema = save_schema;
    p.vars = save_vars;
    r
}

/// Whether the unknown table option `opt` is the statement's last token:
/// its parser action then runs on the same lookahead as `sqlite3EndTable`,
/// whose error (if any) replaces "unknown table option".
fn table_option_is_last(z: &str, opt: &str) -> bool {
    let Ok(toks) = crate::sql::token::tokenize(z) else {
        return true;
    };
    toks.iter()
        .rev()
        .find(|t| t.token != Token::Semicolon)
        .is_some_and(|t| z[t.start..t.end].eq_ignore_ascii_case(opt))
}

/// The `%T` table token of the `n`-th (0-based) `REFERENCES` clause of
/// `z`: its text as written, and its offset.
pub(crate) fn references_token(z: &str, n: usize) -> Option<(String, usize)> {
    let toks = crate::sql::token::tokenize(z).ok()?;
    let i = toks
        .iter()
        .enumerate()
        .filter(|(_, t)| matches!(&t.token, Token::Word(w) if w.eq_ignore_ascii_case("references")))
        .nth(n)?
        .0;
    let t = toks.get(i + 1)?;
    Some((String::from(&z[t.start..t.end]), t.start))
}

/// The offset of a name-resolution error in a schema expression parsed
/// from the statement being compiled (its nodes carry `EP_FromDDL`, so
/// none was recorded): the errors SQLite locates at a token (`no such
/// column`, the `NotValid` family) are left for the router to locate in
/// the statement text; the function errors carry no position.
pub(super) fn located_error_offset(p: &Parse) -> super::resolve::ErrOffset {
    const LOCATED: &[&str] = &[
        "no such column: ",
        "ambiguous column name: ",
        "parameters prohibited in ",
        "subqueries prohibited in ",
        "the \".\" operator prohibited in ",
    ];
    match p.z_err_msg.as_deref() {
        Some(m) if LOCATED.iter().any(|l| m.starts_with(l)) => super::resolve::ErrOffset::Unknown,
        _ => super::resolve::ErrOffset::None,
    }
}

/// The part of `e` that resolving it once an error is recorded still
/// visits (`None`: nothing). `resolveExprStep` stops the walk at the first
/// node that reaches its end (`pParse->nErr ? WRC_Abort`): only a node that
/// acts before that does anything — a name is looked up (the walk goes on),
/// a subquery or a parameter raises its error (the walk stops after it),
/// and a call (`->` / `->>` are calls) runs its checks, then walks its
/// arguments until one stops it (made NULL from there), and lets the walk
/// go on (`WRC_Prune`).
pub(crate) fn after_error_part(e: &ast::Expr) -> Option<ast::Expr> {
    /// `(the part visited, whether the walk stops there)`.
    fn walk(e: &ast::Expr) -> (Option<ast::Expr>, bool) {
        let mut e = e;
        while let ast::Expr::Paren(x) = e {
            e = x;
        }
        // An `x ISNULL` / `x NOTNULL` the parser folded is an integer: its
        // step stops the walk.
        if crate::sql::parser::is_folded_int(e).is_some() {
            return (None, true);
        }
        match e {
            ast::Expr::Column { .. } => (Some(e.clone()), false),
            // `x LIKE y` / `x GLOB y` (no ESCAPE) is the call `like(y, x)`.
            ast::Expr::Binary {
                op: op @ (ast::BinaryOp::Like | ast::BinaryOp::Glob),
                left,
                right,
                span,
            } => {
                let mut v = args(&[(**right).clone(), (**left).clone()]);
                let l = v.pop().expect("two");
                let r = v.pop().expect("two");
                (
                    Some(ast::Expr::Binary {
                        op: *op,
                        left: alloc::boxed::Box::new(l),
                        right: alloc::boxed::Box::new(r),
                        span: *span,
                    }),
                    false,
                )
            }
            // `NOT IN (SELECT …)` / `NOT EXISTS`: a TK_NOT, whose step
            // stops the walk before the subquery is reached.
            ast::Expr::InSelect { negated: true, .. } | ast::Expr::Exists { negated: true, .. } => {
                (None, true)
            }
            ast::Expr::Subquery(_)
            | ast::Expr::Exists { .. }
            | ast::Expr::InSelect { .. }
            | ast::Expr::Parameter(_, _) => (Some(e.clone()), true),
            ast::Expr::Function {
                name,
                distinct,
                args: a,
                star,
                filter,
                order_by,
                over,
                span,
            } if !name.eq_ignore_ascii_case("raise") => (
                Some(ast::Expr::Function {
                    name: name.clone(),
                    distinct: *distinct,
                    args: args(a),
                    star: *star,
                    filter: filter.clone(),
                    order_by: order_by.clone(),
                    over: over.clone(),
                    span: *span,
                }),
                false,
            ),
            ast::Expr::Binary {
                op: op @ (ast::BinaryOp::JsonExtract | ast::BinaryOp::JsonExtractText),
                left,
                right,
                span,
            } => {
                let mut v = args(&[(**left).clone(), (**right).clone()]);
                let r = v.pop().expect("two");
                let l = v.pop().expect("two");
                (
                    Some(ast::Expr::Binary {
                        op: *op,
                        left: alloc::boxed::Box::new(l),
                        right: alloc::boxed::Box::new(r),
                        span: *span,
                    }),
                    false,
                )
            }
            // TK_ISNULL / TK_NOTNULL walk their operand themselves, then
            // let the walk go on (`WRC_Prune`).
            ast::Expr::IsNull { expr, negated } => (
                walk(expr).0.map(|x| ast::Expr::IsNull {
                    expr: alloc::boxed::Box::new(x),
                    negated: *negated,
                }),
                false,
            ),
            _ => (None, true),
        }
    }
    // A call's arguments, NULL from the one that stops the walk on.
    fn args(list: &[ast::Expr]) -> Vec<ast::Expr> {
        let mut stopped = false;
        list.iter()
            .map(|a| {
                if stopped {
                    return ast::Expr::literal(ast::Literal::Null);
                }
                let (x, stop) = walk(a);
                stopped = stop;
                x.unwrap_or(ast::Expr::literal(ast::Literal::Null))
            })
            .collect()
    }
    walk(e).0
}

/// The name resolution of `sqlite3EndTable`: the CHECK constraints
/// (`NC_IsCheck`), then each generated column's expression (`NC_GenCol`),
/// by `sqlite3ResolveSelfReference`. The authorizer sees the column reads
/// and function calls.
///
/// `after_error`: an error is already recorded (an unknown table option),
/// so `resolveExprStep` stops the walk after the first node it visits
/// (`pParse->nErr ? WRC_Abort`): only the first expression is resolved,
/// as far as that walk goes (see [`after_error_part`]).
fn end_table_resolve(p: &mut Parse, tab: &Table, after_error: bool) -> Result<()> {
    use super::resolve::{NC_GenCol, NC_IsCheck, NameContext, sqlite3_resolve_expr_names};
    use super::tree::{SrcItem, SrcList};
    let tab_rc = Rc::new(tab.clone());
    let exprs = tab.checks.iter().map(|e| (e, NC_IsCheck)).chain(
        tab.a_col
            .iter()
            .filter_map(|c| c.generated.as_ref())
            .map(|e| (e, NC_GenCol)),
    );
    let exprs: Vec<(Option<ast::Expr>, u32)> = if after_error {
        exprs
            .take(1)
            .map(|(e, f)| (after_error_part(e), f))
            .collect()
    } else {
        exprs.map(|(e, f)| (Some(e.clone()), f)).collect()
    };
    for (e, flags) in exprs {
        let Some(e) = e else { continue };
        // (A TEMP table's expressions keep their positions: no
        // NC_FromDDL.)
        let mut x = if tab.i_db == 1 {
            super::tree::expr_from_ast(&e, &mut p.vars)?
        } else {
            super::tree::expr_from_ddl_ast(&e, &mut p.vars)?
        };
        let mut src = SrcList {
            a: alloc::vec![SrcItem {
                z_name: tab.name.clone(),
                p_tab: Some(Rc::clone(&tab_rc)),
                i_cursor: -1,
                ..SrcItem::default()
            }],
        };
        let mut nc = NameContext {
            p_src_list: Some(&mut src),
            nc_flags: flags | super::resolve::NC_IsDDL,
        };
        if let Err(err) = sqlite3_resolve_expr_names(p, &mut nc, &mut x) {
            if tab.i_db != 1 {
                p.err_offset = if p.z_err_msg.as_deref() == Some("row value misused") {
                    row_value_misused_offset(p, &e)
                } else {
                    located_error_offset(p)
                };
            }
            return Err(err);
        }
    }
    Ok(())
}

/// The offset of a "row value misused" raised for the schema expression
/// `e` of the statement being compiled (converted with `EP_FromDDL`, so
/// none was recorded): SQLite's CHECK and generated-column expressions keep
/// the positions of their operand tokens, and the error is at the first
/// comparison whose operands' sizes differ (its left operand's token).
fn row_value_misused_offset(p: &Parse, e: &ast::Expr) -> super::resolve::ErrOffset {
    use super::expr::sqlite3_expr_vector_size;
    use super::tree::*;
    fn find(x: &Expr) -> Option<&Expr> {
        let cmp = matches!(
            x.op,
            TK_EQ | TK_NE | TK_LT | TK_LE | TK_GT | TK_GE | TK_IS | TK_ISNOT
        ) && x.p_left.is_some()
            && x.p_right.is_some();
        if cmp && sqlite3_expr_vector_size(x.left()) != sqlite3_expr_vector_size(x.right()) {
            return Some(x);
        }
        if x.op == TK_BETWEEN
            && let (Some(_), Some(list)) = (x.p_left.as_deref(), x.x_list.as_ref())
            && list.a.len() == 2
        {
            let n = sqlite3_expr_vector_size(x.left());
            if list
                .a
                .iter()
                .any(|it| sqlite3_expr_vector_size(&it.p_expr) != n)
            {
                return Some(x);
            }
        }
        x.p_left
            .as_deref()
            .and_then(find)
            .or_else(|| x.p_right.as_deref().and_then(find))
            .or_else(|| {
                x.x_list
                    .as_ref()
                    .and_then(|l| l.a.iter().find_map(|it| find(&it.p_expr)))
            })
    }
    let mut vars = p.vars.clone();
    match super::tree::expr_from_ast(e, &mut vars) {
        Ok(x) => find(&x).map_or(super::resolve::ErrOffset::None, |c| {
            super::resolve::error_offset_of_expr(c)
        }),
        Err(_) => super::resolve::ErrOffset::None,
    }
}

/// `CREATE TABLE` (parse.y `create_table` + `create_table_args`):
/// `sqlite3StartTable`, the parse actions of the column definitions and
/// table constraints (with the implied indexes of `sqlite3AddPrimaryKey` /
/// `sqlite3AddUnique`, `sqlite3CreateIndex` with no table name), and
/// `sqlite3EndTable`.
/// A parse error the parser deferred past a schema check of SQLite's parse
/// actions (`sqlite3StartTable`, `sqlite3BeginTrigger`), raised once that
/// check passes.
pub(super) fn raise_deferred(d: &Option<(String, Option<usize>)>) -> Result<()> {
    match d {
        Some((m, Some(o))) => Err(Error::ParseAt(m.clone(), *o)),
        Some((m, None)) => Err(Error::Parse(m.clone())),
        None => Ok(()),
    }
}

pub fn sqlite3_create_table(p: &mut Parse, ct: &ast::CreateTable) -> Result<()> {
    // `CREATE TABLE t(…) AS SELECT` is a syntax error.
    if ct.as_select.is_some() && !ct.columns.is_empty() {
        return Err(super::internal_error(
            "CREATE TABLE with columns and AS SELECT",
        ));
    }
    // sqlite3StartTable
    let is_temp = temp_keyword(p);
    let i_db = two_part_name(p, ct.schema.as_deref())?;
    if is_temp && i_db != 1 {
        // sqlite3StartTable (no error offset).
        return Err(Error::Error(String::from(
            "temporary table name must be unqualified",
        )));
    }
    if p.nested == 0 {
        check_object_name(&ct.name)?;
    }
    let z_db = String::from(p.db_name(i_db));
    let code = if is_temp {
        action::CREATE_TEMP_TABLE
    } else {
        action::CREATE_TABLE
    };
    if !auth_check(
        p,
        action::INSERT,
        Some(schema_table_name(is_temp as i32)),
        None,
        Some(&z_db),
    )? || !auth_check(p, code, Some(&ct.name), None, Some(&z_db))?
    {
        return raise_deferred(&ct.deferred_error);
    }
    if let Some(o) = find_table_obj_in(p, i_db, &ct.name) {
        if !ct.if_not_exists {
            return Err(already_exists(p, o, "table"));
        }
        raise_deferred(&ct.deferred_error)?;
        // The `table_option` action does not depend on the new table.
        if let Some(o) = &ct.bad_table_option {
            return Err(Error::Error(format!("unknown table option: {o}")));
        }
        p.code_verify_schema(i_db);
        sqlite3_force_not_read_only(p);
        return Ok(());
    }
    if find_index_obj_in(p, i_db, &ct.name).is_some() {
        return Err(Error::Error(format!(
            "there is already an index named {}",
            ct.name
        )));
    }
    // The rest of the statement parses after sqlite3StartTable: the parse
    // actions of the columns and constraints before its syntax error run
    // first (sqlite3AddColumn, sqlite3AddCollateType, …).
    // (A parse action's error on the new table comes first.)
    let pending = if ct.table_action_error.is_some() {
        &ct.table_action_error
    } else {
        &ct.deferred_error
    };
    if let Some((dm, _)) = pending {
        if !ct.columns.is_empty() {
            let mut attempts = Vec::new();
            let max_col = usize::try_from(p.ddl.column_limit).unwrap_or(0);
            use crate::vm::schema::TableError;
            let mut built =
                crate::vm::schema::build_table(ct, 0, &mut attempts, Some(&*p), max_col);
            // (The parse actions ran before sqlite3EndTable's checks of the
            // STRICT / WITHOUT ROWID options: the table as they built it.)
            if matches!(built, Err(TableError::End(_))) && (ct.strict || ct.without_rowid) {
                let mut plain = ct.clone();
                plain.strict = false;
                plain.without_rowid = false;
                attempts.clear();
                built =
                    crate::vm::schema::build_table(&plain, 0, &mut attempts, Some(&*p), max_col);
            }
            match built {
                // sqlite3CreateIndex resolves the terms of the constraint
                // (NC_IdxExpr) before refusing its expression.
                Ok(tab) if dm == "expressions prohibited in PRIMARY KEY and UNIQUE constraints" => {
                    let tab = Rc::new(tab);
                    let (terms, start) = crate::sql::parser::pk_expr_terms(z_sql(p)?);
                    for t in terms {
                        let id;
                        let e = match &t {
                            ast::Expr::Literal(ast::Literal::Str(z), _) => {
                                id = ast::Expr::Column {
                                    schema: None,
                                    table: None,
                                    column: z.clone(),
                                    quoted: false,
                                    span: ast::Span::none(),
                                };
                                &id
                            }
                            e => e,
                        };
                        let x = super::tree::expr_from_ast(e, &mut p.vars)?;
                        // NC_FromDDL: a table outside TEMP reports the
                        // errors of its calls with no position.
                        let flags = if i_db != 1 {
                            super::resolve::NC_IdxExpr | super::resolve::NC_FromDDL
                        } else {
                            super::resolve::NC_IdxExpr
                        };
                        let r = resolve_self_reference_expr(p, &tab, x, flags);
                        // (An error the walk went on after still fails it.)
                        if let Some(e) = r.err().or_else(|| p.z_err_msg.clone().map(Error::Error)) {
                            return Err(pk_term_error(p, e, start, i_db == 1));
                        }
                    }
                }
                Err(TableError::Parse(m)) => return Err(Error::Error(m)),
                Err(TableError::FkOneColumn(col, n)) => {
                    if let Some((raw, ofs)) = references_token(z_sql(p)?, n) {
                        return Err(Error::ErrorAt(
                            format!(
                                "foreign key on {col} should reference only one column of table {raw}"
                            ),
                            z_sql_at(p, ofs),
                        ));
                    }
                }
                _ => {}
            }
        }
        raise_deferred(pending)?;
    }
    if let Some(select) = &ct.as_select {
        // CREATE TABLE … AS SELECT: no column list, no implied indexes.
        sqlite3_start_table_code(p, i_db, false);
        // The parse action of the SELECT: a multi-row VALUES co-routine is
        // coded now, between sqlite3StartTable and sqlite3EndTable.
        let sel = super::select::sqlite3_run_parser(p, |p| {
            super::select::sqlite3_select_parse(p, select)
        })?;
        return sqlite3_end_table_code(p, i_db, &ct.name, false, "table", "", Some(sel));
    }
    // sqlite3AddDefaultValue: the authorizer sees each DEFAULT's functions.
    for cd in &ct.columns {
        for k in &cd.constraints {
            if let ColumnConstraint::Default(e, _) = k
                && crate::vm::schema::default_is_constant(e)
            {
                super::auth::sqlite3_func_auth(p, e)?;
            }
        }
    }
    // The parse actions, then sqlite3EndTable's checks.
    let mut attempts = Vec::new();
    let max_col = usize::try_from(p.ddl.column_limit).unwrap_or(0);
    let built = crate::vm::schema::build_table(ct, 0, &mut attempts, Some(&*p), max_col);
    // An unknown table option stops the parse unless it is the last token
    // (then sqlite3EndTable runs too, and its error wins).
    let bad_option = ct.bad_table_option.as_deref().map(|o| {
        let last = z_sql(p).map_or(true, |z| table_option_is_last(z, o));
        (Error::Error(format!("unknown table option: {o}")), last)
    });
    use crate::vm::schema::TableError;
    let mut tab = match built {
        Ok(t) => t,
        Err(TableError::Parse(m)) => return Err(Error::Error(m)),
        Err(TableError::FkOneColumn(col, n)) => {
            // The statement parsed: its n-th REFERENCES clause is there.
            let (raw, ofs) = references_token(z_sql(p)?, n)
                .ok_or_else(|| super::internal_error("cannot locate the REFERENCES table token"))?;
            return Err(Error::ErrorAt(
                format!("foreign key on {col} should reference only one column of table {raw}"),
                z_sql_at(p, ofs),
            ));
        }
        Err(TableError::End(m)) => {
            return Err(match bad_option {
                Some((e, false)) => e,
                _ => Error::Error(m),
            });
        }
        // AS SELECT is coded above; the implied indexes' columns were
        // checked.
        Err(TableError::Unmodelled) => {
            return Err(super::internal_error("CREATE TABLE shape"));
        }
    };
    if let Some((e, false)) = bad_option {
        return Err(e);
    }
    tab.i_db = i_db;
    // A resolution error does not stop sqlite3EndTable: the generated-column
    // count's error replaces it.
    let resolved = end_table_resolve(p, &tab, bad_option.is_some());
    if !crate::vm::schema::has_non_generated_column(&tab) {
        let msg = String::from("must have at least one non-generated column");
        p.z_err_msg = Some(msg.clone());
        p.err_offset = super::resolve::ErrOffset::None;
        return Err(Error::Error(msg));
    }
    resolved?;
    if let Some((e, _)) = bad_option {
        return Err(e);
    }
    let z_stmt = format!("CREATE TABLE {}", name_to_end(z_sql(p)?, "table")?);
    sqlite3_start_table_code(p, i_db, false);
    // The implied UNIQUE / PRIMARY KEY indexes, in the order the parser
    // met them: each is authorized (and its columns resolved) even when it
    // is merged into an earlier identical index, which emits nothing.
    let mut noops: Vec<(String, i32)> = Vec::new();
    for (name, cols, created) in attempts {
        let code = if i_db == 1 {
            action::CREATE_TEMP_INDEX
        } else {
            action::CREATE_INDEX
        };
        if !auth_check(
            p,
            action::INSERT,
            Some(schema_table_name(i_db)),
            None,
            Some(&z_db),
        )? || !auth_check(p, code, Some(&name), Some(&tab.name), Some(&z_db))?
        {
            continue;
        }
        for c in &cols {
            // An ignored read turns the column into a NULL expression, which
            // an implied index refuses.
            match super::auth::sqlite3_auth_read_col(p, &tab.name, c, i_db) {
                super::auth::SQLITE_OK => {}
                super::auth::SQLITE_IGNORE => {
                    let msg = String::from(
                        "expressions prohibited in PRIMARY KEY and UNIQUE constraints",
                    );
                    p.error_msg(msg.clone());
                    return Err(Error::Error(msg));
                }
                _ => return Err(super::auth::auth_error(p)),
            }
        }
        if created {
            let (addr, _) = sqlite3_create_index_code(p, i_db, &tab, &name, None)?;
            p.v.jump_here(addr);
            noops.push((name, addr));
        }
    }
    if !tab.has_rowid() {
        // convertToWithoutRowidTable: the table b-tree is an index b-tree,
        // and the PRIMARY KEY index's own b-tree and schema row are skipped
        // (its OP_Noop becomes an OP_Goto past them).
        p.v.change_p3(p.ddl.addr_cr_tab, BTREE_BLOBKEY);
        if let Some(pk) = tab.pk_index()
            && let Some((_, addr)) = noops.iter().find(|(n, _)| *n == pk.name)
        {
            p.v.change_opcode(*addr, OP_Goto);
        }
    }
    let autoinc = tab.tab_flags & crate::vm::schema::TF_AUTOINCREMENT != 0;
    sqlite3_end_table_code(p, i_db, &tab.name, autoinc, "table", &z_stmt, None)?;
    // Test for cycles in generated columns and illegal expressions in CHECK
    // constraints and in DEFAULT clauses.
    if tab.tab_flags & crate::vm::schema::TF_HAS_GENERATED != 0 {
        let z = format!(
            "SELECT*FROM\"{}\".\"{}\"",
            quote_w(&z_db),
            quote_w(&tab.name)
        );
        p.v.add_op4(OP_SqlExec, 0x0001, 0, 0, P4::Dynamic(z.into_bytes()));
    }
    Ok(())
}

/// `%s %T already exists` of `sqlite3StartTable` for the existing table or
/// view `o` (`kw`: the keyword before the name in the statement, whose
/// token `%T` prints and records the error offset of).
pub(super) fn already_exists(p: &Parse, o: &SchemaObject, kw: &str) -> Error {
    let what = if o.obj_type == ObjectType::View {
        "view"
    } else {
        "table"
    };
    match z_sql(p)
        .ok()
        .and_then(|z| super::attach::create_name_token(z, kw))
    {
        Some((raw, ofs)) => {
            Error::ErrorAt(format!("{what} {raw} already exists"), z_sql_at(p, ofs))
        }
        None => Error::Error(format!("{what} {} already exists", o.name)),
    }
}

/// The authorizer calls of resolving the expression `e` of an index on
/// `tab` (`sqlite3ResolveSelfReference`): `FUNCTION` for each call and
/// `READ` for each column, in resolution (pre-)order. A denied one fails
/// the statement; an ignored one turns the column or the call (whose
/// arguments are then not resolved) into NULL (`pExpr->op = TK_NULL`) in
/// the index built — which `PRAGMA integrity_check` then reports, as the
/// stored SQL still names it. Returns whether anything was ignored.
fn auth_resolve_self_ref(p: &mut Parse, tab: &Table, e: &mut ast::Expr) -> Result<bool> {
    if p.auth.x_auth.is_none() {
        return Ok(false);
    }
    let mut ignored = false;
    let mut stack: Vec<&mut ast::Expr> = alloc::vec![e];
    while let Some(x) = stack.pop() {
        let allowed = match &*x {
            ast::Expr::Column { column, .. } => match tab.column_index(column) {
                Some(j) => {
                    let z = tab.a_col[j].name.clone();
                    match super::auth::sqlite3_auth_read_col(p, &tab.name, &z, tab.i_db) {
                        super::auth::SQLITE_OK => true,
                        super::auth::SQLITE_IGNORE => false,
                        _ => return Err(super::auth::auth_error(p)),
                    }
                }
                None => true,
            },
            ast::Expr::Function { name, .. } => {
                let z = name.to_ascii_lowercase();
                auth_check(p, action::FUNCTION, None, Some(&z), None)?
            }
            _ => true,
        };
        if !allowed {
            *x = ast::Expr::literal(ast::Literal::Null);
            ignored = true;
            continue;
        }
        // The operands, the first one resolved next.
        let start = stack.len();
        children_mut(x, &mut stack);
        stack[start..].reverse();
    }
    Ok(ignored)
}

/// [`ast::Expr::for_each_child`], mutably: push the direct operands of `e`
/// onto `out`, in source order.
fn children_mut<'a>(e: &'a mut ast::Expr, out: &mut Vec<&'a mut ast::Expr>) {
    use ast::Expr;
    match e {
        Expr::Unary { expr, .. }
        | Expr::IsNull { expr, .. }
        | Expr::Cast { expr, .. }
        | Expr::Paren(expr)
        | Expr::Collate { expr, .. }
        | Expr::InSelect { expr, .. } => out.push(expr),
        Expr::Binary { left, right, .. } => {
            out.push(left);
            out.push(right);
        }
        Expr::Function { args: items, .. } | Expr::RowValue(items) => out.extend(items.iter_mut()),
        // Deleted by the parser: an integer leaf.
        Expr::FalseAnd { .. } => {}
        Expr::InList { expr, list, .. } => {
            out.push(expr);
            out.extend(list.iter_mut());
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            out.push(expr);
            out.push(low);
            out.push(high);
        }
        Expr::Case {
            operand,
            when_then,
            else_result,
        } => {
            if let Some(o) = operand {
                out.push(o);
            }
            for (w, t) in when_then {
                out.push(w);
                out.push(t);
            }
            if let Some(e) = else_result {
                out.push(e);
            }
        }
        Expr::Literal(_, _)
        | Expr::Parameter(_, _)
        | Expr::Column { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. } => {}
    }
}

/// The code-generating half of `sqlite3StartTable`: reserve the
/// `sqlite_schema` row and create the table's b-tree (or, for a view, a
/// zero root page).
pub(super) fn sqlite3_start_table_code(p: &mut Parse, i_db: i32, is_view: bool) {
    // nullRow[]: an OP_Record encoding of a row containing 5 NULLs.
    const NULL_ROW: [u8; 6] = [6, 0, 0, 0, 0, 0];
    p.begin_write_operation(true, i_db);
    let reg1 = p.alloc_mem();
    let reg2 = p.alloc_mem();
    let reg3 = p.alloc_mem();
    p.ddl.reg_rowid = reg1;
    p.ddl.reg_root = reg2;
    p.v.add_op3(OP_ReadCookie, i_db, reg3, BTREE_FILE_FORMAT);
    let addr1 = p.v.add_op1(OP_If, reg3);
    let file_format = if p.ddl.legacy_file_fmt {
        1
    } else {
        SQLITE_MAX_FILE_FORMAT
    };
    p.v.add_op3(OP_SetCookie, i_db, BTREE_FILE_FORMAT, file_format);
    // ENC(db): graphitesql writes UTF-8 databases.
    p.v.add_op3(OP_SetCookie, i_db, BTREE_TEXT_ENCODING, p.enc() as i32);
    p.v.jump_here(addr1);
    if is_view {
        p.v.add_op2(OP_Integer, 0, reg2);
    } else {
        p.ddl.addr_cr_tab = p.v.add_op3(OP_CreateBtree, i_db, reg2, BTREE_INTKEY);
    }
    sqlite3_open_schema_table(p, i_db);
    p.v.add_op2(OP_NewRowid, 0, reg1);
    p.v.add_op4(OP_Blob, 6, reg3, 0, P4::Dynamic(NULL_ROW.to_vec()));
    p.v.add_op3(OP_Insert, 0, reg3, reg1);
    p.v.change_p5(crate::vm::vdbe::OPFLAG_APPEND);
    p.v.add_op0(OP_Close);
}

/// The code-generating tail of `sqlite3CreateIndex` for a new index
/// `z_name` on `tab` (`HasRowid(pTab) || pTblName!=0`): allocate the root
/// page and add the `sqlite_schema` row. `z_stmt` is the `CREATE INDEX` text
/// (`None` for an implied index). Returns the address of the `OP_Noop`
/// whose P2 the caller points past the index code (`pIndex->tnum`), and the
/// register holding the new root page (`iMem`).
fn sqlite3_create_index_code(
    p: &mut Parse,
    i_db: i32,
    tab: &Table,
    z_name: &str,
    z_stmt: Option<&str>,
) -> Result<(i32, i32)> {
    let i_mem = p.alloc_mem();
    p.begin_write_operation(true, i_db);
    // sqlite3FailIfConcurrentWriter
    p.v.add_op2(OP_NoWriter, tab.tnum as i32, i_db);
    let addr_noop = p.v.add_op0(OP_Noop);
    p.v.add_op3(OP_CreateBtree, i_db, i_mem, BTREE_BLOBKEY);
    let sql = format!(
        "INSERT INTO {}.sqlite_master VALUES('index',{},{},#{i_mem},{});",
        db_prefix(p, i_db),
        quote_q(Some(z_name)),
        quote_q(Some(&tab.name)),
        quote_q(z_stmt)
    );
    sqlite3_nested_parse(p, &sql)?;
    Ok((addr_noop, i_mem))
}

/// The code-generating half of `sqlite3EndTable` (`select` is the `AS
/// SELECT`, whose generated text replaces `z_stmt`): fill in
/// the reserved `sqlite_schema` row, bump the schema cookie, create
/// `sqlite_sequence` for a first AUTOINCREMENT table (`autoinc`) and
/// reparse.
fn sqlite3_end_table_code(
    p: &mut Parse,
    i_db: i32,
    z_name: &str,
    autoinc: bool,
    z_type: &str,
    z_stmt: &str,
    select: Option<super::tree::Select>,
) -> Result<()> {
    p.v.add_op1(OP_Close, 0);
    let z_stmt = match select {
        Some(s) => sqlite3_end_table_as_select(p, i_db, z_name, s)?,
        None => String::from(z_stmt),
    };
    let z_stmt = z_stmt.as_str();
    stored_sql_parses(p, z_name, z_stmt)?;
    let sql = format!(
        "UPDATE {}.sqlite_master SET type='{z_type}', name={}, tbl_name={}, rootpage=#{}, sql={} WHERE rowid=#{}",
        db_prefix(p, i_db),
        quote_q(Some(z_name)),
        quote_q(Some(z_name)),
        p.ddl.reg_root,
        quote_q(Some(z_stmt)),
        p.ddl.reg_rowid
    );
    sqlite3_nested_parse(p, &sql)?;
    sqlite3_change_cookie(p, i_db);
    // Create sqlite_sequence for the first AUTOINCREMENT table.
    if autoinc && find_table_obj_in(p, i_db, "sqlite_sequence").is_none() {
        let sql = format!(
            "CREATE TABLE {}.sqlite_sequence(name,seq)",
            db_prefix(p, i_db)
        );
        sqlite3_nested_parse(p, &sql)?;
    }
    sqlite3_vdbe_add_parse_schema_op(
        p,
        i_db,
        format!(
            "tbl_name='{}' AND type!='trigger'",
            z_name.replace('\'', "''")
        ),
        0,
    );
    Ok(())
}

/// Resolve `e` against `tab` alone (`sqlite3ResolveSelfReference`, the
/// table's cursor -1) in name context `flags`.
pub(super) fn resolve_self_reference(
    p: &mut Parse,
    tab: &Rc<Table>,
    e: &ast::Expr,
    flags: u32,
) -> Result<()> {
    let x = super::tree::expr_from_ddl_ast(e, &mut p.vars)?;
    resolve_self_reference_expr(p, tab, x, flags)
}

/// [`resolve_self_reference`] of a converted expression (one from the
/// statement's own text keeps its error offsets).
pub(super) fn resolve_self_reference_expr(
    p: &mut Parse,
    tab: &Rc<Table>,
    mut x: super::tree::Expr,
    flags: u32,
) -> Result<()> {
    use super::resolve::{NameContext, sqlite3_resolve_expr_names};
    use super::tree::{SrcItem, SrcList};
    let mut src = SrcList {
        a: alloc::vec![SrcItem {
            z_name: tab.name.clone(),
            p_tab: Some(Rc::clone(tab)),
            i_cursor: -1,
            ..SrcItem::default()
        }],
    };
    let mut nc = NameContext {
        p_src_list: Some(&mut src),
        nc_flags: flags | super::resolve::NC_IsDDL,
    };
    sqlite3_resolve_expr_names(p, &mut nc, &mut x)
}

/// A `CREATE INDEX` term that is a string (under an optional COLLATE) as
/// the column name it is (`sqlite3StringToId`); `None` for any other term.
pub(crate) fn string_term_as_id(e: &ast::Expr) -> Option<ast::Expr> {
    let id = |z: &String, span: &ast::Span| ast::Expr::Column {
        schema: None,
        table: None,
        column: z.clone(),
        quoted: false,
        span: *span,
    };
    match e {
        ast::Expr::Literal(ast::Literal::Str(z), span) => Some(id(z, span)),
        ast::Expr::Collate { expr, collation } => match &**expr {
            ast::Expr::Literal(ast::Literal::Str(z), span) => Some(ast::Expr::Collate {
                expr: alloc::boxed::Box::new(id(z, span)),
                collation: collation.clone(),
            }),
            _ => None,
        },
        _ => None,
    }
}

/// The name resolution of `sqlite3CreateIndex` for a `CREATE INDEX`: the
/// partial-index WHERE, then each term (a string term names a column:
/// `sqlite3StringToId`) and its collating sequence.
fn create_index_resolve(p: &mut Parse, tab: &Rc<Table>, ci: &ast::CreateIndex) -> Result<()> {
    use super::resolve::{NC_IdxExpr, NC_PartIdx};
    if let Some(w) = &ci.where_clause
        && let Err(e) = resolve_self_reference(p, tab, w, NC_PartIdx)
    {
        // sqlite3CreateIndex goes on to resolve the first term, whose walk
        // stops after its root node (pParse->nErr): an error there (a
        // function's) replaces the WHERE clause's.
        let msg = p.z_err_msg.clone();
        if let Some(t) = ci.columns.first()
            && matches!(
                t.expr,
                ast::Expr::Function { .. } | ast::Expr::Column { .. }
            )
            && let Err(e2) = resolve_self_reference(p, tab, &t.expr, NC_IdxExpr)
        {
            return Err(e2);
        }
        p.z_err_msg = msg;
        return Err(e);
    }
    for t in &ci.columns {
        let (inner, coll) = match &t.expr {
            ast::Expr::Collate { expr, collation } => (&**expr, Some(collation.as_str())),
            e => (e, None),
        };
        let id;
        let e = match inner {
            ast::Expr::Literal(ast::Literal::Str(z), _) => {
                id = ast::Expr::Column {
                    schema: None,
                    table: None,
                    column: z.clone(),
                    quoted: false,
                    span: ast::Span::none(),
                };
                &id
            }
            e => e,
        };
        resolve_self_reference(p, tab, e, NC_IdxExpr)?;
        let z_coll = coll.map(String::from).or_else(|| match e {
            ast::Expr::Column {
                table: None,
                column,
                ..
            } => tab
                .column_index(column)
                .and_then(|j| tab.a_col[j].z_coll.clone()),
            _ => None,
        });
        if let Some(z) = z_coll
            && p.locate_coll_seq(&z).is_none()
        {
            let msg = format!("no such collation sequence: {z}");
            p.z_err_msg = Some(msg.clone());
            return Err(Error::Error(msg));
        }
    }
    Ok(())
}

/// `CREATE [UNIQUE] INDEX` (`sqlite3CreateIndex` with a table name).
pub fn sqlite3_create_index(p: &mut Parse, ci: &ast::CreateIndex) -> Result<()> {
    let r = create_index(p, ci);
    if matches!(r, Err(Error::Error(_))) && p.z_err_msg.is_some() {
        p.err_offset = match p.err_offset {
            // The offset the resolution recorded (in the prepared text, of
            // which [`z_sql`] starts at `z_sql_ofs`).
            super::resolve::ErrOffset::At(o) => match o.checked_sub(p.ddl.z_sql_ofs) {
                Some(r) => super::resolve::ErrOffset::At(z_sql_at(p, qualifier_start(p, r))),
                None => super::resolve::ErrOffset::At(o),
            },
            // The index expressions were parsed from this statement.
            _ => located_error_offset(p),
        };
    }
    r
}

/// [`sqlite3_create_index`].
fn create_index(p: &mut Parse, ci: &ast::CreateIndex) -> Result<()> {
    let ci = &*crate::vm::schema::unparen_index_terms(ci);
    let mut i_db = two_part_name(p, ci.schema.as_deref())?;
    // sqlite3HasExplicitNulls
    if let Some(nf) = ci.columns.iter().find_map(|t| t.nulls_first) {
        return Err(Error::Error(format!(
            "unsupported use of NULLS {}",
            if nf { "FIRST" } else { "LAST" }
        )));
    }
    // sqlite3SrcListLookup: an unqualified index on a TEMP table is TEMP's.
    if ci.schema.is_none()
        && let Ok(super::build::Located::Table(t)) =
            super::build::sqlite3_locate_db(p, None, &ci.table)
        && t.i_db == 1
    {
        i_db = 1;
    }
    // A TEMP index: sqlite3FixSrcList does not pin the table to TEMP, so
    // sqlite3LocateTableItem finds a table of another database, which is
    // an error.
    if i_db == 1
        && p.db_schema(1).find_table(&ci.table).is_none()
        && let Ok(super::build::Located::Table(t)) =
            super::build::sqlite3_locate_db(p, None, &ci.table)
        && t.i_db != 1
    {
        return Err(Error::Error(format!(
            "cannot create a TEMP index on non-TEMP table \"{}\"",
            t.name
        )));
    }
    // sqlite3FixSrcList + sqlite3LocateTableItem: the table must be in
    // database `i_db`.
    let tab = match p.db_schema(i_db).find_table(&ci.table) {
        Some(t) => Rc::clone(t),
        None => {
            if super::build::schema_table_db(p, Some(p.db_name(i_db)), &ci.table).is_some() {
                return Err(Error::Error(format!(
                    "table {} may not be indexed",
                    schema_table_name(i_db)
                )));
            }
            return Err(match find_table_obj_in(p, i_db, &ci.table) {
                // A TEMP index looks its table up in every database.
                None if i_db == 1 => Error::Error(format!("no such table: {}", ci.table)),
                None => Error::Error(format!("no such table: {}.{}", p.db_name(i_db), ci.table)),
                Some(o) if o.obj_type == ObjectType::View => {
                    Error::Error(String::from("views may not be indexed"))
                }
                Some(o)
                    if o.sql.as_deref().is_some_and(|z| {
                        z.len() >= 14 && z[..14].eq_ignore_ascii_case("create virtual")
                    }) =>
                {
                    Error::Error(String::from("virtual tables may not be indexed"))
                }
                // A table definition the schema load could not build.
                Some(o) => Error::Corrupt(format!("malformed database schema ({})", o.name)),
            });
        }
    };
    if tab.name.len() >= 7 && tab.name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return Err(Error::Error(format!(
            "table {} may not be indexed",
            tab.name
        )));
    }
    check_object_name(&ci.name)?;
    if find_table_obj_in(p, i_db, &ci.name).is_some() {
        return Err(Error::Error(format!(
            "there is already a table named {}",
            ci.name
        )));
    }
    if find_index_obj_in(p, i_db, &ci.name).is_some() {
        if !ci.if_not_exists {
            return Err(Error::Error(format!("index {} already exists", ci.name)));
        }
        p.code_verify_schema(i_db);
        sqlite3_force_not_read_only(p);
        return Ok(());
    }
    // The authorizer: the schema-table write, the index, then the
    // resolution of the partial-index WHERE and of each column.
    let z_db = String::from(p.db_name(i_db));
    let code = if i_db == 1 {
        action::CREATE_TEMP_INDEX
    } else {
        action::CREATE_INDEX
    };
    if !auth_check(
        p,
        action::INSERT,
        Some(schema_table_name(i_db)),
        None,
        Some(&z_db),
    )? || !auth_check(p, code, Some(&ci.name), Some(&tab.name), Some(&z_db))?
    {
        return Ok(());
    }
    // (The index is built from `ci` with what the authorizer ignored
    // turned into NULL; the stored SQL is the statement's.)
    let mut ci_auth = None;
    if p.auth.x_auth.is_some() {
        let mut c = ci.clone();
        let mut ignored = false;
        if let Some(w) = &mut c.where_clause {
            ignored |= auth_resolve_self_ref(p, &tab, w)?;
        }
        for t in &mut c.columns {
            ignored |= auth_resolve_self_ref(p, &tab, &mut t.expr)?;
        }
        if ignored {
            ci_auth = Some(c);
        }
    }
    let ci = ci_auth.as_ref().unwrap_or(ci);
    // VM-parity-tails: "… prohibited in index expressions" and the like.
    // The WHERE clause's error does not stop the terms' resolution, but the
    // walk of the first term then stops after its root node
    // (`pParse->nErr ? WRC_Abort`): only a root that raises an error of its
    // own (a name, a call, a subquery, a parameter) replaces it. The first
    // term in error stops the loop.
    let mut err = None;
    if let Some(w) = &ci.where_clause
        && let Err(e) = super::resolve::check_index_self_ref(p, &tab, w, super::resolve::NC_PartIdx)
    {
        err = Some((e, p.z_err_msg.take(), p.err_offset));
    }
    for (i, t) in ci.columns.iter().enumerate() {
        let part;
        let e = if err.is_some() {
            let id = string_term_as_id(&t.expr);
            match after_error_part(id.as_ref().unwrap_or(&t.expr)) {
                Some(x) if i == 0 => {
                    part = x;
                    &part
                }
                _ => break,
            }
        } else if let Some(x) = string_term_as_id(&t.expr) {
            // sqlite3StringToId: a string term names a column.
            part = x;
            &part
        } else {
            &t.expr
        };
        if let Err(e) = super::resolve::check_index_self_ref(p, &tab, e, super::resolve::NC_IdxExpr)
        {
            err = Some((e, p.z_err_msg.take(), p.err_offset));
            break;
        }
        // Each term's collating sequence is checked after it resolves,
        // before the next term.
        if err.is_none()
            && let ast::Expr::Collate { collation, .. } = &t.expr
            && p.locate_coll_seq(collation).is_none()
        {
            break;
        }
    }
    if let Some((e, msg, off)) = err {
        p.z_err_msg = msg;
        p.err_offset = off;
        return Err(e);
    }
    // sqlite3ResolveSelfReference of the partial-index WHERE (NC_PartIdx)
    // and of each term (NC_IdxExpr), and each term's collating sequence.
    super::auth::without_auth(p, |p| create_index_resolve(p, &tab, ci))?;
    let ix = crate::vm::schema::create_index_from_ast(&tab, ci, 0)
        // Every column and expression was resolved above.
        .ok_or_else(|| super::internal_error("CREATE INDEX shape"))?;
    let z_stmt = format!(
        "CREATE{} INDEX {}",
        if ci.unique { " UNIQUE" } else { "" },
        name_to_end(z_sql(p)?, "index")?
    );
    stored_sql_parses(p, &ix.name, &z_stmt)?;
    let (addr, i_mem) = sqlite3_create_index_code(p, i_db, &tab, &ix.name, Some(&z_stmt))?;
    sqlite3_refill_index(p, &tab, &ix, i_mem)?;
    sqlite3_change_cookie(p, i_db);
    sqlite3_vdbe_add_parse_schema_op(
        p,
        i_db,
        format!("name='{}' AND type='index'", ix.name.replace('\'', "''")),
        0,
    );
    p.v.add_op2(OP_Expire, 0, 1);
    p.v.jump_here(addr);
    Ok(())
}

/// `sqlite3RefillIndex`: sort the table's keys and append them to the index
/// b-tree, checking uniqueness on the way. `mem_root_page >= 0` is the
/// register holding a new index's root page; `-1` rebuilds the existing
/// index (`REINDEX`), clearing it first.
fn sqlite3_refill_index(
    p: &mut Parse,
    tab: &Rc<Table>,
    ix: &Index,
    mem_root_page: i32,
) -> Result<()> {
    let i_db = tab.i_db.max(0);
    let z_db = String::from(p.db_name(i_db));
    if !auth_check(p, action::REINDEX, Some(&ix.name), None, Some(&z_db))? {
        return Ok(());
    }
    // Require a write-lock on the table to perform this operation.
    super::build::sqlite3_table_lock(p, i_db, tab.tnum, true, &tab.name);
    let i_tab = p.n_tab;
    p.n_tab += 1;
    let i_idx = p.n_tab;
    p.n_tab += 1;
    let key = Rc::new(sqlite3_key_info_of_index(p, ix)?);
    let i_sorter = p.n_tab;
    p.n_tab += 1;
    p.v.add_op4(
        OP_SorterOpen,
        i_sorter,
        0,
        ix.n_key_col as i32,
        P4::KeyInfo(Rc::clone(&key)),
    );
    super::build::sqlite3_open_table(p, i_tab, i_db, tab, OP_OpenRead);
    let addr1 = p.v.add_op2(OP_Rewind, i_tab, 0);
    let reg_record = p.get_temp_reg();
    p.multi_write();
    let mut i_part_idx_label = 0;
    super::delete::sqlite3_generate_index_key_part(
        p,
        ix,
        tab,
        i_tab,
        reg_record,
        false,
        Some(&mut i_part_idx_label),
        None,
        0,
    )?;
    p.v.add_op2(OP_SorterInsert, i_sorter, reg_record);
    super::delete::sqlite3_resolve_part_idx_label(p, i_part_idx_label);
    p.v.add_op2(OP_Next, i_tab, addr1 + 1);
    p.v.jump_here(addr1);
    let tnum = if mem_root_page >= 0 {
        mem_root_page
    } else {
        p.v.add_op2(OP_Clear, ix.tnum as i32, i_db);
        ix.tnum as i32
    };
    p.v.add_op4(OP_OpenWrite, i_idx, tnum, i_db, P4::KeyInfo(key));
    p.v.change_p5(if mem_root_page >= 0 {
        OPFLAG_BULKCSR | OPFLAG_P2ISREG
    } else {
        OPFLAG_BULKCSR
    });
    let addr1 = p.v.add_op2(OP_SorterSort, i_sorter, 0);
    let addr2;
    if ix.is_unique() {
        let j2 = p.v.goto(1);
        addr2 = p.v.current_addr();
        p.v.add_op4_int(
            OP_SorterCompare,
            i_sorter,
            j2,
            reg_record,
            ix.n_key_col as i32,
        );
        super::insert::sqlite3_unique_constraint(p, OE_ABORT, tab, ix);
        p.v.jump_here(j2);
    } else {
        p.may_abort();
        addr2 = p.v.current_addr();
    }
    p.v.add_op3(OP_SorterData, i_sorter, reg_record, i_idx);
    p.v.add_op1(OP_SeekEnd, i_idx);
    p.v.add_op2(OP_IdxInsert, i_idx, reg_record);
    p.v.change_p5(OPFLAG_USESEEKRESULT);
    p.release_temp_reg(reg_record);
    p.v.add_op2(OP_SorterNext, i_sorter, addr2);
    p.v.jump_here(addr1);
    p.v.add_op1(OP_Close, i_tab);
    p.v.add_op1(OP_Close, i_idx);
    p.v.add_op1(OP_Close, i_sorter);
    Ok(())
}

/// `db->aDb[i].zDbSName` of every database, by index.
fn db_names(p: &Parse) -> Vec<String> {
    (0..p.n_db()).map(|i| String::from(p.db_name(i))).collect()
}

/// `CREATE VIEW` (`sqlite3CreateView`): `sqlite3StartTable` with a zero
/// root page, `sqlite3FixSelect`, then `sqlite3EndTable`. The view's
/// `SELECT` is not resolved until the view is used.
pub fn sqlite3_create_view(p: &mut Parse, cv: &ast::CreateView) -> Result<()> {
    if super::attach::select_has_variables(&cv.select) {
        return Err(Error::ErrorAt(
            String::from("parameters are not allowed in views"),
            usize::MAX,
        ));
    }
    // sqlite3StartTable
    let is_temp = temp_keyword(p);
    let i_db = two_part_name(p, cv.schema.as_deref())?;
    if is_temp && i_db != 1 {
        return Err(Error::Error(String::from(
            "temporary table name must be unqualified",
        )));
    }
    check_object_name(&cv.name)?;
    let z_db = String::from(p.db_name(i_db));
    let code = if is_temp {
        action::CREATE_TEMP_VIEW
    } else {
        action::CREATE_VIEW
    };
    if !auth_check(
        p,
        action::INSERT,
        Some(schema_table_name(is_temp as i32)),
        None,
        Some(&z_db),
    )? || !auth_check(p, code, Some(&cv.name), None, Some(&z_db))?
    {
        return raise_deferred(&cv.deferred_error);
    }
    if let Some(o) = find_table_obj_in(p, i_db, &cv.name) {
        if !cv.if_not_exists {
            return Err(already_exists(p, o, "view"));
        }
        raise_deferred(&cv.deferred_error)?;
        p.code_verify_schema(i_db);
        sqlite3_force_not_read_only(p);
        return Ok(());
    }
    if find_index_obj_in(p, i_db, &cv.name).is_some() {
        return Err(Error::Error(format!(
            "there is already an index named {}",
            cv.name
        )));
    }
    // A parse error of the statement's last token (see
    // `CreateView::deferred_error`) stands once sqlite3StartTable passes.
    raise_deferred(&cv.deferred_error)?;
    // sqlite3FixSelect: a view outside TEMP references its own database only.
    let (name, ofs) = super::attach::create_name_token(z_sql(p)?, "view")
        .unwrap_or_else(|| (cv.name.clone(), usize::MAX));
    let ofs = z_sql_at(p, ofs);
    let names = db_names(p);
    if let Some(msg) =
        super::attach::DbFixer::new(&names, i_db, "view", &name).fix_select(&cv.select)
    {
        return Err(Error::ErrorAt(msg, ofs));
    }
    let z_stmt = format!("CREATE VIEW {}", name_to_end(z_sql(p)?, "view")?);
    sqlite3_start_table_code(p, i_db, true);
    sqlite3_end_table_code(p, i_db, &cv.name, false, "view", &z_stmt, None)
}

/// `sqlite3CodeVerifyNamedSchema(pParse, zDb)` + `sqlite3ForceNotReadOnly`:
/// the program of a `DROP … IF EXISTS` of a missing object.
fn code_drop_missing(p: &mut Parse, z_db: Option<&str>) {
    sqlite3_code_verify_named_schema(p, z_db);
    sqlite3_force_not_read_only(p);
}

/// `sqlite3CodeVerifyNamedSchema`: verify the schema of every open
/// database (`pBt != 0`) named `z_db` (all of them without a name).
pub(super) fn sqlite3_code_verify_named_schema(p: &mut Parse, z_db: Option<&str>) {
    for i in 0..p.n_db() {
        if i == 1 && !p.ddl.temp_open {
            continue;
        }
        if z_db.is_none_or(|z| p.db_name(i).eq_ignore_ascii_case(z)) {
            p.code_verify_schema(i);
        }
    }
}

/// `destroyRootPage`: free b-tree `i_table`; on an auto-vacuum database the
/// last root page is moved into the hole and `sqlite_schema` is updated.
fn destroy_root_page(p: &mut Parse, i_table: u32, i_db: i32) -> Result<()> {
    let r1 = p.get_temp_reg();
    if i_table < 2 {
        // destroyRootPage: `sqlite3ErrorMsg(pParse, "corrupt schema")`.
        let msg = String::from("corrupt schema");
        p.error_msg(msg.clone());
        return Err(Error::Error(msg));
    }
    p.v.add_op3(OP_Destroy, i_table as i32, r1, i_db);
    p.may_abort();
    let sql = format!(
        "UPDATE {}.sqlite_master SET rootpage={i_table} WHERE #{r1} AND rootpage=#{r1}",
        db_prefix(p, i_db)
    );
    sqlite3_nested_parse(p, &sql)?;
    p.release_temp_reg(r1);
    Ok(())
}

/// `destroyTable`: free the table's and its indexes' b-trees, largest root
/// page first (so auto-vacuum root moves never touch a page still to free).
/// `tnum` is the table's root page, `idx_roots` those of its indexes.
fn destroy_table(p: &mut Parse, i_db: i32, tnum: u32, idx_roots: &[u32]) -> Result<()> {
    let mut i_destroyed: u32 = 0;
    loop {
        let mut i_largest: u32 = 0;
        if i_destroyed == 0 || tnum < i_destroyed {
            i_largest = tnum;
        }
        for &i_idx in idx_roots {
            if (i_destroyed == 0 || i_idx < i_destroyed) && i_idx > i_largest {
                i_largest = i_idx;
            }
        }
        if i_largest == 0 {
            return Ok(());
        }
        destroy_root_page(p, i_largest, i_db)?;
        i_destroyed = i_largest;
    }
}

/// `sqlite3ClearStatTables`.
fn sqlite3_clear_stat_tables(p: &mut Parse, i_db: i32, z_type: &str, z_name: &str) -> Result<()> {
    for i in 1..=4 {
        let z_tab = format!("sqlite_stat{i}");
        if find_table_obj_in(p, i_db, &z_tab).is_some() {
            let sql = format!(
                "DELETE FROM {}.{z_tab} WHERE {z_type}={}",
                db_prefix(p, i_db),
                quote_q(Some(z_name))
            );
            sqlite3_nested_parse(p, &sql)?;
        }
    }
    Ok(())
}

/// `sqlite3LocateTableItem` on the catalogs: the database (`z_db`, else
/// TEMP, main, then the attached ones) holding a table or view named `z`.
fn locate_table_obj<'a>(
    p: &'a Parse,
    z_db: Option<&str>,
    z: &str,
) -> Option<(i32, &'a SchemaObject)> {
    p.db_search_order(z_db)
        .into_iter()
        .find_map(|i| find_table_obj_in(p, i, z).map(|o| (i, o)))
}

/// `pTrigger->pTabSchema` of a trigger of database `i_db` (`obj`): its
/// own database, except for a TEMP trigger (the `ON db.` qualifier, else
/// the first database of the search order holding the table).
fn trigger_tab_db_obj(p: &Parse, i_db: i32, obj: &SchemaObject) -> Option<i32> {
    if i_db != 1 {
        return Some(i_db);
    }
    match obj
        .sql
        .as_deref()
        .and_then(crate::vm::schema::trigger_table_db)
    {
        Some(z) => p.find_db_name(&z),
        None => locate_table_obj(p, None, &obj.tbl_name).map(|(i, _)| i),
    }
}

/// `sqlite3TriggerList` on the catalogs: the names (and databases) of the
/// triggers of table `z_tab` of database `i_db`, in list order: the TEMP
/// triggers of a table of another database (TEMP hash order: newest
/// first, each prepended), then the table's own, newest first.
fn trigger_list_objs(p: &Parse, i_db: i32, z_tab: &str) -> Result<Vec<(i32, String)>> {
    let mut out = Vec::new();
    if i_db != 1 {
        let temp = db_objects(p, 1);
        let trigs: Vec<&SchemaObject> = temp
            .iter()
            .filter(|o| o.obj_type == ObjectType::Trigger)
            .collect();
        let names: Vec<&str> = trigs.iter().map(|o| o.name.as_str()).collect();
        // The `trigHash` walk prepends each match: reverse hash order.
        for k in trig_hash_order(&names).into_iter().rev() {
            let o = trigs[k];
            if o.tbl_name.eq_ignore_ascii_case(z_tab) && trigger_tab_db_obj(p, 1, o) == Some(i_db) {
                out.push((1, o.name.clone()));
            }
        }
    }
    for o in db_objects(p, i_db).iter().rev() {
        if o.obj_type == ObjectType::Trigger
            && o.tbl_name.eq_ignore_ascii_case(z_tab)
            && trigger_tab_db_obj(p, i_db, o) == Some(i_db)
        {
            out.push((i_db, o.name.clone()));
        }
    }
    Ok(out)
}

/// The iteration order (`sqliteHashFirst` … `sqliteHashNext`) of a hash
/// table (hash.c) into which the keys `names` were inserted in order (the
/// TEMP schema's `trigHash`, loaded in `sqlite_temp_master` order): the
/// indexes of `names`, first element first. Below five elements the list
/// is newest first; from then on each element goes in front of its bucket's
/// chain, and the table is rebuilt (`rehash`, `count*3` buckets) whenever
/// `count >= 5 && count > 2*htsize`. This is the order of a TEMP schema
/// loaded afresh (or only ever added to); after DROPs the live hash keeps
/// its bucket count, so the order of the `OP_DropTrigger`s of a DROP TABLE
/// may then differ from SQLite's (the outcome does not).
fn trig_hash_order(names: &[&str]) -> Vec<usize> {
    fn str_hash(z: &str) -> u32 {
        let mut h: u32 = 0;
        for &b in z.as_bytes() {
            h = h.wrapping_add(u32::from(b & 0xdf));
            h = h.wrapping_mul(0x9e37_79b1);
        }
        h
    }
    let hashes: Vec<u32> = names.iter().map(|z| str_hash(z)).collect();
    // `list`: the element list, first first; `ht`: per bucket (count,
    // chain head) — `None` until the first rehash.
    let mut list: Vec<usize> = Vec::new();
    let mut ht: Option<Vec<(u32, usize)>> = None;
    fn insert_element(list: &mut Vec<usize>, entry: Option<&mut (u32, usize)>, new: usize) {
        let head = match entry {
            Some(e) => {
                let head = (e.0 > 0).then_some(e.1);
                e.0 += 1;
                e.1 = new;
                head
            }
            None => None,
        };
        match head.and_then(|h| list.iter().position(|&x| x == h)) {
            Some(at) => list.insert(at, new),
            None => list.insert(0, new),
        }
    }
    for (i, &h) in hashes.iter().enumerate() {
        let count = i + 1;
        let htsize = ht.as_ref().map_or(0, Vec::len);
        if count >= 5 && count > 2 * htsize {
            let new_size = count * 3;
            let mut new_ht = alloc::vec![(0u32, 0usize); new_size];
            let old = core::mem::take(&mut list);
            for e in old {
                let b = hashes[e] as usize % new_size;
                insert_element(&mut list, Some(&mut new_ht[b]), e);
            }
            ht = Some(new_ht);
        }
        match &mut ht {
            Some(t) => {
                let b = h as usize % t.len();
                insert_element(&mut list, Some(&mut t[b]), i);
            }
            None => insert_element(&mut list, None, i),
        }
    }
    list
}

/// `DROP TABLE` / `DROP VIEW` (`sqlite3DropTable` + `sqlite3CodeDropTable`).
/// `sqlite3FkDropTable`: with foreign keys enforced, dropping a parent
/// table first deletes its rows (`DELETE FROM tbl`, triggers disabled) so
/// the child keys it leaves dangling are counted, and halts on an immediate
/// violation before the schema changes.
fn sqlite3_fk_drop_table(p: &mut Parse, d: &ast::Drop, i_db: i32, tab: &Table) -> Result<()> {
    use super::fkey::{SQLITE_CONSTRAINT_FOREIGNKEY, sqlite3_fk_references};
    /// `P5_ConstraintFK`.
    const P5_CONSTRAINT_FK: u16 = 4;
    use super::trigger::{SQLITE_DeferFKs, SQLITE_ForeignKeys};
    let flags = p.trig.db_flags;
    if flags & SQLITE_ForeignKeys == 0 {
        return Ok(());
    }
    let mut tab = tab.clone();
    tab.i_db = i_db;
    let mut i_skip = 0;
    if sqlite3_fk_references(p, &tab)?.is_empty() {
        // A deferred constraint with this table as the child: jump over the
        // DELETE when no deferred constraint is outstanding.
        if !tab.p_fkey.iter().any(|k| k.is_deferred) && flags & SQLITE_DeferFKs == 0 {
            return Ok(());
        }
        i_skip = p.make_label();
        p.v.add_op2(OP_FkIfZero, 1, i_skip);
    }
    let del = ast::Delete {
        ctes: Vec::new(),
        table: d.name.clone(),
        schema: d.schema.clone(),
        alias: None,
        index_hint: None,
        where_clause: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        returning: Vec::new(),
    };
    let saved = p.trig.disable_triggers;
    p.trig.disable_triggers = true;
    let r = super::delete::sqlite3_delete_from(p, &del);
    p.trig.disable_triggers = saved;
    r?;
    if flags & SQLITE_DeferFKs == 0 {
        p.v.add_op2(OP_FkIfZero, 0, p.v.current_addr() + 2);
        super::insert::sqlite3_halt_constraint(
            p,
            SQLITE_CONSTRAINT_FOREIGNKEY,
            crate::vm::schema::OE_ABORT,
            "",
            P5_CONSTRAINT_FK,
        );
        let last = p.v.current_addr() - 1;
        p.v.change_p4(last, crate::vm::vdbe::P4::NotUsed);
    }
    if i_skip != 0 {
        p.resolve_label(i_skip);
    }
    Ok(())
}

pub fn sqlite3_drop_table(p: &mut Parse, d: &ast::Drop, is_view: bool) -> Result<()> {
    // sqlite3LocateTableItem (LOCATE_VIEW for DROP VIEW).
    let Some((i_db, obj)) =
        locate_table_obj(p, d.schema.as_deref(), &d.name).map(|(i, o)| (i, o.clone()))
    else {
        // The schema tables are found by sqlite3LocateTable without a
        // catalog row; tableMayNotBeDropped refuses them.
        if let Some(i_db) = super::build::schema_table_db(p, d.schema.as_deref(), &d.name) {
            let z_tab = schema_table_name(i_db);
            let z_db = String::from(p.db_name(i_db));
            let code = match (is_view, i_db == 1) {
                (true, true) => action::DROP_TEMP_VIEW,
                (true, false) => action::DROP_VIEW,
                (false, true) => action::DROP_TEMP_TABLE,
                (false, false) => action::DROP_TABLE,
            };
            if !auth_check(p, action::DELETE, Some(z_tab), None, Some(&z_db))?
                || !auth_check(p, code, Some(z_tab), None, Some(&z_db))?
                || !auth_check(p, action::DELETE, Some(z_tab), None, Some(&z_db))?
            {
                return Ok(());
            }
            return Err(Error::Error(format!("table {z_tab} may not be dropped")));
        }
        // An eponymous virtual table (TF_Eponymous: may not be dropped).
        // sqlite3LocateTable falls back on the eponymous table whatever the
        // qualifier (its schema is main's); the authorizer runs as for any
        // virtual table, then tableMayNotBeDropped refuses it (even with
        // IF EXISTS).
        if let Some(t) =
            super::vtab::sqlite3_vtab_eponymous_table(&d.name, p.vars.conn_ext.as_deref())?
        {
            let z_tab = t
                .vtab
                .as_ref()
                .map_or_else(|| d.name.to_ascii_lowercase(), |v| v.z_mod_name.clone());
            let z_db = String::from(p.db_name(0));
            if !auth_check(
                p,
                action::DELETE,
                Some(schema_table_name(0)),
                None,
                Some(&z_db),
            )? || !auth_check(
                p,
                action::DROP_VTABLE,
                Some(&z_tab),
                Some(&z_tab),
                Some(&z_db),
            )? || !auth_check(p, action::DELETE, Some(&z_tab), None, Some(&z_db))?
            {
                return Ok(());
            }
            return Err(Error::Error(format!("table {z_tab} may not be dropped")));
        }
        if !d.if_exists {
            let z_msg = if is_view {
                "no such view"
            } else {
                "no such table"
            };
            return Err(Error::Error(match d.schema.as_deref() {
                Some(z) => format!("{z_msg}: {z}.{}", d.name),
                None => format!("{z_msg}: {}", d.name),
            }));
        }
        code_drop_missing(p, d.schema.as_deref());
        return Ok(());
    };
    // A virtual table: sqlite3ViewGetColumnNames connects it (only the
    // modules the VM implements).
    let vtab = if obj
        .sql
        .as_deref()
        .is_some_and(|z| z.len() >= 14 && z[..14].eq_ignore_ascii_case("create virtual"))
    {
        match p.db_schema(i_db).find_vtab(&obj.name) {
            Some(t) => {
                let t = Rc::clone(t);
                super::vtab::sqlite3_vtab_call_connect(p, &t)?;
                Some(t)
            }
            // sqlite3ViewGetColumnNames: the module's constructor fails.
            None => {
                // Every unconnected virtual table records why.
                return Err(super::vtab::unconnected_vtab_error(p, i_db, &obj.name)
                    .unwrap_or_else(|| super::internal_error("DROP of a virtual table")));
            }
        }
    } else {
        None
    };
    // The authorizer.
    let z_db = String::from(p.db_name(i_db));
    let code = match (is_view, i_db == 1) {
        (true, true) => action::DROP_TEMP_VIEW,
        (true, false) => action::DROP_VIEW,
        _ if vtab.is_some() => action::DROP_VTABLE,
        (false, true) => action::DROP_TEMP_TABLE,
        (false, false) => action::DROP_TABLE,
    };
    let z_arg2 = vtab
        .as_ref()
        .filter(|_| !is_view)
        .and_then(|t| t.vtab.as_ref())
        .map(|v| v.z_mod_name.clone());
    if !auth_check(
        p,
        action::DELETE,
        Some(schema_table_name(i_db)),
        None,
        Some(&z_db),
    )? || !auth_check(p, code, Some(&obj.name), z_arg2.as_deref(), Some(&z_db))?
        || !auth_check(p, action::DELETE, Some(&obj.name), None, Some(&z_db))?
    {
        return Ok(());
    }
    // tableMayNotBeDropped
    let z = obj.name.as_bytes();
    if z.len() >= 7
        && z[..7].eq_ignore_ascii_case(b"sqlite_")
        && !(z.len() >= 11 && z[7..11].eq_ignore_ascii_case(b"stat"))
        && !(z.len() >= 17 && z[7..17].eq_ignore_ascii_case(b"parameters"))
    {
        return Err(Error::Error(format!(
            "table {} may not be dropped",
            obj.name
        )));
    }
    let obj_is_view = obj.obj_type == ObjectType::View;
    if is_view && !obj_is_view {
        return Err(Error::Error(format!(
            "use DROP TABLE to delete table {}",
            obj.name
        )));
    }
    if !is_view && obj_is_view {
        return Err(Error::Error(format!(
            "use DROP VIEW to delete view {}",
            obj.name
        )));
    }
    let tab = if is_view || vtab.is_some() {
        None
    } else {
        // The table as sqlite3InitCallback builds it (tables with
        // triggers are absent from the VM schema, so rebuild it here).
        // A table row whose definition does not build: SQLite refuses to
        // load such a schema at all.
        let not_modelled = || Error::Corrupt(format!("malformed database schema ({})", obj.name));
        let sql = obj.sql.as_deref().ok_or_else(not_modelled)?;
        let t = match crate::sql::parse_one(sql) {
            Ok(Statement::CreateTable(ct)) => {
                crate::vm::schema::start_table(&ct, obj.rootpage).ok_or_else(not_modelled)?
            }
            _ => return Err(not_modelled()),
        };
        Some(t)
    };
    p.begin_write_operation(true, i_db);
    if !is_view {
        sqlite3_clear_stat_tables(p, i_db, "tbl", &obj.name)?;
        if vtab.is_none()
            && let Some(t) = &tab
        {
            sqlite3_fk_drop_table(p, d, i_db, t)?;
        }
    }
    // sqlite3CodeDropTable
    p.begin_write_operation(true, i_db);
    if vtab.is_some() {
        p.v.add_op0(OP_VBegin);
    }
    for (i_trig_db, z_trig) in trigger_list_objs(p, i_db, &obj.name)? {
        sqlite3_drop_trigger_ptr(p, i_trig_db, &z_trig, Some(&obj.name))?;
    }
    if tab
        .as_ref()
        .is_some_and(|t| t.tab_flags & crate::vm::schema::TF_AUTOINCREMENT != 0)
    {
        let sql = format!(
            "DELETE FROM {}.sqlite_sequence WHERE name={}",
            db_prefix(p, i_db),
            quote_q(Some(&obj.name))
        );
        sqlite3_nested_parse(p, &sql)?;
    }
    let sql = format!(
        "DELETE FROM {}.sqlite_master WHERE tbl_name={} and type!='trigger'",
        db_prefix(p, i_db),
        quote_q(Some(&obj.name))
    );
    sqlite3_nested_parse(p, &sql)?;
    if tab.is_some() {
        let idx_roots: Vec<u32> = db_objects(p, i_db)
            .iter()
            .filter(|o| {
                o.obj_type == ObjectType::Index && o.tbl_name.eq_ignore_ascii_case(&obj.name)
            })
            .map(|o| o.rootpage)
            .collect();
        destroy_table(p, i_db, obj.rootpage, &idx_roots)?;
    }
    if let Some(vt) = vtab.as_ref().and_then(|t| t.vtab.as_ref()) {
        p.v.add_op4(
            OP_VDestroy,
            i_db,
            0,
            0,
            P4::Dynamic(obj.name.as_bytes().to_vec()),
        );
        p.may_abort();
        super::vtab::sqlite3_vtab_note_destroy(p, vt);
    }
    p.v.add_op4(
        OP_DropTable,
        i_db,
        0,
        0,
        P4::Dynamic(obj.name.as_bytes().to_vec()),
    );
    sqlite3_change_cookie(p, i_db);
    Ok(())
}

/// `%S` of the single FROM term of a `DROP` statement: `db.name` when
/// qualified.
fn src_name(d: &ast::Drop) -> String {
    match &d.schema {
        Some(z) => format!("{z}.{}", d.name),
        None => d.name.clone(),
    }
}

/// `DROP INDEX` (`sqlite3DropIndex`).
pub fn sqlite3_drop_index(p: &mut Parse, d: &ast::Drop) -> Result<()> {
    let Some((i_db, obj)) = locate_index_obj(p, d.schema.as_deref(), &d.name) else {
        if !d.if_exists {
            return Err(Error::Error(format!("no such index: {}", src_name(d))));
        }
        code_drop_missing(p, d.schema.as_deref());
        return Ok(());
    };
    let obj = obj.clone();
    // An index of a UNIQUE / PRIMARY KEY constraint cannot be dropped.
    if obj.sql.is_none() {
        return Err(Error::Error(String::from(
            "index associated with UNIQUE or PRIMARY KEY constraint cannot be dropped",
        )));
    }
    let z_db = String::from(p.db_name(i_db));
    let code = if i_db == 1 {
        action::DROP_TEMP_INDEX
    } else {
        action::DROP_INDEX
    };
    if !auth_check(
        p,
        action::DELETE,
        Some(schema_table_name(i_db)),
        None,
        Some(&z_db),
    )? || !auth_check(p, code, Some(&obj.name), Some(&obj.tbl_name), Some(&z_db))?
    {
        return Ok(());
    }
    p.begin_write_operation(true, i_db);
    let sql = format!(
        "DELETE FROM {}.sqlite_master WHERE name={} AND type='index'",
        db_prefix(p, i_db),
        quote_q(Some(&obj.name))
    );
    sqlite3_nested_parse(p, &sql)?;
    sqlite3_clear_stat_tables(p, i_db, "idx", &obj.name)?;
    destroy_root_page(p, obj.rootpage, i_db)?;
    sqlite3_change_cookie(p, i_db);
    p.v.add_op4(
        OP_DropIndex,
        i_db,
        0,
        0,
        P4::Dynamic(obj.name.as_bytes().to_vec()),
    );
    Ok(())
}

/// `DROP TRIGGER` (`sqlite3DropTrigger` + `sqlite3DropTriggerPtr`).
pub fn sqlite3_drop_trigger(p: &mut Parse, d: &ast::Drop) -> Result<()> {
    let found = p
        .db_search_order(d.schema.as_deref())
        .into_iter()
        .find_map(|i| find_trigger_obj_in(p, i, &d.name).map(|o| (i, o.clone())));
    let Some((i_db, obj)) = found else {
        if !d.if_exists {
            return Err(Error::Error(format!("no such trigger: {}", src_name(d))));
        }
        sqlite3_code_verify_named_schema(p, d.schema.as_deref());
        return Ok(());
    };
    // tableOfTrigger: the table the trigger fires on, when it exists.
    let table = trigger_tab_db_obj(p, i_db, &obj)
        .and_then(|t| find_table_obj_in(p, t, &obj.tbl_name))
        .map(|o| o.name.clone());
    sqlite3_drop_trigger_ptr(p, i_db, &obj.name, table.as_deref())
}

/// `sqlite3DropTriggerPtr`: drop trigger `z_name` of database `i_db`,
/// which fires on table `z_table` (`tableOfTrigger`; `None` for an orphan,
/// which is not authorized).
fn sqlite3_drop_trigger_ptr(
    p: &mut Parse,
    i_db: i32,
    z_name: &str,
    z_table: Option<&str>,
) -> Result<()> {
    if let Some(z_table) = z_table {
        let z_db = String::from(p.db_name(i_db));
        let code = if i_db == 1 {
            action::DROP_TEMP_TRIGGER
        } else {
            action::DROP_TRIGGER
        };
        if !auth_check(p, code, Some(z_name), Some(z_table), Some(&z_db))?
            || !auth_check(
                p,
                action::DELETE,
                Some(schema_table_name(i_db)),
                None,
                Some(&z_db),
            )?
        {
            return Ok(());
        }
    }
    let sql = format!(
        "DELETE FROM {}.sqlite_master WHERE name={} AND type='trigger'",
        db_prefix(p, i_db),
        quote_q(Some(z_name))
    );
    sqlite3_nested_parse(p, &sql)?;
    sqlite3_change_cookie(p, i_db);
    p.v.add_op4(
        OP_DropTrigger,
        i_db,
        0,
        0,
        P4::Dynamic(z_name.as_bytes().to_vec()),
    );
    Ok(())
}

/// Whether a trigger step is a shape whose trigger.c checks are ported:
/// `near "X": syntax error` at the first keyword of `kws` at parenthesis
/// depth 0 of the trigger step spanning `span` of `z` (the parser stops
/// there; `None` when it cannot be located).
fn step_syntax_error(z: &str, span: (usize, usize), kws: &[&str]) -> Option<Error> {
    let toks = crate::sql::token::tokenize(z).ok()?;
    let mut depth = 0i32;
    for t in toks
        .iter()
        .filter(|t| t.start >= span.0 && t.start < span.1)
    {
        match &t.token {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Word(w) if depth == 0 && kws.iter().any(|k| w.eq_ignore_ascii_case(k)) => {
                return Some(Error::ParseAt(
                    format!("near \"{}\": syntax error", &z[t.start..t.end]),
                    t.start,
                ));
            }
            _ => {}
        }
    }
    None
}

/// The errors the parser raises inside a trigger body (parse.y
/// `trigger_cmd`, `tridxby`, `sqlite3AddReturning`, `triggerStepAllocate`),
/// for the first offending step: a `WITH` before an INSERT / UPDATE /
/// DELETE, `DEFAULT VALUES`, `INDEXED BY` / `NOT INDEXED`, `RETURNING`,
/// `ORDER BY` / `LIMIT` on UPDATE / DELETE, and (outside TEMP) a qualified
/// target. `Unsupported` for a body error this port does not locate.
fn trigger_body_error(p: &Parse, ct: &ast::CreateTrigger, temp: bool) -> Result<Option<Error>> {
    let z = z_sql(p)?;
    let spans = crate::vm::schema::trigger_step_spans(z);
    // A body error this port does not place: the parser's message (the
    // parser records every body error it accepts the statement with).
    let parser_error = if temp {
        ct.body_error_temp.as_deref()
    } else {
        ct.body_error.as_deref()
    };
    let unlocated = || match parser_error {
        Some(m) => Error::Parse(String::from(m)),
        None => super::internal_error("trigger body error not located"),
    };
    const QUALIFIED: &str = "qualified table names are not allowed on INSERT, UPDATE, and DELETE \
                             statements within triggers";
    const VERBS: &[&str] = &["insert", "replace", "update", "delete"];
    for (k, s) in ct.body.iter().enumerate() {
        let span = spans.get(k).copied();
        let near = |kws: &[&str]| -> Result<Error> {
            span.and_then(|sp| step_syntax_error(z, sp, kws))
                .ok_or_else(unlocated)
        };
        let idx_msg = |h: &Option<ast::IndexHint>| {
            h.as_ref().map(|h| {
                let what = match h {
                    ast::IndexHint::NotIndexed => "NOT INDEXED",
                    ast::IndexHint::IndexedBy(_) => "INDEXED BY",
                };
                Error::Error(format!(
                    "the {what} clause is not allowed on UPDATE or DELETE statements within \
                     triggers"
                ))
            })
        };
        let err = match s {
            Statement::Insert(i) => {
                if !i.ctes.is_empty() {
                    Some(near(VERBS)?)
                } else if matches!(i.source, ast::InsertSource::DefaultValues) {
                    Some(near(&["default"])?)
                } else if !i.returning.is_empty() {
                    Some(Error::Error(String::from(
                        "cannot use RETURNING in a trigger",
                    )))
                } else if i.schema.is_some() && !temp {
                    Some(Error::Error(String::from(QUALIFIED)))
                } else {
                    None
                }
            }
            Statement::Update(u) => {
                if !u.ctes.is_empty() {
                    Some(near(VERBS)?)
                } else if let Some(e) = idx_msg(&u.index_hint) {
                    Some(e)
                } else if !u.returning.is_empty() {
                    Some(near(&["returning"])?)
                } else if !u.order_by.is_empty() || u.limit.is_some() {
                    Some(near(&["order", "limit"])?)
                } else if u.schema.is_some() && !temp {
                    Some(Error::Error(String::from(QUALIFIED)))
                } else {
                    None
                }
            }
            Statement::Delete(d) => {
                // `tridxby` is reduced at the token after it, when that
                // token may follow it (WHERE, the step's end): RETURNING,
                // ORDER or LIMIT right after it is a syntax error first.
                let hint_unreduced = d.index_hint.is_some()
                    && d.where_clause.is_none()
                    && (!d.returning.is_empty() || !d.order_by.is_empty() || d.limit.is_some());
                if !d.ctes.is_empty() {
                    Some(near(VERBS)?)
                } else if hint_unreduced {
                    Some(near(&["returning", "order", "limit"])?)
                } else if let Some(e) = idx_msg(&d.index_hint) {
                    Some(e)
                } else if !d.returning.is_empty() {
                    Some(near(&["returning"])?)
                } else if !d.order_by.is_empty() || d.limit.is_some() {
                    Some(near(&["order", "limit"])?)
                } else if d.schema.is_some() && !temp {
                    Some(Error::Error(String::from(QUALIFIED)))
                } else {
                    None
                }
            }
            Statement::Select(_) => None,
            // parse.y's trigger_cmd: no other statement may start a step;
            // the parser stops at its first token.
            _ => {
                let sp = span.ok_or_else(unlocated)?;
                let tok = crate::sql::token::tokenize(&z[sp.0..sp.1])
                    .ok()
                    .and_then(|t| t.first().map(|t| (t.start, t.end)))
                    .ok_or_else(unlocated)?;
                Some(Error::ParseAt(
                    format!("near \"{}\": syntax error", &z[sp.0 + tok.0..sp.0 + tok.1]),
                    sp.0 + tok.0,
                ))
            }
        };
        if err.is_some() {
            return Ok(err);
        }
    }
    let body_error = if temp {
        &ct.body_error_temp
    } else {
        &ct.body_error
    };
    if ct.body.is_empty() {
        // `BEGIN END`: the parser expects a step at END.
        let toks = crate::sql::token::tokenize(z).map_err(|_| unlocated())?;
        let begin = toks
            .iter()
            .position(|t| matches!(&t.token, Token::Word(w) if w.eq_ignore_ascii_case("begin")))
            .ok_or_else(unlocated)?;
        let t = toks.get(begin + 1).ok_or_else(unlocated)?;
        return Ok(Some(Error::ParseAt(
            format!("near \"{}\": syntax error", &z[t.start..t.end]),
            t.start,
        )));
    }
    if body_error.is_some() {
        return Err(unlocated());
    }
    Ok(None)
}

/// `CREATE TRIGGER` (`sqlite3BeginTrigger` + `sqlite3FinishTrigger`): the
/// `sqlite_schema` row only; the trigger program is compiled when a
/// statement fires it.
pub fn sqlite3_create_trigger(p: &mut Parse, ct: &ast::CreateTrigger) -> Result<()> {
    // sqlite3BeginTrigger: the database of the trigger.
    let is_temp = temp_keyword(p);
    let name_tok = super::attach::create_name_token(z_sql(p)?, "trigger");
    if is_temp {
        // The name token is followed by `.` when qualified.
        let qualified = crate::sql::token::tokenize(z_sql(p)?)
            .ok()
            .zip(name_tok.as_ref())
            .is_some_and(|(toks, (_, ofs))| {
                toks.iter()
                    .position(|t| t.start == *ofs)
                    .and_then(|i| toks.get(i + 1))
                    .is_some_and(|t| t.token == Token::Dot)
            });
        if qualified {
            return Err(Error::Error(String::from(
                "temporary trigger may not have qualified name",
            )));
        }
    }
    let mut i_db = if is_temp {
        1
    } else {
        two_part_name(p, ct.schema.as_deref())?
    };
    // The `ON db.table` qualifier.
    let z_tab_db = z_sql(p).ok().and_then(crate::vm::schema::trigger_table_db);
    // sqlite3SrcListLookup: an unqualified trigger on a TEMP table is TEMP's.
    let found = locate_table_obj(p, z_tab_db.as_deref(), &ct.table).map(|(i, _)| i);
    if ct.schema.is_none() && found == Some(1) {
        i_db = 1;
    }
    let (z_name_raw, name_ofs) = name_tok.unwrap_or_else(|| (ct.name.clone(), usize::MAX));
    let name_ofs = z_sql_at(p, name_ofs);
    // sqlite3FixSrcList: outside TEMP the table must be in the trigger's
    // database.
    if i_db != 1
        && let Some(z) = z_tab_db.as_deref()
        && p.find_db_name(z) != Some(i_db)
    {
        return Err(Error::ErrorAt(
            format!("trigger {z_name_raw} cannot reference objects in database {z}"),
            name_ofs,
        ));
    }
    // sqlite3SrcListLookup (fixed to the trigger's database outside TEMP).
    let (z_look_db, tab_db) = if i_db == 1 {
        (z_tab_db.clone(), found)
    } else {
        (
            Some(String::from(p.db_name(i_db))),
            find_table_obj_in(p, i_db, &ct.table).map(|_| i_db),
        )
    };
    let schema_tab = tab_db
        .is_none()
        .then(|| super::build::schema_table_db(p, z_look_db.as_deref(), &ct.table))
        .flatten();
    let target = match tab_db {
        Some(i) => find_table_obj_in(p, i, &ct.table).cloned(),
        None => None,
    };
    if target.is_none() && schema_tab.is_none() {
        return Err(Error::Error(match &z_look_db {
            Some(d) => format!("no such table: {d}.{}", ct.table),
            None => format!("no such table: {}", ct.table),
        }));
    }
    let i_tab_db = tab_db.or(schema_tab).unwrap_or(i_db);
    if target.as_ref().is_some_and(|t| {
        t.sql
            .as_deref()
            .is_some_and(|z| z.len() >= 14 && z[..14].eq_ignore_ascii_case("create virtual"))
    }) {
        return Err(Error::Error(String::from(
            "cannot create triggers on virtual tables",
        )));
    }
    check_object_name(&ct.name)?;
    if find_trigger_obj_in(p, i_db, &ct.name).is_some() {
        if !ct.if_not_exists {
            return Err(Error::ErrorAt(
                format!("trigger {z_name_raw} already exists"),
                name_ofs,
            ));
        }
        raise_deferred(&ct.deferred_error)?;
        p.code_verify_schema(i_db);
        return Ok(());
    }
    let Some(target) = target else {
        return Err(Error::Error(String::from(
            "cannot create trigger on system table",
        )));
    };
    if target.name.len() >= 7 && target.name.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return Err(Error::Error(String::from(
            "cannot create trigger on system table",
        )));
    }
    let is_view = target.obj_type == ObjectType::View;
    let instead = ct.timing == ast::TriggerTiming::InsteadOf;
    // `%S` of the ON table: sqlite3FixSrcList drops its database qualifier
    // outside TEMP.
    let tab_name = match &z_tab_db {
        Some(d) if i_db == 1 => format!("{d}.{}", ct.table),
        _ => ct.table.clone(),
    };
    if is_view && !instead {
        let when = if ct.timing == ast::TriggerTiming::Before {
            "BEFORE"
        } else {
            "AFTER"
        };
        return Err(Error::Error(format!(
            "cannot create {when} trigger on view: {tab_name}"
        )));
    }
    if !is_view && instead {
        return Err(Error::Error(format!(
            "cannot create INSTEAD OF trigger on table: {tab_name}"
        )));
    }
    // The authorizer.
    let z_db = String::from(p.db_name(i_tab_db));
    let z_db_trig = if is_temp {
        String::from(p.db_name(1))
    } else {
        z_db.clone()
    };
    let code = if i_tab_db == 1 || is_temp {
        action::CREATE_TEMP_TRIGGER
    } else {
        action::CREATE_TRIGGER
    };
    if !auth_check(
        p,
        code,
        Some(&ct.name),
        Some(&target.name),
        Some(&z_db_trig),
    )? || !auth_check(
        p,
        action::INSERT,
        Some(schema_table_name(i_tab_db)),
        None,
        Some(&z_db),
    )? {
        return raise_deferred(&ct.deferred_error);
    }
    // The trigger body's parse: the first error in source order, a
    // recorded step error before the deferred one.
    let recorded = if i_db == 1 {
        &ct.body_error_temp
    } else {
        &ct.body_error
    };
    if recorded.is_none() {
        raise_deferred(&ct.deferred_error)?;
    }
    if let Some(e) = trigger_body_error(p, ct, i_db == 1)? {
        return Err(e);
    }
    raise_deferred(&ct.deferred_error)?;
    // sqlite3FinishTrigger: SQLITE_LIMIT_TRIGGER_STEPS, then
    // sqlite3FixTriggerStep / sqlite3FixExpr.
    if ct.body.len() > usize::try_from(p.ddl.trigger_steps_limit).unwrap_or(0) {
        return Err(Error::Error(format!(
            "trigger \"{}\" contains too many steps",
            quote_w(&ct.name)
        )));
    }
    let names = db_names(p);
    let fixer = super::attach::DbFixer::new(&names, i_db, "trigger", &ct.name);
    let err = ct
        .body
        .iter()
        .find_map(|s| fixer.fix_trigger_step(s))
        .or_else(|| ct.when.as_ref().and_then(|w| fixer.fix_expr(w)));
    if let Some(msg) = err {
        return Err(Error::ErrorAt(msg, usize::MAX));
    }
    p.begin_write_operation(false, i_db);
    let z_all = name_to_end(z_sql(p)?, "trigger")?;
    stored_sql_parses(p, &ct.name, &format!("CREATE TRIGGER {z_all}"))?;
    let sql = format!(
        "INSERT INTO {}.sqlite_master VALUES('trigger',{},{},0,'CREATE TRIGGER {}')",
        db_prefix(p, i_db),
        quote_q(Some(&ct.name)),
        quote_q(Some(&ct.table)),
        z_all.replace('\'', "''")
    );
    sqlite3_nested_parse(p, &sql)?;
    sqlite3_change_cookie(p, i_db);
    sqlite3_vdbe_add_parse_schema_op(
        p,
        i_db,
        format!("type='trigger' AND name='{}'", ct.name.replace('\'', "''")),
        0,
    );
    Ok(())
}

/// `REINDEX` (`sqlite3Reindex`): every index matching the target is
/// rebuilt, the databases and their tables visited in `tblHash` order.
pub fn sqlite3_reindex(p: &mut Parse, schema: Option<&str>, name: Option<&str>) -> Result<()> {
    use super::pragma::{HashTab, tbl_hash};
    let all = name.is_none();
    let z = name.unwrap_or("");
    // sqlite3TwoPartName
    let i_re_db = match schema {
        None => None,
        Some(d) => match p.find_db_name(d) {
            Some(i) => Some(i),
            None => return Err(unknown_database(p, d, 1)),
        },
    };
    let z_db = i_re_db.map(|i| String::from(p.db_name(i)));
    let mut b_match = all;
    let mut is_expr_idx = false;
    let mut z_coll = None;
    let mut re_tab: Option<(i32, String)> = None;
    let mut re_index: Option<(i32, String)> = None;
    if !all {
        if z_db.is_none() && z.eq_ignore_ascii_case("expressions") {
            is_expr_idx = true;
            b_match = true;
        }
        if z_db.is_none() && p.locate_coll_seq(z).is_some() {
            z_coll = Some(z);
            b_match = true;
        }
        if z_coll.is_none() {
            // sqlite3FindTable / sqlite3FindIndex (TEMP, main, then the
            // attached databases, unless one is named).
            let order = p.db_search_order(z_db.as_deref());
            for &i in &order {
                if re_tab.is_none()
                    && let Some(o) = find_table_obj_in(p, i, z)
                {
                    re_tab = Some((i, o.name.clone()));
                }
            }
            for &i in &order {
                if re_index.is_none()
                    && let Some(o) = find_index_obj_in(p, i, z)
                {
                    re_index = Some((i, o.name.clone()));
                }
            }
            // The catalog tables (no indexes to rebuild).
            if re_tab.is_none() && super::build::schema_table_db(p, z_db.as_deref(), z).is_some() {
                b_match = true;
            }
            b_match |= re_tab.is_some() || re_index.is_some();
        }
    }
    if !b_match {
        p.error_msg(String::from(
            "unable to identify the object to be reindexed",
        ));
        return Ok(());
    }
    let same = |o: &Option<(i32, String)>, i: i32, n: &str| {
        o.as_ref()
            .is_some_and(|(d, z)| *d == i && z.eq_ignore_ascii_case(n))
    };
    for i_db in 0..p.n_db() {
        if i_re_db.is_some_and(|r| r != i_db) {
            continue;
        }
        for t in tbl_hash(p, i_db)? {
            let HashTab::Table(tab) = t else { continue };
            for ix in tab.p_index.clone() {
                if all
                    || same(&re_tab, i_db, &tab.name)
                    || same(&re_index, i_db, &ix.name)
                    || (is_expr_idx && ix.b_has_expr)
                    || z_coll.is_some_and(|c| {
                        (0..ix.n_column as usize).any(|k| ix.coll_name(k).eq_ignore_ascii_case(c))
                    })
                {
                    p.begin_write_operation(false, i_db);
                    sqlite3_refill_index(p, &tab, &ix, -1)?;
                }
            }
        }
    }
    Ok(())
}

/// `identPut`: `z` as written into a generated `CREATE TABLE`, quoted when
/// it is not a plain identifier (or is a keyword).
fn ident_put(out: &mut String, z: &str) {
    let plain = z.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
    let need_quote = z.is_empty()
        || z.as_bytes()[0].is_ascii_digit()
        || !plain
        || crate::sql::print::is_keyword(z);
    if need_quote {
        out.push('"');
    }
    for c in z.chars() {
        out.push(c);
        if c == '"' {
            out.push('"');
        }
    }
    if need_quote {
        out.push('"');
    }
}

/// `createTableStmt`: the `CREATE TABLE` text of a table made by
/// `CREATE TABLE … AS SELECT` (column names and affinity type names).
fn create_table_stmt(z_name: &str, cols: &[crate::vm::schema::Column]) -> String {
    // identLength: the length of the quoted identifier (+1 for its NUL).
    let ident_length = |z: &str| {
        let mut n = 0usize;
        for c in z.bytes() {
            n += 1;
            if c == b'"' {
                n += 1;
            }
        }
        n + 2
    };
    let mut n: usize = cols.iter().map(|c| ident_length(&c.name) + 5).sum();
    n += ident_length(z_name);
    let (mut sep, sep2, end) = if n < 50 {
        ("", ",", ")")
    } else {
        ("\n  ", ",\n  ", "\n)")
    };
    let mut z = String::from("CREATE TABLE ");
    ident_put(&mut z, z_name);
    z.push('(');
    for c in cols {
        z.push_str(sep);
        sep = sep2;
        ident_put(&mut z, &c.name);
        z.push_str(match c.affinity {
            SQLITE_AFF_TEXT => " TEXT",
            SQLITE_AFF_NUMERIC | SQLITE_AFF_FLEXNUM => " NUM",
            SQLITE_AFF_INTEGER => " INT",
            SQLITE_AFF_REAL => " REAL",
            _ => "",
        });
    }
    z.push_str(end);
    z
}

/// The `pSelect` block of `sqlite3EndTable`: fill the new table from a
/// co-routine running the SELECT, and return the generated `CREATE TABLE`
/// text.
fn sqlite3_end_table_as_select(
    p: &mut Parse,
    i_db: i32,
    z_name: &str,
    mut sel: super::tree::Select,
) -> Result<String> {
    use super::select::{SRT_Coroutine, sqlite3_select, sqlite3_select_dest_init};
    let i_csr = p.n_tab;
    p.n_tab += 1;
    let reg_yield = p.alloc_mem();
    let reg_rec = p.alloc_mem();
    let reg_rowid = p.alloc_mem();
    p.may_abort();
    p.v.add_op3(OP_OpenWrite, i_csr, p.ddl.reg_root, i_db);
    p.v.change_p5(OPFLAG_P2ISREG);
    let addr_top = p.v.current_addr() + 1;
    p.v.add_op3(OP_InitCoroutine, reg_yield, 0, addr_top);
    // sqlite3ResultSetOfSelect(pParse, pSelect, SQLITE_AFF_BLOB)
    super::select::sqlite3_select_prep_tree(p, &mut sel)?;
    let mut left = &sel;
    while let Some(prior) = &left.p_prior {
        left = prior;
    }
    let cols = super::subquery::sqlite3_columns_from_expr_list(&left.p_e_list);
    let mut tab = super::subquery::ephemeral_table(String::from(z_name), cols, 0);
    super::subquery::sqlite3_subquery_column_types(p, &mut tab, &sel, SQLITE_AFF_BLOB)?;
    let tab = Rc::new(tab);
    let mut dest = sqlite3_select_dest_init(SRT_Coroutine, reg_yield);
    sqlite3_select(p, &mut sel, &mut dest)?;
    p.end_coroutine(reg_yield);
    p.v.jump_here(addr_top - 1);
    let addr_ins_loop = p.v.add_op1(OP_Yield, dest.i_sd_parm);
    p.v.add_op3(OP_MakeRecord, dest.i_sdst, dest.n_sdst, reg_rec);
    super::insert::sqlite3_table_affinity(p, &tab, 0);
    p.v.add_op2(OP_NewRowid, i_csr, reg_rowid);
    p.v.add_op3(OP_Insert, i_csr, reg_rec, reg_rowid);
    p.v.goto(addr_ins_loop);
    p.v.jump_here(addr_ins_loop);
    p.v.add_op1(OP_Close, i_csr);
    Ok(create_table_stmt(z_name, &tab.a_col))
}
