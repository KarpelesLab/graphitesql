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
//! build.c validates a definition while it compiles it. The checks not
//! ported yet are guarded by shape filters that return
//! [`Error::Unsupported`], so the legacy engine runs (and reports errors
//! for) every statement whose validation is not reproduced here.

use super::Parse;
use super::auth::{action, auth_check};
use super::txn::{self, SAVEPOINT_BEGIN, SAVEPOINT_RELEASE, SAVEPOINT_ROLLBACK};
use super::vacuum;
use crate::error::{Error, Result};
use crate::schema::{ObjectType, SchemaObject};
use crate::sql::ast::{self, ColumnConstraint, Statement, TableConstraint};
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
/// `SQLITE_MAX_COLUMN`.
const SQLITE_MAX_COLUMN: usize = 2000;

/// The DDL compilers' share of `Parse` and of the connection (`db`).
#[derive(Debug, Clone)]
pub struct DdlParse {
    /// The text of the statement being compiled (from its first token, no
    /// trailing `;`): `CREATE` statements store a slice of it in
    /// `sqlite_schema.sql` (`sNameToken` … `sLastToken`).
    pub z_sql: Option<String>,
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
}

impl Default for DdlParse {
    fn default() -> DdlParse {
        DdlParse {
            z_sql: None,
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
        }
    }
}

/// Compile a statement that is neither a query nor DML (the remaining
/// actions of parse.y).
pub fn sqlite3_prepare_ddl(p: &mut Parse, stmt: &Statement) -> Result<()> {
    // The DDL compilers read the catalog and connection facts of the DDL
    // context (`vm_route_ddl` fills it in); without it, decline.
    if p.ddl.z_sql.is_none() {
        return Err(Error::Unsupported("vm: DDL without its context"));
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
        Statement::Attach { file, name } => super::attach::sqlite3_attach(p, file, name)?,
        Statement::Detach(name) => super::attach::sqlite3_detach(p, name)?,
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
        _ => return Err(Error::Unsupported("vm: statement kind not ported")),
    }
    Ok(())
}

/// The statement text the `CREATE` compilers slice from.
pub(super) fn z_sql(p: &Parse) -> Result<&str> {
    p.ddl
        .z_sql
        .as_deref()
        .ok_or(Error::Unsupported("vm: DDL without its statement text"))
}

/// `sNameToken` … `sLastToken`: the text from the object name that follows
/// keyword `kw` (skipping `IF NOT EXISTS` and a `schema.` qualifier) to the
/// end of the statement's last token.
pub(super) fn name_to_end(z: &str, kw: &str) -> Result<String> {
    let bad = || Error::Unsupported("vm: cannot locate the object name");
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

/// `sqlite3FindTable` (main database): a table or view named `z`.
pub(super) fn find_table_obj<'a>(p: &'a Parse, z: &str) -> Option<&'a SchemaObject> {
    find_table_obj_in(p, 0, z)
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
/// without one). An unknown database is the legacy engine's to report.
pub(super) fn two_part_name(p: &Parse, schema: Option<&str>) -> Result<i32> {
    match schema {
        None => Ok(0),
        Some(z) => p
            .find_db_name(z)
            .ok_or(Error::Unsupported("vm: unknown database")),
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
/// prefix. The error is the legacy engine's to report.
fn check_object_name(z: &str) -> Result<()> {
    if z.len() >= 7 && z.as_bytes()[..7].eq_ignore_ascii_case(b"sqlite_") {
        return Err(Error::Unsupported("vm: reserved object name"));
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

/// Only the main database is reachable from the VM.
pub(super) fn check_main_schema(schema: Option<&str>) -> Result<()> {
    match schema {
        None => Ok(()),
        Some(s) if s.eq_ignore_ascii_case("main") => Ok(()),
        Some(_) => Err(Error::Unsupported("vm: attached / temp schemas")),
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
        Statement::CreateTable(ct) => crate::vm::schema::start_table(&ct, SCHEMA_ROOT as u32)
            .ok_or(Error::Unsupported("vm: schema table")),
        _ => Err(Error::Unsupported("vm: schema table")),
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
    });
    // sNameToken / sLastToken: the nested statement's own text.
    let save_sql = p.ddl.z_sql.replace(String::from(sql));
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
        _ => Err(Error::Unsupported("vm: nested statement kind")),
    };
    p.nested -= 1;
    p.ddl.z_sql = save_sql;
    p.schema = save_schema;
    p.vars = save_vars;
    r
}

/// Reject `CREATE TABLE` shapes whose build.c checks are not ported (the
/// legacy engine then runs, and reports errors for, the statement).
fn create_table_shape_ok(ct: &ast::CreateTable) -> Result<()> {
    let unsupported = Err(Error::Unsupported("vm: CREATE TABLE shape not ported"));
    if ct.as_select.is_some() && !ct.columns.is_empty()
        || ct.without_rowid
        || ct.bad_table_option.is_some()
        || ct.columns.len() > SQLITE_MAX_COLUMN
    {
        return unsupported;
    }
    for (i, c) in ct.columns.iter().enumerate() {
        if ct.columns[..i]
            .iter()
            .any(|d| d.name.eq_ignore_ascii_case(&c.name))
        {
            return unsupported;
        }
        if ct.strict {
            let ok = c.type_name.as_deref().is_some_and(|t| {
                ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"]
                    .iter()
                    .any(|k| t.eq_ignore_ascii_case(k))
            });
            if !ok {
                return unsupported;
            }
        }
        for k in &c.constraints {
            match k {
                ColumnConstraint::PrimaryKey { .. } => {}
                ColumnConstraint::NotNull(_) | ColumnConstraint::Unique(_) => {}
                ColumnConstraint::Default(e, _) => {
                    // sqlite3ExprIsConstantOrFunction: plain literals only.
                    let lit = match e {
                        ast::Expr::Literal(_) => true,
                        ast::Expr::Unary { expr, .. } => matches!(
                            &**expr,
                            ast::Expr::Literal(ast::Literal::Integer(_) | ast::Literal::Real(_))
                        ),
                        _ => false,
                    };
                    if !lit {
                        return unsupported;
                    }
                }
                ColumnConstraint::Collate(z) => {
                    if crate::vm::schema::sqlite3_locate_coll_seq(z).is_none() {
                        return unsupported;
                    }
                }
                ColumnConstraint::Check(..)
                | ColumnConstraint::References(_)
                | ColumnConstraint::Generated { .. } => return unsupported,
            }
        }
    }
    for c in &ct.constraints {
        match c {
            TableConstraint::PrimaryKey(..) | TableConstraint::Unique(..) => {}
            TableConstraint::Check(..) | TableConstraint::ForeignKey(_) => return unsupported,
        }
    }
    Ok(())
}

/// `CREATE TABLE` (parse.y `create_table` + `create_table_args`):
/// `sqlite3StartTable`, the implied indexes of `sqlite3AddPrimaryKey` /
/// `sqlite3AddUnique` (`sqlite3CreateIndex` with no table name), and
/// `sqlite3EndTable`.
pub fn sqlite3_create_table(p: &mut Parse, ct: &ast::CreateTable) -> Result<()> {
    create_table_shape_ok(ct)?;
    // sqlite3StartTable
    let is_temp = temp_keyword(p);
    let i_db = two_part_name(p, ct.schema.as_deref())?;
    if is_temp && i_db != 1 {
        // "temporary table name must be unqualified"
        return Err(Error::Unsupported("vm: qualified TEMP table name"));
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
        return Ok(());
    }
    if find_table_obj_in(p, i_db, &ct.name).is_some() {
        if !ct.if_not_exists {
            return Err(Error::Unsupported("vm: table already exists"));
        }
        p.code_verify_schema(i_db);
        sqlite3_force_not_read_only(p);
        return Ok(());
    }
    if find_index_obj_in(p, i_db, &ct.name).is_some() {
        return Err(Error::Unsupported("vm: index of the same name"));
    }
    if let Some(select) = &ct.as_select {
        // CREATE TABLE … AS SELECT: no column list, no implied indexes.
        sqlite3_start_table_code(p, i_db, false);
        return sqlite3_end_table_code(p, i_db, &ct.name, false, "table", "", Some(select));
    }
    let mut attempts = Vec::new();
    let mut tab = crate::vm::schema::start_table_attempts(ct, 0, &mut attempts)
        .ok_or(Error::Unsupported("vm: CREATE TABLE shape not ported"))?;
    tab.i_db = i_db;
    let z_stmt = format!("CREATE TABLE {}", name_to_end(z_sql(p)?, "table")?);
    sqlite3_start_table_code(p, i_db, false);
    // The implied UNIQUE / PRIMARY KEY indexes, in the order the parser
    // met them: each is authorized (and its columns resolved) even when it
    // is merged into an earlier identical index, which emits nothing.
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
            auth_read_col(p, &tab.name, c, i_db)?;
        }
        if created {
            let (addr, _) = sqlite3_create_index_code(p, i_db, &tab, &name, None)?;
            p.v.jump_here(addr);
        }
    }
    let autoinc = tab.tab_flags & crate::vm::schema::TF_AUTOINCREMENT != 0;
    sqlite3_end_table_code(p, i_db, &tab.name, autoinc, "table", &z_stmt, None)
}

/// `sqlite3AuthReadCol` of an index column being resolved: a denied read
/// fails the statement (an ignored one only reads NULL, which an index
/// definition cannot express: the legacy engine takes it).
fn auth_read_col(p: &mut Parse, z_tab: &str, z_col: &str, i_db: i32) -> Result<()> {
    match super::auth::sqlite3_auth_read_col(p, z_tab, z_col, i_db) {
        super::auth::SQLITE_OK => Ok(()),
        super::auth::SQLITE_IGNORE => Err(Error::Unsupported("vm: ignored index column")),
        _ => Err(super::auth::auth_error(p)),
    }
}

/// The authorizer calls of resolving the expression `e` of an index on
/// `tab` (`sqlite3ResolveSelfReference`): `FUNCTION` for each call and
/// `READ` for each column, in resolution (pre-)order.
fn auth_resolve_self_ref(p: &mut Parse, tab: &Table, e: &ast::Expr) -> Result<()> {
    if p.auth.x_auth.is_none() {
        return Ok(());
    }
    let mut calls: Vec<(bool, String)> = Vec::new();
    ast::walk_shallow(e, &mut |x| match x {
        ast::Expr::Column { column, .. } => {
            if let Some(j) = tab.column_index(column) {
                calls.push((true, tab.a_col[j].name.clone()));
            }
        }
        ast::Expr::Function { name, .. } => calls.push((false, name.to_ascii_lowercase())),
        _ => {}
    });
    for (is_read, z) in calls {
        if is_read {
            auth_read_col(p, &tab.name, &z, tab.i_db)?;
        } else if !auth_check(p, action::FUNCTION, None, Some(&z), None)? {
            return Err(Error::Unsupported("vm: ignored index function"));
        }
    }
    Ok(())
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
    select: Option<&ast::Select>,
) -> Result<()> {
    p.v.add_op1(OP_Close, 0);
    let z_stmt = match select {
        Some(s) => sqlite3_end_table_as_select(p, i_db, z_name, s)?,
        None => String::from(z_stmt),
    };
    let z_stmt = z_stmt.as_str();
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

/// `CREATE [UNIQUE] INDEX` (`sqlite3CreateIndex` with a table name).
pub fn sqlite3_create_index(p: &mut Parse, ci: &ast::CreateIndex) -> Result<()> {
    let mut i_db = two_part_name(p, ci.schema.as_deref())?;
    // sqlite3HasExplicitNulls
    if ci.columns.iter().any(|t| t.nulls_first.is_some()) {
        return Err(Error::Unsupported("vm: NULLS FIRST/LAST in an index"));
    }
    // sqlite3SrcListLookup: an unqualified index on a TEMP table is TEMP's.
    if ci.schema.is_none()
        && let Ok(super::build::Located::Table(t)) =
            super::build::sqlite3_locate_db(p, None, &ci.table)
        && t.i_db == 1
    {
        i_db = 1;
    }
    // sqlite3FixSrcList + sqlite3LocateTableItem: the table must be in
    // database `i_db`; views, virtual tables and unknown tables are the
    // legacy engine's to report.
    let tab = match p.db_schema(i_db).find_table(&ci.table) {
        Some(t) => Rc::clone(t),
        None => return Err(Error::Unsupported("vm: CREATE INDEX target not modelled")),
    };
    // "table %s may not be indexed"
    check_object_name(&tab.name)?;
    check_object_name(&ci.name)?;
    if find_table_obj_in(p, i_db, &ci.name).is_some() {
        return Err(Error::Unsupported(
            "vm: there is already a table of that name",
        ));
    }
    if find_index_obj_in(p, i_db, &ci.name).is_some() {
        if !ci.if_not_exists {
            return Err(Error::Unsupported("vm: index already exists"));
        }
        p.code_verify_schema(i_db);
        sqlite3_force_not_read_only(p);
        return Ok(());
    }
    for t in &ci.columns {
        // `the "." operator prohibited in index expressions`
        // (sqlite3ResolveNotValid) is the legacy engine's to report.
        let mut dotted = false;
        ast::walk_shallow(&t.expr, &mut |e| {
            dotted |= matches!(e, ast::Expr::Column { table: Some(_), .. });
        });
        if dotted {
            return Err(Error::Unsupported("vm: qualified column in an index"));
        }
        if let ast::Expr::Collate { collation, .. } = &t.expr
            && crate::vm::schema::sqlite3_locate_coll_seq(collation).is_none()
        {
            return Err(Error::Unsupported("vm: unknown collation"));
        }
    }
    let ix = crate::vm::schema::create_index_from_ast(&tab, ci, 0)
        .ok_or(Error::Unsupported("vm: CREATE INDEX shape not ported"))?;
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
    if let Some(w) = &ci.where_clause {
        auth_resolve_self_ref(p, &tab, w)?;
    }
    for t in &ci.columns {
        auth_resolve_self_ref(p, &tab, &t.expr)?;
    }
    // VM-parity-tails: "… prohibited in index expressions" and the like.
    // The WHERE clause's error does not stop the terms' resolution (whose
    // error then wins); the first term in error does.
    let mut err = None;
    if let Some(w) = &ci.where_clause
        && let Err(e) = super::resolve::check_index_self_ref(p, &tab, w, super::resolve::NC_PartIdx)
    {
        err = Some((e, p.z_err_msg.take(), p.err_offset));
    }
    for t in &ci.columns {
        if let Err(e) =
            super::resolve::check_index_self_ref(p, &tab, &t.expr, super::resolve::NC_IdxExpr)
        {
            err = Some((e, p.z_err_msg.take(), p.err_offset));
            break;
        }
    }
    if let Some((e, msg, off)) = err {
        p.z_err_msg = msg;
        p.err_offset = off;
        return Err(e);
    }
    let z_stmt = format!(
        "CREATE{} INDEX {}",
        if ci.unique { " UNIQUE" } else { "" },
        name_to_end(z_sql(p)?, "index")?
    );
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
    let key = Rc::new(sqlite3_key_info_of_index(ix)?);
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
        return Err(Error::Unsupported("vm: qualified TEMP view name"));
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
        return Ok(());
    }
    if find_table_obj_in(p, i_db, &cv.name).is_some() {
        if !cv.if_not_exists {
            return Err(Error::Unsupported("vm: view already exists"));
        }
        p.code_verify_schema(i_db);
        sqlite3_force_not_read_only(p);
        return Ok(());
    }
    if find_index_obj_in(p, i_db, &cv.name).is_some() {
        return Err(Error::Unsupported("vm: index of the same name"));
    }
    // sqlite3FixSelect: a view outside TEMP references its own database only.
    let (name, ofs) = super::attach::create_name_token(z_sql(p)?, "view")
        .unwrap_or_else(|| (cv.name.clone(), usize::MAX));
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
        return Err(Error::Unsupported("vm: corrupt schema"));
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
        let n_trig = temp
            .iter()
            .filter(|o| o.obj_type == ObjectType::Trigger)
            .count();
        for o in temp {
            if o.obj_type == ObjectType::Trigger
                && o.tbl_name.eq_ignore_ascii_case(z_tab)
                && trigger_tab_db_obj(p, 1, o) == Some(i_db)
            {
                out.push((1, o.name.clone()));
            }
        }
        // With five or more TEMP triggers the hash has buckets, whose order
        // this port does not reproduce.
        if out.len() > 1 && n_trig >= 5 {
            return Err(Error::Unsupported("vm: TEMP trigger hash order"));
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
    // The catalog tables are found by sqlite3LocateTable even though they
    // have no sqlite_schema row: tableMayNotBeDropped reports them.
    check_object_name(&d.name)?;
    if d.schema
        .as_deref()
        .is_some_and(|z| p.find_db_name(z).is_none())
    {
        return Err(Error::Unsupported("vm: unknown database"));
    }
    let Some((i_db, obj)) = locate_table_obj(p, d.schema.as_deref(), &d.name) else {
        if !d.if_exists {
            return Err(Error::Unsupported("vm: no such table"));
        }
        code_drop_missing(p, d.schema.as_deref());
        return Ok(());
    };
    let obj = obj.clone();
    // A virtual table: sqlite3ViewGetColumnNames connects it (only the
    // modules the VM implements).
    let vtab = if obj
        .sql
        .as_deref()
        .is_some_and(|z| z.len() >= 14 && z[..14].eq_ignore_ascii_case("create virtual"))
    {
        match p.db_schema(i_db).find_vtab(&obj.name) {
            Some(t) if !is_view => Some(Rc::clone(t)),
            _ => return Err(Error::Unsupported("vm: DROP of a virtual table")),
        }
    } else {
        None
    };
    // The authorizer.
    let z_db = String::from(p.db_name(i_db));
    let code = match (is_view, i_db == 1) {
        _ if vtab.is_some() => action::DROP_VTABLE,
        (true, true) => action::DROP_TEMP_VIEW,
        (true, false) => action::DROP_VIEW,
        (false, true) => action::DROP_TEMP_TABLE,
        (false, false) => action::DROP_TABLE,
    };
    let z_arg2 = vtab
        .as_ref()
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
    // tableMayNotBeDropped and the table/view mix-ups are the legacy
    // engine's to report.
    check_object_name(&obj.name)?;
    if (obj.obj_type == ObjectType::View) != is_view {
        return Err(Error::Unsupported("vm: DROP shape not ported"));
    }
    let tab = if is_view || vtab.is_some() {
        None
    } else {
        // The table as sqlite3InitCallback builds it (tables with
        // triggers are absent from the VM schema, so rebuild it here).
        let not_modelled = || Error::Unsupported("vm: DROP of a table not modelled");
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

/// `DROP INDEX` (`sqlite3DropIndex`).
pub fn sqlite3_drop_index(p: &mut Parse, d: &ast::Drop) -> Result<()> {
    let Some((i_db, obj)) = locate_index_obj(p, d.schema.as_deref(), &d.name) else {
        if !d.if_exists {
            return Err(Error::Unsupported("vm: no such index"));
        }
        code_drop_missing(p, d.schema.as_deref());
        return Ok(());
    };
    let obj = obj.clone();
    // An index of a UNIQUE / PRIMARY KEY constraint cannot be dropped.
    if obj.sql.is_none() {
        return Err(Error::Unsupported("vm: constraint index"));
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
            return Err(Error::Unsupported("vm: no such trigger"));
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
/// INSERT / UPDATE / DELETE / SELECT steps without a schema qualifier on
/// the target or the clauses SQLite restricts inside triggers (their
/// errors are the legacy engine's to report).
fn trigger_step_ok(s: &Statement) -> bool {
    match s {
        Statement::Insert(i) => i.ctes.is_empty() && i.schema.is_none() && i.returning.is_empty(),
        Statement::Update(u) => {
            u.ctes.is_empty()
                && u.schema.is_none()
                && u.alias.is_none()
                && u.index_hint.is_none()
                && u.order_by.is_empty()
                && u.limit.is_none()
                && u.offset.is_none()
                && u.returning.is_empty()
        }
        Statement::Delete(d) => {
            d.ctes.is_empty()
                && d.schema.is_none()
                && d.alias.is_none()
                && d.index_hint.is_none()
                && d.order_by.is_empty()
                && d.limit.is_none()
                && d.offset.is_none()
                && d.returning.is_empty()
        }
        Statement::Select(sel) => sel.ctes.is_empty(),
        _ => false,
    }
}

/// `CREATE TRIGGER` (`sqlite3BeginTrigger` + `sqlite3FinishTrigger`): the
/// `sqlite_schema` row only; the trigger program is compiled when a
/// statement fires it.
pub fn sqlite3_create_trigger(p: &mut Parse, ct: &ast::CreateTrigger) -> Result<()> {
    if ct.body_error.is_some()
        || ct.body.is_empty()
        || ct.body.len() > 100
        || !ct.body.iter().all(trigger_step_ok)
    {
        return Err(Error::Unsupported("vm: trigger shape not checked"));
    }
    // sqlite3BeginTrigger: the database of the trigger.
    let is_temp = temp_keyword(p);
    let mut i_db = two_part_name(p, ct.schema.as_deref())?;
    if is_temp && i_db != 1 {
        // "temporary trigger may not have qualified name"
        return Err(Error::Unsupported("vm: qualified TEMP trigger name"));
    }
    // The `ON db.table` qualifier (a parse error unless it names the
    // trigger's own database, or the trigger is TEMP).
    let z_tab_db = z_sql(p).ok().and_then(crate::vm::schema::trigger_table_db);
    // sqlite3SrcListLookup: an unqualified trigger on a TEMP table is TEMP's.
    let found = locate_table_obj(p, z_tab_db.as_deref(), &ct.table).map(|(i, _)| i);
    if ct.schema.is_none() && found == Some(1) {
        i_db = 1;
    }
    // sqlite3FixSrcList + sqlite3SrcListLookup: the table, in the
    // trigger's database unless the trigger is TEMP.
    let tab_db = if i_db == 1 {
        found
    } else if z_tab_db
        .as_deref()
        .is_some_and(|z| p.find_db_name(z) != Some(i_db))
    {
        None
    } else {
        find_table_obj_in(p, i_db, &ct.table).map(|_| i_db)
    };
    // Missing tables, virtual tables and shadow tables are the legacy
    // engine's to report.
    let Some(i_tab_db) = tab_db else {
        return Err(Error::Unsupported("vm: no such table"));
    };
    let target = find_table_obj_in(p, i_tab_db, &ct.table)
        .cloned()
        .ok_or(Error::Unsupported("vm: no such table"))?;
    if target
        .sql
        .as_deref()
        .is_some_and(|z| z.len() >= 14 && z[..14].eq_ignore_ascii_case("create virtual"))
    {
        return Err(Error::Unsupported("vm: trigger on a virtual table"));
    }
    check_object_name(&ct.name)?;
    if find_trigger_obj_in(p, i_db, &ct.name).is_some() {
        if !ct.if_not_exists {
            return Err(Error::Unsupported("vm: trigger already exists"));
        }
        p.code_verify_schema(i_db);
        return Ok(());
    }
    // "cannot create trigger on system table"
    check_object_name(&target.name)?;
    let is_view = target.obj_type == ObjectType::View;
    if is_view != (ct.timing == ast::TriggerTiming::InsteadOf) {
        return Err(Error::Unsupported("vm: trigger timing / target mismatch"));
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
        return Ok(());
    }
    // sqlite3FinishTrigger: SQLITE_LIMIT_TRIGGER_STEPS is checked by the
    // router; sqlite3FixTriggerStep / sqlite3FixExpr.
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
            None => {
                p.error_msg(format!("unknown database {d}"));
                return Ok(());
            }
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
        if z_db.is_none() && crate::vm::schema::sqlite3_locate_coll_seq(z).is_some() {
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
    select: &ast::Select,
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
    let mut sel = super::select::sqlite3_select_prep(p, select)?;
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
