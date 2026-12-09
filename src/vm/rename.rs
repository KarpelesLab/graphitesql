//! The schema-rewriting SQL functions of `ALTER TABLE` (alter.c):
//! `sqlite_rename_column`, `sqlite_rename_table`, `sqlite_rename_test`,
//! `sqlite_rename_quotefix` and `sqlite_drop_column`.
//!
//! Each function re-parses one `sqlite_schema.sql` text in rename mode
//! (`renameParseSql`: `crate::sql::parser::parse_rename`, which records the
//! source token of every name of the tree, the `RenameToken` list), resolves
//! the names of the object the way `sqlite3SelectPrep` /
//! `renameResolveTrigger` / `sqlite3ResolveSelfReference` do under
//! `PARSE_MODE_RENAME`, collects the tokens that name the renamed column or
//! table (the `renameColumnExprCb` / `renameTableExprCb` /
//! `renameTableSelectCb` / `renameQuotefixExprCb` walkers) and rewrites the
//! text by token position (`renameEditSql`).
//!
//! The resolution is name resolution only, as in rename mode (resolve.c
//! skips function, aggregate and window checks when `IN_RENAME_OBJECT`):
//! FROM-clause expansion (`selectExpander`: tables, views, subqueries, CTEs,
//! `*`, NATURAL / USING) followed by `lookupName` over the name contexts,
//! with the result-set aliases, ORDER BY / GROUP BY rules, trigger `new` /
//! `old` and upsert `excluded` references. Shapes this port does not model
//! (virtual tables and table-valued functions in a FROM clause, recursive
//! CTEs) make the function return [`Error::Unsupported`], which undoes the
//! statement and leaves it to the legacy engine.
//!
//! These functions are `SQLITE_FUNC_INTERNAL`: only the nested statements
//! of `ALTER TABLE` (`codegen::alter`) can call them. They run against the
//! in-memory schemas of the connection at the time of the call (every
//! database: an object of a database other than TEMP resolves its
//! unqualified names in its own database, as `sqlite3FixSrcList` fixed
//! them; a TEMP object searches TEMP, `main`, then the attached ones).

use crate::error::{Error, Result};
use crate::schema::{ObjectType, Schema};
use crate::sql::ast::{
    self, ColumnConstraint, CompoundOp, CreateIndex, CreateTable, CreateTrigger, Cte, Expr,
    FromClause, IndexHint, JoinKind, Literal, ResultColumn, Select, Statement, TableConstraint,
    TableRef, TriggerEvent, TriggerTiming, UnaryOp, UpsertAction, WindowSpec,
};
use crate::sql::parser::{RenameToken, parse_rename};
use crate::sql::token::{Token, tokenize};
use crate::value::Value;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;

/// `sqlite_rename_column(SQL,TYPE,OBJ,DB,TABLE,COL,NEWNAME,QUOTE,TEMP)`.
pub const RENAME_COLUMN: &str = "sqlite_rename_column";
/// `sqlite_rename_table(DB,TYPE,NAME,SQL,OLD,NEW,TEMP)`.
pub const RENAME_TABLE: &str = "sqlite_rename_table";
/// `sqlite_rename_test(DB,SQL,TYPE,NAME,ISTEMP,WHEN,DQS)`.
pub const RENAME_TEST: &str = "sqlite_rename_test";
/// `sqlite_drop_column(IDB,SQL,ICOL)`.
pub const DROP_COLUMN: &str = "sqlite_drop_column";
/// `sqlite_rename_quotefix(DB,SQL)`.
pub const RENAME_QUOTEFIX: &str = "sqlite_rename_quotefix";

/// `sqlite_fail(MSG,CODE)`.
pub const FAIL: &str = "sqlite_fail";

/// The `(name, nArg)` of every function of this module
/// (`sqlite3AlterFunctions`).
pub const FUNCS: [(&str, i16); 6] = [
    (RENAME_COLUMN, 9),
    (RENAME_TABLE, 7),
    (RENAME_TEST, 7),
    (DROP_COLUMN, 3),
    (RENAME_QUOTEFIX, 2),
    (FAIL, 2),
];

/// Whether `name` is one of the functions of this module.
pub fn is_rename_func(name: &str) -> bool {
    FUNCS.iter().any(|(n, _)| *n == name)
}

/// The bits of `db->flags` the functions read.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RenameFlags {
    /// `SQLITE_LegacyAlter` (`PRAGMA legacy_alter_table`).
    pub legacy_alter: bool,
    /// `SQLITE_ForeignKeys`.
    pub foreign_keys: bool,
    /// `sqlite3WritableSchema(db)`: `PRAGMA writable_schema` without
    /// `SQLITE_DBCONFIG_DEFENSIVE`.
    pub writable_schema: bool,
    /// `SQLITE_DqsDML`.
    pub dqs_dml: bool,
    /// `SQLITE_DqsDDL`.
    pub dqs_ddl: bool,
}

/// The databases the functions see (`db->aDb`): the in-memory schema of
/// each, by `iDb` (`None`: not open, a TEMP never created), and their
/// names (`zDbSName`).
#[derive(Debug)]
pub struct RenameDbs {
    schemas: Vec<Option<Rc<Schema>>>,
    names: Vec<String>,
    cat: core::cell::OnceCell<Rc<Catalog>>,
}

impl RenameDbs {
    /// The databases `schemas` (by `iDb`) named `names` (`main` and `temp`
    /// when `names` is shorter).
    pub fn new(schemas: Vec<Option<Rc<Schema>>>, names: Vec<String>) -> RenameDbs {
        RenameDbs {
            schemas,
            names,
            cat: core::cell::OnceCell::new(),
        }
    }

    fn catalog(&self) -> Rc<Catalog> {
        self.cat
            .get_or_init(|| Rc::new(build_catalog(&self.schemas, &self.names)))
            .clone()
    }
}

/// Call the function `name` with `args` (`sqlite3_context` results:
/// `Ok(value)` for a result, `Err(Error::Error(msg))` for
/// `sqlite3_result_error`).
pub fn call(name: &str, args: &[Value], dbs: &RenameDbs, flags: RenameFlags) -> Result<Value> {
    let arg = |i: usize| args.get(i).cloned().unwrap_or(Value::Null);
    if name == FAIL {
        return Err(fail_constraint_func(&arg(0), &arg(1)));
    }
    let cat = dbs.catalog();
    match name {
        RENAME_COLUMN => rename_column_func(&cat, flags, &arg),
        RENAME_TABLE => rename_table_func(&cat, flags, &arg),
        RENAME_TEST => rename_table_test(&cat, flags, &arg),
        DROP_COLUMN => drop_column_func(&cat, flags, &arg),
        RENAME_QUOTEFIX => rename_quotefix_func(&cat, flags, &arg),
        _ => Err(Error::Unsupported("vm: unknown ALTER function")),
    }
}

/// `failConstraintFunc`: the error `sqlite_fail(MSG, CODE)` raises
/// (`sqlite3_result_error` + `sqlite3_result_error_code`).
fn fail_constraint_func(msg: &Value, code: &Value) -> Error {
    let z = text(msg).unwrap_or_default();
    match int(code) {
        19 => Error::Constraint(z),
        _ => Error::Error(z),
    }
}

// ---------------------------------------------------------------------
// The schema (`sqlite3FindTable`).
// ---------------------------------------------------------------------

/// What a schema object is (`eTabType`).
#[derive(Debug, Clone)]
enum Kind {
    /// An ordinary table (`TABTYP_NORM`).
    Table,
    /// A view (`TABTYP_VIEW`) and its parsed `CREATE VIEW`.
    View(Rc<Statement>),
    /// A virtual table (`TABTYP_VTAB`): its columns are not known here.
    Virtual,
}

/// One table or view of the schema (`Table`).
#[derive(Debug, Clone)]
struct CatObj {
    /// `zName`.
    name: String,
    /// The database holding it (`iDb`).
    db: usize,
    /// `tnum==1`: the schema table of its database.
    sysmaster: bool,
    /// `eTabType`.
    kind: Kind,
    /// `aCol[].zCnName`.
    cols: Rc<Vec<String>>,
    /// `VisibleRowid(pTab)`.
    rowid: bool,
    /// `iPKey`.
    ipk: Option<usize>,
}

/// The tables and views of every database, each with its schema table.
#[derive(Debug, Default)]
struct Catalog {
    objs: Vec<CatObj>,
    /// `(index name, table name, iDb)` of every index
    /// (`sqlite3IndexedByLookup`).
    indexes: Vec<(String, String, usize)>,
    /// `zDbSName` by `iDb`.
    names: Vec<String>,
}

impl Catalog {
    /// `sqlite3FindDbName`.
    fn db_index(&self, z: &str) -> Option<usize> {
        if z.eq_ignore_ascii_case("main") {
            return Some(0);
        }
        self.names.iter().position(|n| n.eq_ignore_ascii_case(z))
    }

    /// `zDbSName` of database `i`.
    fn db_name(&self, i: usize) -> &str {
        self.names.get(i).map_or("main", String::as_str)
    }

    /// `sqlite3FindTable`: the object `name` of database `db`, or (`None`)
    /// of the first database holding it, TEMP first.
    fn find(&self, name: &str, db: Option<usize>) -> Option<usize> {
        let order: Vec<usize> = match db {
            Some(d) => vec![d],
            None => core::iter::once(1)
                .chain(core::iter::once(0))
                .chain(2..self.names.len().max(2))
                .collect(),
        };
        let lname = name.to_ascii_lowercase();
        for d in order {
            let hit = self.objs.iter().position(|o| {
                o.db == d
                    && if o.sysmaster {
                        // The schema table's names (LEGACY_SCHEMA_TABLE /
                        // PREFERRED_SCHEMA_TABLE and their TEMP forms).
                        match lname.as_str() {
                            "sqlite_master" | "sqlite_schema" => d != 1 || db.is_some(),
                            "sqlite_temp_master" | "sqlite_temp_schema" => d == 1,
                            _ => false,
                        }
                    } else {
                        o.name.eq_ignore_ascii_case(name)
                    }
            });
            if hit.is_some() {
                return hit;
            }
        }
        None
    }
}

/// The `iPKey` of a `CREATE TABLE`: its `INTEGER PRIMARY KEY` column.
fn table_ipk(ct: &CreateTable) -> Option<usize> {
    if ct.without_rowid {
        return None;
    }
    let is_int = |i: usize| {
        ct.columns[i]
            .type_name
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("integer"))
    };
    for (i, c) in ct.columns.iter().enumerate() {
        for k in &c.constraints {
            if let ColumnConstraint::PrimaryKey { descending, .. } = k {
                return (is_int(i) && !descending).then_some(i);
            }
        }
    }
    for k in &ct.constraints {
        if let TableConstraint::PrimaryKey(cols, _) = k {
            if cols.len() != 1 || cols[0].1 {
                return None;
            }
            let i = ct
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(&cols[0].0))?;
            return is_int(i).then_some(i);
        }
    }
    None
}

fn build_catalog(schemas: &[Option<Rc<Schema>>], names: &[String]) -> Catalog {
    let mut cat = Catalog {
        names: names.to_vec(),
        ..Catalog::default()
    };
    if cat.names.is_empty() {
        cat.names.push(String::from("main"));
    }
    if cat.names.len() < 2 {
        cat.names.push(String::from("temp"));
    }
    for (db, schema) in schemas.iter().enumerate() {
        if let Some(schema) = schema {
            build_catalog_db(&mut cat, schema, db);
        }
    }
    cat
}

fn build_catalog_db(cat: &mut Catalog, schema: &Schema, db: usize) {
    cat.objs.push(CatObj {
        name: String::from(if db == 1 {
            "sqlite_temp_master"
        } else {
            "sqlite_master"
        }),
        db,
        sysmaster: true,
        kind: Kind::Table,
        cols: Rc::new(
            ["type", "name", "tbl_name", "rootpage", "sql"]
                .iter()
                .map(|s| String::from(*s))
                .collect(),
        ),
        rowid: true,
        ipk: None,
    });
    for o in schema.objects() {
        let parsed = o.sql.as_deref().and_then(|sql| schema.parse_sql(sql).ok());
        match o.obj_type {
            ObjectType::Table => {
                let (kind, cols, rowid, ipk) = match parsed.as_deref() {
                    Some(Statement::CreateTable(ct)) => (
                        Kind::Table,
                        ct.columns.iter().map(|c| c.name.clone()).collect(),
                        !ct.without_rowid,
                        table_ipk(ct),
                    ),
                    _ => (Kind::Virtual, Vec::new(), true, None),
                };
                cat.objs.push(CatObj {
                    name: o.name.clone(),
                    db,
                    sysmaster: false,
                    kind,
                    cols: Rc::new(cols),
                    rowid,
                    ipk,
                });
            }
            ObjectType::View => {
                if let Some(p) = parsed
                    && matches!(&*p, Statement::CreateView(_))
                {
                    cat.objs.push(CatObj {
                        name: o.name.clone(),
                        db,
                        sysmaster: false,
                        kind: Kind::View(p),
                        cols: Rc::new(Vec::new()),
                        rowid: false,
                        ipk: None,
                    });
                }
            }
            ObjectType::Index => cat.indexes.push((o.name.clone(), o.tbl_name.clone(), db)),
            ObjectType::Trigger => {}
        }
    }
}

// ---------------------------------------------------------------------
// Resolution.
// ---------------------------------------------------------------------

/// An error of rename-mode resolution.
#[derive(Debug, Clone)]
enum RErr {
    /// `sqlite3ErrorMsg`: an SQL error with its message (`SQLITE_ERROR`).
    Msg(String),
    /// `SQLITE_CORRUPT_BKPT`.
    Corrupt,
    /// A shape this port does not model.
    Unsupported(&'static str),
}

type RResult<T> = core::result::Result<T, RErr>;

fn msg<T>(m: String) -> RResult<T> {
    Err(RErr::Msg(m))
}

/// `pSTab` of a FROM item: which table object it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabId {
    /// A table or view of the schema (index into the catalog).
    Cat(usize),
    /// `pParse->pNewTable`: the table being parsed.
    New,
    /// An ephemeral table (subquery or CTE reference).
    Eph,
}

/// One FROM-clause term after `selectExpander` (`SrcItem`).
#[derive(Debug, Clone)]
struct Item<'a> {
    /// `zName`: the name string of the parse tree (for its token).
    name_key: Option<&'a String>,
    /// `zAlias`.
    alias: Option<&'a str>,
    /// `pSTab->zName`.
    tab_name: String,
    /// `pSTab`.
    tab: TabId,
    /// `iCursor`: identifies the term.
    cursor: u32,
    /// `pSTab->aCol[].zCnName`.
    cols: Rc<Vec<String>>,
    /// `VisibleRowid(pSTab)`.
    rowid: bool,
    /// `pSTab->iPKey`.
    ipk: Option<usize>,
    /// `pSTab->tnum==1`: `sqlite_schema`.
    sysmaster: bool,
    /// `u3.pUsing` (`isUsing`), synthesized for a NATURAL join.
    using: Option<Vec<String>>,
    /// `isSynthUsing`.
    natural: bool,
    /// `JT_LEFT`.
    jt_left: bool,
    /// `JT_RIGHT`.
    jt_right: bool,
}

impl Item<'_> {
    fn col_index(&self, z: &str) -> Option<usize> {
        self.cols.iter().position(|c| c.eq_ignore_ascii_case(z))
    }
    fn in_using(&self, z: &str) -> bool {
        self.using
            .as_ref()
            .is_some_and(|u| u.iter().any(|c| c.eq_ignore_ascii_case(z)))
    }
}

/// What a column reference resolved to (`TK_COLUMN`'s `y.pTab` /
/// `iTable` / `iColumn`).
#[derive(Debug, Clone)]
struct Resolved {
    tab: TabId,
    cursor: u32,
    icol: i32,
    cols: Rc<Vec<String>>,
    ipk: Option<usize>,
}

/// One result-set entry after `selectExpander`.
#[derive(Debug, Clone)]
struct RCol<'a> {
    /// `zEName` when `eEName==ENAME_NAME` (an `AS` alias or a `*` column).
    ename: Option<String>,
    /// The expression of the SELECT list (`None` for a `*` column).
    expr: Option<&'a Expr>,
    /// The source text of the expression (`ENAME_SPAN`).
    span: Option<&'a str>,
    /// The column a `*` expanded to (`bStarName`).
    star: Option<Resolved>,
}

/// `NameContext` flags.
const F_DDL: u8 = 1; // NC_IsDDL
const F_NOROWID: u8 = 2; // NC_IdxExpr | NC_GenCol
const F_IGNOREDB: u8 = 4; // NC_PartIdx | NC_IsCheck

/// A `NameContext`.
#[derive(Clone, Copy)]
struct Scope<'s, 'a> {
    /// `pSrcList`.
    items: &'s [Item<'a>],
    /// `uNC.pEList` with `NC_UEList`.
    elist: Option<&'s [RCol<'a>]>,
    /// `uNC.pUpsert` with `NC_UUpsert`: the upsert target.
    upsert: Option<&'s Item<'a>>,
    flags: u8,
    /// `pNext`.
    next: Option<&'s Scope<'s, 'a>>,
}

impl<'s, 'a> Scope<'s, 'a> {
    fn new(items: &'s [Item<'a>], next: Option<&'s Scope<'s, 'a>>) -> Self {
        Scope {
            items,
            elist: None,
            upsert: None,
            flags: 0,
            next,
        }
    }
}

/// The result of `lookupName`.
enum Found {
    /// `TK_COLUMN` (also an upsert `excluded.x`, which stays a column in
    /// rename mode); `alias`: the FROM term matched through its alias.
    Col(Resolved, bool, bool),
    /// `TK_TRIGGER`: `new.x` / `old.x`.
    Trigger(i32),
    /// Anything that is not a column of a table (a result-set alias, a
    /// double-quoted string, `true`/`false`, a FULL JOIN coalesce).
    Other,
    /// A double-quoted string literal (DQS).
    Str,
}

/// What the walker collects (`RenameCtx` + the walker callbacks).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// `renameColumnExprCb`.
    Column,
    /// `renameTableExprCb` + `renameTableSelectCb`.
    Table,
    /// `renameQuotefixExprCb`.
    Quotefix,
    /// No walk (`sqlite_rename_test`).
    Test,
}

/// The trigger operation (`eTriggerOp`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrigOp {
    Insert,
    Update,
    Delete,
}

/// `pParse->pTriggerTab`.
#[derive(Debug, Clone)]
struct TrigTab {
    tab: TabId,
    cols: Rc<Vec<String>>,
    rowid: bool,
    op: TrigOp,
}

/// One WITH clause on the `pParse->pWith` stack.
struct WithFrame<'a> {
    ctes: &'a [Cte],
    busy: Vec<bool>,
    outer: Option<usize>,
}

/// The rename-mode `Parse` of one function call.
struct R<'a> {
    cat: &'a Catalog,
    /// `db->init.iDb` of `renameParseSql`: the database the object belongs
    /// to.
    obj_db: usize,
    /// The database its unqualified names resolve in (`sqlite3FixSrcList`
    /// fixed them), `None` for a TEMP object (TEMP, `main`, then the
    /// attached databases).
    home: Option<usize>,
    flags: RenameFlags,
    /// The SQL text being edited.
    sql: &'a str,
    /// `pParse->pRename`.
    tokens: &'a [RenameToken],
    mode: Mode,
    /// `RenameCtx.pTab`.
    target: Option<TabId>,
    /// `RenameCtx.iCol`.
    t_icol: i32,
    /// The renamed column (`zOld`), or the old table name.
    z_old: String,
    /// Whether references found now belong to the original tree (copies of
    /// CTE bodies and views are not walked).
    collect: bool,
    /// The collected tokens (`RenameCtx.pList`).
    hits: Vec<RenameToken>,
    /// `RenameCtx.zErr` (`renameColumnJoinCheck`).
    join_err: Option<String>,
    /// The view (`true`) or trigger name, for the join check.
    join_ctx: Option<(bool, String)>,
    trigger: Option<TrigTab>,
    /// Resolutions of `Expr::Column` nodes, by address.
    res: BTreeMap<usize, Resolved>,
    withs: Vec<WithFrame<'a>>,
    cur_with: Option<usize>,
    n_cursor: u32,
    view_busy: Vec<usize>,
    view_cols: BTreeMap<usize, Rc<Vec<String>>>,
    /// `bNoDQS` of `sqlite_rename_test`.
    no_dqs: bool,
}

fn is_rowid(z: &str) -> bool {
    ["rowid", "_rowid_", "oid"]
        .iter()
        .any(|r| z.eq_ignore_ascii_case(r))
}

/// `%r` of sqlite3_str_appendf: `1st`, `2nd`, `3rd`, `4th`, … `11th` ….
fn ordinal(i: usize) -> String {
    let suffix = if (11..=13).contains(&(i % 100)) {
        "th"
    } else {
        match i % 10 {
            1 => "st",
            2 => "nd",
            3 => "rd",
            _ => "th",
        }
    };
    format!("{i}{suffix}")
}

/// `sqlite3SelectOpName`.
fn op_name(op: CompoundOp) -> &'static str {
    match op {
        CompoundOp::Union => "UNION",
        CompoundOp::UnionAll => "UNION ALL",
        CompoundOp::Intersect => "INTERSECT",
        CompoundOp::Except => "EXCEPT",
    }
}

fn key_of<T>(x: &T) -> usize {
    x as *const T as usize
}

/// `sqlite3ExprSkipCollateAndLikely` (and the parentheses the C tree does
/// not have).
fn skip_collate(mut e: &Expr) -> &Expr {
    loop {
        match e {
            Expr::Collate { expr, .. } | Expr::Paren(expr) => e = expr,
            _ => return e,
        }
    }
}

/// `sqlite3ExprIsInteger`.
fn expr_int(e: &Expr) -> Option<i64> {
    match e {
        Expr::Literal(Literal::Integer(v)) => Some(*v),
        Expr::Paren(x) => expr_int(x),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
        } => expr_int(expr).map(|v| v.wrapping_neg()),
        Expr::Unary {
            op: UnaryOp::Identity,
            expr,
        } => expr_int(expr),
        _ => None,
    }
}

/// `sqlite3Dequote`.
fn dequote(z: &str) -> String {
    let b = z.as_bytes();
    let q = match b.first() {
        Some(b'"') => b'"',
        Some(b'\'') => b'\'',
        Some(b'`') => b'`',
        Some(b'[') => b']',
        _ => return z.to_string(),
    };
    let mut out = Vec::with_capacity(b.len());
    let mut i = 1;
    while i < b.len() {
        if b[i] == q {
            if q != b']' && b.get(i + 1) == Some(&q) {
                out.push(q);
                i += 2;
                continue;
            }
            break;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_default()
}

/// Make column names unique with `:N` suffixes (`sqlite3ColumnsFromExprList`).
fn unique_names(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for mut name in names {
        let mut cnt = 0u32;
        while out.iter().any(|o| o.eq_ignore_ascii_case(&name)) {
            let b = name.as_bytes();
            let mut n = b.len();
            if n > 0 {
                let mut j = n - 1;
                while j > 0 && b[j].is_ascii_digit() {
                    j -= 1;
                }
                if b[j] == b':' {
                    n = j;
                }
            }
            cnt += 1;
            name = format!("{}:{cnt}", &name[..n]);
        }
        out.push(name);
    }
    out
}

impl<'a> R<'a> {
    fn new(
        cat: &'a Catalog,
        obj_db: usize,
        flags: RenameFlags,
        sql: &'a str,
        tokens: &'a [RenameToken],
    ) -> Self {
        R {
            cat,
            obj_db,
            home: (obj_db != 1).then_some(obj_db),
            flags,
            sql,
            tokens,
            mode: Mode::Test,
            target: None,
            t_icol: -1,
            z_old: String::new(),
            collect: false,
            hits: Vec::new(),
            join_err: None,
            join_ctx: None,
            trigger: None,
            res: BTreeMap::new(),
            withs: Vec::new(),
            cur_with: None,
            n_cursor: 0,
            view_busy: Vec::new(),
            view_cols: BTreeMap::new(),
            no_dqs: false,
        }
    }

    /// The token the name string `s` was parsed from.
    fn token_of(&self, s: &str) -> Option<RenameToken> {
        if s.is_empty() {
            return None;
        }
        let key = s.as_ptr() as usize;
        let t = self.tokens.iter().find(|t| t.key == key)?;
        let text = self.sql.get(t.start as usize..t.end as usize)?;
        dequote(text).eq_ignore_ascii_case(s).then_some(*t)
    }

    /// The first byte of the source token of `s`.
    fn quote_of(&self, s: &str) -> Option<u8> {
        self.token_of(s)
            .and_then(|t| self.sql.as_bytes().get(t.start as usize).copied())
    }

    /// `renameTokenFind` into the context.
    fn hit(&mut self, s: &str) {
        if let Some(t) = self.token_of(s)
            && !self.hits.iter().any(|h| h.key == t.key)
        {
            self.hits.push(t);
        }
    }

    fn cursor(&mut self) -> u32 {
        self.n_cursor += 1;
        self.n_cursor
    }

    /// `sqlite3LocateTable` of `schema.name` (unqualified: in the home
    /// database), or the `no such table` error.
    fn find_table(&self, name: &str, schema: Option<&str>) -> RResult<usize> {
        let (db, z_db) = match schema {
            Some(z) => match self.cat.db_index(z) {
                Some(d) => (Some(d), Some(z.to_string())),
                None => return msg(format!("unknown database {z}")),
            },
            None => (
                self.home,
                self.home.map(|d| self.cat.db_name(d).to_string()),
            ),
        };
        match self.cat.find(name, db) {
            Some(i) => Ok(i),
            None => msg(match z_db {
                Some(d) => format!("no such table: {d}.{name}"),
                None => format!("no such table: {name}"),
            }),
        }
    }

    /// The database of the table a FROM term reads.
    fn tab_db(&self, t: TabId) -> Option<usize> {
        match t {
            TabId::Cat(i) => Some(self.cat.objs[i].db),
            TabId::New => Some(self.obj_db),
            TabId::Eph => None,
        }
    }

    /// `areDoubleQuotedStringsEnabled`.
    fn dqs(&self, flags: u8) -> bool {
        if self.no_dqs {
            false
        } else if flags & F_DDL != 0 {
            self.flags.dqs_ddl || (self.flags.writable_schema && self.flags.dqs_dml)
        } else {
            self.flags.dqs_dml
        }
    }

    /// An item reading catalog object `idx`.
    fn cat_item(&mut self, idx: usize, cols: Rc<Vec<String>>) -> Item<'a> {
        let o = &self.cat.objs[idx];
        let rowid = o.rowid && matches!(o.kind, Kind::Table);
        Item {
            name_key: None,
            alias: None,
            tab_name: o.name.clone(),
            tab: TabId::Cat(idx),
            cursor: self.cursor(),
            cols,
            rowid,
            ipk: o.ipk,
            sysmaster: o.sysmaster,
            using: None,
            natural: false,
            jt_left: false,
            jt_right: false,
        }
    }

    // ----- lookupName -------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    fn lookup(
        &self,
        top: &Scope<'_, 'a>,
        mut z_db: Option<&str>,
        z_tab: Option<&str>,
        z_col: &str,
        q: Option<u8>,
    ) -> RResult<Found> {
        if top.flags & F_IGNOREDB != 0 {
            z_db = None;
        }
        // The database a `db.tab.col` names (`None` inside: no such one).
        let want_db = z_db.map(|d| self.cat.db_index(d));
        let mut cnt = 0usize;
        let mut fj = false;
        let mut found: Option<Found> = None;
        let mut sc = Some(top);
        while let Some(s) = sc {
            let mut cnt_tab = 0usize;
            let mut pmatch: Option<usize> = None;
            for (i, it) in s.items.iter().enumerate() {
                let mut via_alias = false;
                if let Some(zt) = z_tab {
                    if let Some(w) = want_db
                        && (w.is_none() || self.tab_db(it.tab) != w)
                    {
                        continue;
                    }
                    match it.alias {
                        Some(a) => {
                            if !a.eq_ignore_ascii_case(zt) {
                                continue;
                            }
                            via_alias = true;
                        }
                        None => {
                            if !it.tab_name.eq_ignore_ascii_case(zt)
                                && !(it.sysmaster
                                    && ["sqlite_schema", "sqlite_master"]
                                        .iter()
                                        .any(|n| n.eq_ignore_ascii_case(zt)))
                            {
                                continue;
                            }
                        }
                    }
                }
                if let Some(j) = it.col_index(z_col) {
                    if cnt > 0 {
                        if !it.in_using(z_col) {
                            fj = false;
                        } else if !it.jt_right {
                            continue;
                        } else if !it.jt_left {
                            cnt = 0;
                            fj = false;
                        } else {
                            fj = true;
                        }
                    }
                    cnt += 1;
                    pmatch = Some(i);
                    found = Some(Found::Col(
                        Resolved {
                            tab: it.tab,
                            cursor: it.cursor,
                            icol: j as i32,
                            cols: it.cols.clone(),
                            ipk: it.ipk,
                        },
                        via_alias,
                        false,
                    ));
                }
                if cnt == 0 && it.rowid {
                    cnt_tab += 1;
                    pmatch = Some(i);
                }
            }
            if cnt == 0 && z_db.is_none() {
                let mut t: Option<(TabId, Rc<Vec<String>>, bool, bool)> = None;
                if let Some(tt) = &self.trigger
                    && let Some(zt) = z_tab
                    && (tt.op != TrigOp::Delete && zt.eq_ignore_ascii_case("new")
                        || tt.op != TrigOp::Insert && zt.eq_ignore_ascii_case("old"))
                {
                    t = Some((tt.tab, tt.cols.clone(), tt.rowid, false));
                }
                if let Some(u) = s.upsert
                    && z_tab.is_some_and(|zt| zt.eq_ignore_ascii_case("excluded"))
                {
                    t = Some((u.tab, u.cols.clone(), u.rowid, true));
                }
                if let Some((tab, cols, rowid, excluded)) = t {
                    cnt_tab += 1;
                    let icol = match cols.iter().position(|c| c.eq_ignore_ascii_case(z_col)) {
                        Some(i) => Some(i as i32),
                        None if is_rowid(z_col) && rowid => Some(-1),
                        None => None,
                    };
                    if let Some(icol) = icol {
                        cnt += 1;
                        pmatch = None;
                        found = Some(if excluded {
                            Found::Col(
                                Resolved {
                                    tab,
                                    cursor: u32::MAX,
                                    icol,
                                    cols,
                                    ipk: None,
                                },
                                true,
                                true,
                            )
                        } else {
                            Found::Trigger(icol)
                        });
                    }
                }
            }
            if cnt == 0
                && cnt_tab >= 1
                && let Some(pm) = pmatch
                && s.flags & F_NOROWID == 0
                && is_rowid(z_col)
                && s.items[pm].rowid
            {
                cnt = cnt_tab;
                let it = &s.items[pm];
                found = Some(Found::Col(
                    Resolved {
                        tab: it.tab,
                        cursor: it.cursor,
                        icol: -1,
                        cols: it.cols.clone(),
                        ipk: it.ipk,
                    },
                    it.alias.is_some() && z_tab.is_some(),
                    false,
                ));
            }
            if cnt == 0
                && z_tab.is_none()
                && let Some(el) = s.elist
                && el.iter().any(|c| {
                    c.ename
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(z_col))
                })
            {
                return Ok(Found::Other);
            }
            if cnt > 0 {
                break;
            }
            sc = s.next;
        }
        if cnt == 0 && z_tab.is_none() {
            if q == Some(b'"') && self.dqs(top.flags) {
                return Ok(Found::Str);
            }
            if !matches!(q, Some(b'"' | b'\'' | b'`' | b'['))
                && ["true", "false"]
                    .iter()
                    .any(|t| t.eq_ignore_ascii_case(z_col))
            {
                return Ok(Found::Other);
            }
        }
        if cnt != 1 {
            if fj && cnt == 2 {
                return Ok(Found::Other);
            }
            let z_err = if cnt == 0 {
                "no such column"
            } else {
                "ambiguous column name"
            };
            return msg(match (z_db, z_tab) {
                (Some(d), Some(t)) => format!("{z_err}: {d}.{t}.{z_col}"),
                (_, Some(t)) => format!("{z_err}: {t}.{z_col}"),
                _ if cnt == 0 && q == Some(b'"') => format!(
                    "{z_err}: \"{z_col}\" - should this be a string literal in single-quotes?"
                ),
                _ => format!("{z_err}: {z_col}"),
            });
        }
        Ok(found.unwrap_or(Found::Other))
    }

    /// Resolve one column reference and collect its tokens.
    fn column_ref(
        &mut self,
        key: Option<usize>,
        sc: &Scope<'_, 'a>,
        schema: Option<&'a str>,
        table: Option<&'a str>,
        column: &'a str,
    ) -> RResult<()> {
        let q = self.quote_of(column);
        let found = self.lookup(sc, schema, table, column, q)?;
        match found {
            Found::Col(r, alias, excluded) => {
                if self.collect {
                    match self.mode {
                        Mode::Column => {
                            if Some(r.tab) == self.target && r.icol == self.t_icol {
                                self.hit(column);
                            }
                        }
                        Mode::Table => {
                            if Some(r.tab) == self.target
                                && !alias
                                && !excluded
                                && let Some(t) = table
                            {
                                self.hit(t);
                            }
                        }
                        _ => {}
                    }
                }
                if let Some(k) = key {
                    self.res.insert(k, r);
                }
            }
            Found::Trigger(icol) => {
                if self.collect
                    && self.mode == Mode::Column
                    && icol == self.t_icol
                    && self.trigger.as_ref().map(|t| t.tab) == self.target
                    && self.target.is_some()
                {
                    self.hit(column);
                }
            }
            Found::Str => {
                if self.collect && self.mode == Mode::Quotefix {
                    self.hit(column);
                }
            }
            Found::Other => {}
        }
        Ok(())
    }

    // ----- resolveExprStep ---------------------------------------------

    fn expr(&mut self, e: &'a Expr, sc: &Scope<'_, 'a>) -> RResult<()> {
        match e {
            Expr::Column {
                schema,
                table,
                column,
                ..
            } => self.column_ref(
                Some(key_of(e)),
                sc,
                schema.as_deref(),
                table.as_deref(),
                column,
            ),
            Expr::Subquery(s) | Expr::Exists { select: s, .. } => {
                self.prep_select(s, Some(sc))?;
                Ok(())
            }
            Expr::InSelect { expr, select, .. } => {
                self.expr(expr, sc)?;
                self.prep_select(select, Some(sc))?;
                Ok(())
            }
            Expr::Function {
                args,
                filter,
                order_by,
                over,
                ..
            } => {
                for a in args {
                    self.expr(a, sc)?;
                }
                for o in order_by {
                    self.expr(&o.expr, sc)?;
                }
                if let Some(f) = filter {
                    self.expr(f, sc)?;
                }
                if let Some(w) = over {
                    self.window(w, sc)?;
                }
                Ok(())
            }
            _ => {
                let mut r = Ok(());
                e.for_each_child(|c| {
                    if r.is_ok() {
                        r = self.expr(c, sc);
                    }
                });
                r
            }
        }
    }

    fn window(&mut self, w: &'a WindowSpec, sc: &Scope<'_, 'a>) -> RResult<()> {
        for p in &w.partition_by {
            self.expr(p, sc)?;
        }
        for o in &w.order_by {
            self.expr(&o.expr, sc)?;
        }
        if let Some(f) = &w.frame {
            for b in [&f.start, &f.end] {
                if let ast::FrameBound::Preceding(x) | ast::FrameBound::Following(x) = b {
                    self.expr(x, sc)?;
                }
            }
        }
        Ok(())
    }

    /// `sqlite3ExprCompare(...) == 0` on resolved expressions.
    fn same(&self, a: &Expr, b: &Expr) -> bool {
        use Expr as E;
        match (a, b) {
            (E::Paren(x), _) => self.same(x, b),
            (_, E::Paren(y)) => self.same(a, y),
            (E::Column { .. }, E::Column { .. }) => {
                match (self.res.get(&key_of(a)), self.res.get(&key_of(b))) {
                    (Some(x), Some(y)) => x.cursor == y.cursor && x.icol == y.icol,
                    _ => false,
                }
            }
            (E::Literal(x), E::Literal(y)) => x == y,
            (E::Parameter(x), E::Parameter(y)) => x == y,
            (E::Unary { op: o1, expr: e1 }, E::Unary { op: o2, expr: e2 }) => {
                o1 == o2 && self.same(e1, e2)
            }
            (
                E::Binary {
                    op: o1,
                    left: l1,
                    right: r1,
                },
                E::Binary {
                    op: o2,
                    left: l2,
                    right: r2,
                },
            ) => o1 == o2 && self.same(l1, l2) && self.same(r1, r2),
            (
                E::Function {
                    name: n1,
                    distinct: d1,
                    args: a1,
                    star: s1,
                    filter: None,
                    order_by: ob1,
                    over: None,
                    ..
                },
                E::Function {
                    name: n2,
                    distinct: d2,
                    args: a2,
                    star: s2,
                    filter: None,
                    order_by: ob2,
                    over: None,
                    ..
                },
            ) => {
                n1.eq_ignore_ascii_case(n2)
                    && d1 == d2
                    && s1 == s2
                    && ob1.is_empty()
                    && ob2.is_empty()
                    && self.same_list(a1, a2)
            }
            (
                E::Collate {
                    expr: e1,
                    collation: c1,
                },
                E::Collate {
                    expr: e2,
                    collation: c2,
                },
            ) => c1.eq_ignore_ascii_case(c2) && self.same(e1, e2),
            (
                E::Cast {
                    expr: e1,
                    type_name: t1,
                },
                E::Cast {
                    expr: e2,
                    type_name: t2,
                },
            ) => t1.eq_ignore_ascii_case(t2) && self.same(e1, e2),
            (
                E::IsNull {
                    expr: e1,
                    negated: n1,
                },
                E::IsNull {
                    expr: e2,
                    negated: n2,
                },
            ) => n1 == n2 && self.same(e1, e2),
            (E::RowValue(x), E::RowValue(y)) => self.same_list(x, y),
            _ => false,
        }
    }

    fn same_list(&self, a: &[Expr], b: &[Expr]) -> bool {
        a.len() == b.len() && a.iter().zip(b).all(|(x, y)| self.same(x, y))
    }

    // ----- selectExpander ------------------------------------------------

    /// `searchWith`.
    fn search_with(&self, name: &str) -> Option<(usize, usize)> {
        let mut w = self.cur_with;
        while let Some(f) = w {
            let fr = &self.withs[f];
            if let Some(i) = fr
                .ctes
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(name))
            {
                return Some((f, i));
            }
            w = fr.outer;
        }
        None
    }

    /// `sqlite3ViewGetColumnNames`.
    fn view_columns(&mut self, idx: usize) -> RResult<Rc<Vec<String>>> {
        if let Some(c) = self.view_cols.get(&idx) {
            return Ok(c.clone());
        }
        let cat: &'a Catalog = self.cat;
        let o = &cat.objs[idx];
        let Kind::View(st) = &o.kind else {
            return Ok(o.cols.clone());
        };
        let Statement::CreateView(v) = &**st else {
            return Err(RErr::Corrupt);
        };
        if self.view_busy.contains(&idx) {
            return msg(format!("view {} is circularly defined", o.name));
        }
        self.view_busy.push(idx);
        let (saved_with, saved_collect) = (self.cur_with, self.collect);
        // The view's names resolve in its own database (outside TEMP).
        let saved_home = core::mem::replace(&mut self.home, (o.db != 1).then_some(o.db));
        self.cur_with = None;
        self.collect = false;
        let r = self.prep_select(&v.select, None);
        self.cur_with = saved_with;
        self.collect = saved_collect;
        self.home = saved_home;
        self.view_busy.pop();
        let names = r?;
        let cols = Rc::new(if v.columns.is_empty() {
            (*names).clone()
        } else {
            unique_names(v.columns.iter().cloned())
        });
        self.view_cols.insert(idx, cols.clone());
        Ok(cols)
    }

    /// `sqlite3LocateTableItem` of a FROM term.
    fn locate(&mut self, t: &'a TableRef) -> RResult<Item<'a>> {
        let idx = self.find_table(&t.name, t.schema.as_deref())?;
        let cols = match self.cat.objs[idx].kind {
            Kind::Virtual => return Err(RErr::Unsupported("vm: ALTER over a virtual table")),
            Kind::View(_) => self.view_columns(idx)?,
            Kind::Table => self.cat.objs[idx].cols.clone(),
        };
        let mut it = self.cat_item(idx, cols);
        it.name_key = Some(&t.name);
        it.alias = t.alias.as_deref();
        if let Some(IndexHint::IndexedBy(ix)) = &t.index_hint
            && !self.cat.indexes.iter().any(|(n, tb, d)| {
                n.eq_ignore_ascii_case(ix)
                    && tb.eq_ignore_ascii_case(&it.tab_name)
                    && Some(*d) == self.tab_db(it.tab)
            })
        {
            return msg(format!("no such index: {ix}"));
        }
        Ok(it)
    }

    /// One FROM term.
    fn src_term(&mut self, t: &'a TableRef, outer: Option<&Scope<'_, 'a>>) -> RResult<Item<'a>> {
        if t.tvf_args.is_some() {
            return Err(RErr::Unsupported("vm: ALTER over a table-valued function"));
        }
        if let Some(sub) = &t.subquery {
            let names = self.prep_select(sub, outer)?;
            return Ok(Item {
                name_key: None,
                alias: t.alias.as_deref(),
                tab_name: String::new(),
                tab: TabId::Eph,
                cursor: self.cursor(),
                cols: names,
                rowid: false,
                ipk: None,
                sysmaster: false,
                using: None,
                natural: false,
                jt_left: false,
                jt_right: false,
            });
        }
        if t.schema.is_none()
            && let Some((f, i)) = self.search_with(&t.name)
        {
            if self.withs[f].busy[i] {
                return Err(RErr::Unsupported("vm: ALTER over a recursive CTE"));
            }
            let ctes: &'a [Cte] = self.withs[f].ctes;
            let cte = &ctes[i];
            self.withs[f].busy[i] = true;
            let (saved_with, saved_collect) = (self.cur_with, self.collect);
            self.cur_with = Some(f);
            self.collect = false;
            let r = self.prep_select(&cte.select, outer);
            self.cur_with = saved_with;
            self.collect = saved_collect;
            self.withs[f].busy[i] = false;
            let names = r?;
            if let Some(IndexHint::IndexedBy(ix)) = &t.index_hint {
                return msg(format!("no such index: \"{ix}\""));
            }
            let cols = if cte.columns.is_empty() {
                names
            } else {
                if cte.columns.len() != names.len() {
                    return msg(format!(
                        "table {} has {} values for {} columns",
                        cte.name,
                        names.len(),
                        cte.columns.len()
                    ));
                }
                Rc::new(unique_names(cte.columns.iter().cloned()))
            };
            return Ok(Item {
                name_key: Some(&t.name),
                alias: t.alias.as_deref(),
                tab_name: cte.name.clone(),
                tab: TabId::Eph,
                cursor: self.cursor(),
                cols,
                rowid: false,
                ipk: None,
                sysmaster: false,
                using: None,
                natural: false,
                jt_left: false,
                jt_right: false,
            });
        }
        self.locate(t)
    }

    /// The FROM clause of a query core, with `sqlite3ProcessJoin`'s checks.
    fn expand_from(
        &mut self,
        from: Option<&'a FromClause>,
        outer: Option<&Scope<'_, 'a>>,
    ) -> RResult<Vec<Item<'a>>> {
        let Some(from) = from else {
            return Ok(Vec::new());
        };
        let mut items = vec![self.src_term(&from.first, outer)?];
        for j in &from.joins {
            let mut it = self.src_term(&j.table, outer)?;
            it.jt_left = matches!(j.kind, JoinKind::Left | JoinKind::Full);
            it.jt_right = matches!(j.kind, JoinKind::Right | JoinKind::Full);
            if !j.using.is_empty() {
                it.using = Some(j.using.clone());
            }
            items.push(it);
        }
        for (i, j) in from.joins.iter().enumerate() {
            let i = i + 1;
            if j.natural {
                if j.on.is_some() || !j.using.is_empty() {
                    return msg("a NATURAL join may not have an ON or USING clause".into());
                }
                let using: Vec<String> = items[i]
                    .cols
                    .iter()
                    .filter(|c| items[..i].iter().any(|l| l.col_index(c).is_some()))
                    .cloned()
                    .collect();
                if !using.is_empty() {
                    items[i].using = Some(using);
                    items[i].natural = true;
                }
            }
            if let Some(u) = items[i].using.clone() {
                for name in &u {
                    if items[i].col_index(name).is_none()
                        || !items[..i].iter().any(|l| l.col_index(name).is_some())
                    {
                        return msg(format!(
                            "cannot join using column {name} - column not present in both tables"
                        ));
                    }
                }
            }
        }
        Ok(items)
    }

    /// The result set of a query core, `*` expanded.
    fn expand_elist(&mut self, arm: &'a Select, items: &[Item<'a>]) -> RResult<Vec<RCol<'a>>> {
        let mut out = Vec::with_capacity(arm.columns.len());
        for rc in &arm.columns {
            match rc {
                ResultColumn::Expr {
                    expr,
                    alias,
                    source,
                } => out.push(RCol {
                    ename: alias.clone(),
                    expr: Some(expr),
                    span: source.as_deref(),
                    star: None,
                }),
                ResultColumn::Wildcard | ResultColumn::TableWildcard(_) => {
                    let zt = match rc {
                        ResultColumn::TableWildcard(z) => Some(z),
                        _ => None,
                    };
                    let mut seen = false;
                    for (i, it) in items.iter().enumerate() {
                        if let Some(z) = zt {
                            let name = it.alias.unwrap_or(&it.tab_name);
                            if !name.eq_ignore_ascii_case(z) {
                                continue;
                            }
                            if self.collect
                                && self.mode == Mode::Table
                                && Some(it.tab) == self.target
                                && it.alias.is_none()
                            {
                                self.hit(z);
                            }
                        }
                        for (j, c) in it.cols.iter().enumerate() {
                            seen = true;
                            if i > 0 && zt.is_none() && it.in_using(c) {
                                continue;
                            }
                            out.push(RCol {
                                ename: Some(c.clone()),
                                expr: None,
                                span: None,
                                star: Some(Resolved {
                                    tab: it.tab,
                                    cursor: it.cursor,
                                    icol: j as i32,
                                    cols: it.cols.clone(),
                                    ipk: it.ipk,
                                }),
                            });
                        }
                    }
                    if !seen {
                        return msg(match zt {
                            Some(z) => format!("no such table: {z}"),
                            None => "no tables specified".into(),
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    /// `sqlite3ColumnsFromExprList`.
    fn names_of(&self, elist: &[RCol<'a>]) -> Vec<String> {
        let names = elist.iter().enumerate().map(|(i, c)| {
            let z: Option<String> = if let Some(n) = &c.ename {
                Some(n.clone())
            } else if let Some(e) = c.expr {
                let e = skip_collate(e);
                match (e, self.res.get(&key_of(e))) {
                    (Expr::Column { .. }, Some(r)) => {
                        let icol = if r.icol < 0 {
                            r.ipk.map(|p| p as i32).unwrap_or(-1)
                        } else {
                            r.icol
                        };
                        Some(if icol >= 0 {
                            r.cols.get(icol as usize).cloned().unwrap_or_default()
                        } else {
                            "rowid".into()
                        })
                    }
                    _ => c.span.map(String::from),
                }
            } else {
                None
            };
            match z {
                Some(n) if !n.eq_ignore_ascii_case("true") && !n.eq_ignore_ascii_case("false") => n,
                _ => format!("column{}", i + 1),
            }
        });
        unique_names(names.collect::<Vec<_>>())
    }

    // ----- sqlite3SelectPrep ----------------------------------------------

    fn prep_select(
        &mut self,
        sel: &'a Select,
        outer: Option<&Scope<'_, 'a>>,
    ) -> RResult<Rc<Vec<String>>> {
        let saved_with = self.cur_with;
        if !sel.ctes.is_empty() {
            self.withs.push(WithFrame {
                ctes: &sel.ctes,
                busy: vec![false; sel.ctes.len()],
                outer: self.cur_with,
            });
            self.cur_with = Some(self.withs.len() - 1);
        }
        let r = self.prep_inner(sel, outer);
        self.cur_with = saved_with;
        let names = r?;
        if self.collect && !sel.ctes.is_empty() {
            self.walk_with(&sel.ctes)?;
        }
        Ok(names)
    }

    /// `renameWalkWith`: prepare and walk each CTE body of a walked select.
    fn walk_with(&mut self, ctes: &'a [Cte]) -> RResult<()> {
        let saved = self.cur_with;
        self.withs.push(WithFrame {
            ctes,
            busy: vec![false; ctes.len()],
            outer: None,
        });
        let f = self.withs.len() - 1;
        self.cur_with = Some(f);
        for (i, c) in ctes.iter().enumerate() {
            self.withs[f].busy[i] = true;
            let r = self.prep_select(&c.select, None);
            self.withs[f].busy[i] = false;
            if let Err(e @ RErr::Unsupported(_)) = r {
                self.cur_with = saved;
                return Err(e);
            }
        }
        self.cur_with = saved;
        Ok(())
    }

    fn prep_inner(
        &mut self,
        sel: &'a Select,
        outer: Option<&Scope<'_, 'a>>,
    ) -> RResult<Rc<Vec<String>>> {
        let mut arms: Vec<(&'a Select, Option<CompoundOp>)> = vec![(sel, None)];
        arms.extend(sel.compound.iter().map(|(op, s)| (s, Some(*op))));
        let n = arms.len();
        // Expansion, right to left.
        let mut cores: Vec<(Vec<Item<'a>>, Vec<RCol<'a>>)> = Vec::with_capacity(n);
        for k in (0..n).rev() {
            let arm = arms[k].0;
            let items = self.expand_from(arm.from.as_ref(), outer)?;
            let elist = self.expand_elist(arm, &items)?;
            cores.push((items, elist));
        }
        cores.reverse();
        if self.collect {
            for (items, _) in &cores {
                self.select_cb(items);
            }
        }
        // Resolution, right to left.
        for k in (0..n).rev() {
            let arm = arms[k].0;
            let (items, elist) = (&cores[k].0, &cores[k].1);
            if k == n - 1 {
                let empty = Scope::new(&[], None);
                for e in sel.limit.iter().chain(sel.offset.iter()) {
                    self.expr(e, &empty)?;
                }
            }
            let sc = Scope::new(items, outer);
            for c in elist {
                if let Some(e) = c.expr {
                    self.expr(e, &sc)?;
                }
            }
            let mut sc2 = sc;
            sc2.elist = Some(elist);
            if let Some(h) = &arm.having {
                self.expr(h, &sc2)?;
            }
            if let Some(w) = &arm.where_clause {
                self.expr(w, &sc2)?;
            }
            if let Some(from) = &arm.from {
                for j in &from.joins {
                    if let Some(on) = &j.on {
                        self.expr(on, &sc2)?;
                    }
                }
            }
            for (_, w) in &arm.window_defs {
                self.window(w, &sc2)?;
            }
            if n == 1 && !sel.order_by.is_empty() {
                self.order_group(&sel.order_by, elist, &sc2, true)?;
            }
            if !arm.group_by.is_empty() {
                let terms: Vec<&'a Expr> = arm.group_by.iter().collect();
                self.order_group_exprs(&terms, elist, &sc2, false)?;
            }
            if k + 1 < n && cores[k + 1].1.len() != elist.len() {
                return msg(if sel.values_rows > k + 1 {
                    "all VALUES must have the same number of terms".into()
                } else {
                    format!(
                        "SELECTs to the left and right of {} do not have the same number of result columns",
                        op_name(arms[k + 1].1.unwrap_or(CompoundOp::Union))
                    )
                });
            }
        }
        if n > 1 && !sel.order_by.is_empty() {
            self.compound_order_by(sel, &cores)?;
        }
        Ok(Rc::new(self.names_of(&cores[0].1)))
    }

    /// The select callbacks of the walker for a walked (collected) select:
    /// `renameTableSelectCb` and `renameColumnJoinCheck`.
    fn select_cb(&mut self, items: &[Item<'a>]) {
        match self.mode {
            Mode::Table => {
                for it in items {
                    if Some(it.tab) == self.target
                        && let Some(k) = it.name_key
                    {
                        self.hit(k);
                    }
                }
            }
            Mode::Column => {
                let Some(target) = self.target else { return };
                let z_old = self.z_old.clone();
                for i in 1..items.len() {
                    let it = &items[i];
                    if !it.in_using(&z_old) {
                        continue;
                    }
                    let mut left = &items[0];
                    for l in &items[..i] {
                        left = l;
                        if !l.cols.is_empty() && l.col_index(&z_old).is_some() {
                            break;
                        }
                    }
                    if it.tab == target || left.tab == target {
                        if let Some((is_view, name)) = &self.join_ctx {
                            let prep = if *is_view {
                                if it.natural { "in VIEW" } else { "of VIEW" }
                            } else {
                                "within TRIGGER"
                            };
                            self.join_err = Some(format!(
                                "cannot rename {z_old} because it {} {prep} {name}",
                                if it.natural {
                                    "participates in a NATURAL JOIN"
                                } else {
                                    "appears in a USING clause"
                                }
                            ));
                        }
                        return;
                    }
                }
            }
            _ => {}
        }
    }

    /// `resolveRenameStarTerm`: an ORDER BY name matching a `*` column
    /// becomes a reference to that column.
    fn star_term(&mut self, e: &'a Expr, st: &Resolved) {
        if let Expr::Column { column, .. } = e {
            if self.collect
                && self.mode == Mode::Column
                && Some(st.tab) == self.target
                && st.icol == self.t_icol
            {
                self.hit(column);
            }
            self.res.insert(key_of(e), st.clone());
        }
    }

    fn order_group(
        &mut self,
        terms: &'a [ast::OrderTerm],
        elist: &[RCol<'a>],
        sc: &Scope<'_, 'a>,
        order: bool,
    ) -> RResult<()> {
        let t: Vec<&'a Expr> = terms.iter().map(|o| &o.expr).collect();
        self.order_group_exprs(&t, elist, sc, order)
    }

    /// `resolveOrderGroupBy`.
    fn order_group_exprs(
        &mut self,
        terms: &[&'a Expr],
        elist: &[RCol<'a>],
        sc: &Scope<'_, 'a>,
        order: bool,
    ) -> RResult<()> {
        for (i, e) in terms.iter().enumerate() {
            let e2 = skip_collate(e);
            if order
                && let Expr::Column {
                    table: None,
                    column,
                    ..
                } = e2
                && let Some(k) = elist.iter().position(|c| {
                    c.ename
                        .as_deref()
                        .is_some_and(|n| n.eq_ignore_ascii_case(column))
                })
            {
                if let Some(st) = &elist[k].star {
                    self.star_term(e2, st);
                }
                continue;
            }
            if let Some(v) = expr_int(e2) {
                if !(1..=0xffff).contains(&v) {
                    return msg(format!(
                        "{} {} BY term out of range - should be between 1 and {}",
                        ordinal(i + 1),
                        if order { "ORDER" } else { "GROUP" },
                        elist.len()
                    ));
                }
                continue;
            }
            self.expr(e, sc)?;
        }
        Ok(())
    }

    /// `resolveCompoundOrderBy`.
    fn compound_order_by(
        &mut self,
        sel: &'a Select,
        cores: &[(Vec<Item<'a>>, Vec<RCol<'a>>)],
    ) -> RResult<()> {
        let mut done = vec![false; sel.order_by.len()];
        for (items, elist) in cores {
            if done.iter().all(|d| *d) {
                break;
            }
            for (i, term) in sel.order_by.iter().enumerate() {
                if done[i] {
                    continue;
                }
                let e = skip_collate(&term.expr);
                if let Some(v) = expr_int(e) {
                    if v <= 0 || v as usize > elist.len() {
                        return msg(format!(
                            "{} ORDER BY term out of range - should be between 1 and {}",
                            ordinal(i + 1),
                            elist.len()
                        ));
                    }
                    done[i] = true;
                    continue;
                }
                if let Expr::Column {
                    table: None,
                    column,
                    ..
                } = e
                    && let Some(k) = elist.iter().position(|c| {
                        c.ename
                            .as_deref()
                            .is_some_and(|n| n.eq_ignore_ascii_case(column))
                    })
                {
                    if let Some(st) = &elist[k].star {
                        self.star_term(e, st);
                    }
                    done[i] = true;
                    continue;
                }
                let mut sc = Scope::new(items, None);
                sc.elist = Some(elist);
                let saved = self.collect;
                self.collect = false;
                let r = self.expr(e, &sc);
                self.collect = saved;
                match r {
                    Err(x @ (RErr::Unsupported(_) | RErr::Corrupt)) => return Err(x),
                    Err(RErr::Msg(_)) => continue,
                    Ok(()) => {}
                }
                let matched = elist.iter().any(|c| match (c.expr, &c.star) {
                    (Some(x), _) => self.same(e, x),
                    (None, Some(st)) => self
                        .res
                        .get(&key_of(e))
                        .is_some_and(|r| r.cursor == st.cursor && r.icol == st.icol),
                    _ => false,
                });
                if matched {
                    if let Err(x @ (RErr::Unsupported(_) | RErr::Corrupt)) = self.expr(e, &sc) {
                        return Err(x);
                    }
                    done[i] = true;
                }
            }
        }
        if let Some(i) = done.iter().position(|d| !d) {
            return msg(format!(
                "{} ORDER BY term does not match any column in the result set",
                ordinal(i + 1)
            ));
        }
        Ok(())
    }

    // ----- schema objects ------------------------------------------------

    /// `sqlite3ResolveSelfReference` over the table being parsed / indexed.
    fn self_item(
        &mut self,
        name: &str,
        tab: TabId,
        cols: Rc<Vec<String>>,
        rowid: bool,
    ) -> Item<'a> {
        Item {
            name_key: None,
            alias: None,
            tab_name: name.to_string(),
            tab,
            cursor: self.cursor(),
            cols,
            rowid,
            ipk: None,
            sysmaster: false,
            using: None,
            natural: false,
            jt_left: false,
            jt_right: false,
        }
    }

    /// The parse actions of a `CREATE TABLE` in rename mode
    /// (`sqlite3AddColumn`, `sqlite3AddPrimaryKey`, `sqlite3CreateIndex`,
    /// `sqlite3CreateForeignKey`, `sqlite3EndTable`), collecting the tokens
    /// of the expressions the function's walker visits.
    fn create_table(
        &mut self,
        ct: &'a CreateTable,
        collect_exprs: bool,
        collect_check: bool,
    ) -> RResult<()> {
        for (i, c) in ct.columns.iter().enumerate() {
            if ct.columns[..i]
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case(&c.name))
            {
                return msg(format!("duplicate column name: {}", c.name));
            }
        }
        let cols: Rc<Vec<String>> = Rc::new(ct.columns.iter().map(|c| c.name.clone()).collect());
        let it = [self.self_item(&ct.name, TabId::New, cols.clone(), !ct.without_rowid)];
        let mut sc = Scope::new(&it, None);
        sc.flags = F_DDL | F_NOROWID;
        let saved = self.collect;
        for k in &ct.constraints {
            match k {
                TableConstraint::PrimaryKey(names, _) | TableConstraint::Unique(names, _) => {
                    self.collect = collect_exprs;
                    for (n, _) in names {
                        self.column_ref(None, &sc, None, None, n)?;
                    }
                }
                TableConstraint::ForeignKey(fk) => {
                    for n in &fk.columns {
                        if !cols.iter().any(|c| c.eq_ignore_ascii_case(n)) {
                            self.collect = saved;
                            return msg(format!(
                                "unknown column \"{n}\" in foreign key definition"
                            ));
                        }
                    }
                }
                TableConstraint::Check(..) => {}
            }
        }
        self.collect = saved;
        // CHECK constraints, in source order.
        let mut sc_chk = sc;
        sc_chk.flags = F_DDL | F_IGNOREDB;
        self.collect = collect_check;
        let mut r = Ok(());
        for c in &ct.columns {
            for k in &c.constraints {
                if let ColumnConstraint::Check(e, _) = k
                    && r.is_ok()
                {
                    r = self.expr(e, &sc_chk);
                }
            }
        }
        for k in &ct.constraints {
            if let TableConstraint::Check(e, _) = k
                && r.is_ok()
            {
                r = self.expr(e, &sc_chk);
            }
        }
        // Generated columns (sqlite3EndTable): a resolution error does not
        // stop the loop, and since sqlite3ErrorMsg replaces the pending
        // message, the last error raised is the one reported.
        self.collect = collect_exprs;
        let (mut n_gen, mut n_ng) = (0usize, 0usize);
        for c in &ct.columns {
            let mut generated = false;
            for k in &c.constraints {
                if let ColumnConstraint::Generated { expr, .. } = k {
                    generated = true;
                    let e = self.expr(expr, &sc);
                    if e.is_err() {
                        r = e;
                    }
                }
            }
            if generated {
                n_gen += 1;
            } else {
                n_ng += 1;
            }
        }
        self.collect = saved;
        if n_gen > 0 && n_ng == 0 {
            return msg("must have at least one non-generated column".into());
        }
        r
    }

    /// The parse actions of a `CREATE INDEX` (`sqlite3CreateIndex`).
    fn create_index(
        &mut self,
        ci: &'a CreateIndex,
        collect_cols: bool,
        collect_where: bool,
    ) -> RResult<()> {
        let idx = self.find_table(&ci.table, None)?;
        match self.cat.objs[idx].kind {
            Kind::View(_) => return msg("views may not be indexed".into()),
            Kind::Virtual => return msg("virtual tables may not be indexed".into()),
            Kind::Table => {}
        }
        let o = &self.cat.objs[idx];
        let (name, cols, rowid) = (o.name.clone(), o.cols.clone(), o.rowid);
        let it = [self.self_item(&name, TabId::Cat(idx), cols, rowid)];
        let saved = self.collect;
        let mut sc = Scope::new(&it, None);
        sc.flags = F_DDL | F_NOROWID;
        self.collect = collect_cols;
        let mut r = Ok(());
        for t in &ci.columns {
            if r.is_ok() {
                r = self.expr(&t.expr, &sc);
            }
        }
        if let Some(w) = &ci.where_clause
            && r.is_ok()
        {
            sc.flags = F_DDL | F_IGNOREDB;
            self.collect = collect_where;
            r = self.expr(w, &sc);
        }
        self.collect = saved;
        r
    }

    /// The parse actions of a `CREATE TRIGGER` (`sqlite3BeginTrigger`).
    fn begin_trigger(&mut self, tr: &'a CreateTrigger) -> RResult<()> {
        let idx = self.find_table(&tr.table, None)?;
        let o = &self.cat.objs[idx];
        if matches!(o.kind, Kind::Virtual) {
            return msg("cannot create triggers on virtual tables".into());
        }
        if o.name.len() >= 7 && o.name[..7].eq_ignore_ascii_case("sqlite_") {
            return msg("cannot create trigger on system table".into());
        }
        let is_view = matches!(o.kind, Kind::View(_));
        match tr.timing {
            TriggerTiming::InsteadOf if !is_view => msg(format!(
                "cannot create INSTEAD OF trigger on table: {}",
                tr.table
            )),
            TriggerTiming::Before | TriggerTiming::After if is_view => msg(format!(
                "cannot create {} trigger on view: {}",
                if tr.timing == TriggerTiming::Before {
                    "BEFORE"
                } else {
                    "AFTER"
                },
                tr.table
            )),
            _ => Ok(()),
        }
    }

    /// A trigger step's target table (`pStep->pSrc->a[0]`).
    fn step_target(
        &mut self,
        name: &'a String,
        schema: Option<&str>,
        alias: Option<&'a str>,
    ) -> RResult<Item<'a>> {
        let idx = self.find_table(name, schema)?;
        let cols = match self.cat.objs[idx].kind {
            Kind::Virtual => return Err(RErr::Unsupported("vm: ALTER over a virtual table")),
            Kind::View(_) => self.view_columns(idx)?,
            Kind::Table => self.cat.objs[idx].cols.clone(),
        };
        let mut it = self.cat_item(idx, cols);
        it.name_key = Some(name);
        it.alias = alias;
        Ok(it)
    }

    /// `renameResolveTrigger` (+ the walk, as `collect` is set).
    fn resolve_trigger(&mut self, tr: &'a CreateTrigger) -> RResult<()> {
        let idx = self.find_table(&tr.table, None)?;
        let (cols, rowid) = match self.cat.objs[idx].kind {
            Kind::Virtual => return Err(RErr::Unsupported("vm: ALTER over a virtual table")),
            Kind::View(_) => (self.view_columns(idx)?, false),
            Kind::Table => (self.cat.objs[idx].cols.clone(), self.cat.objs[idx].rowid),
        };
        self.trigger = Some(TrigTab {
            tab: TabId::Cat(idx),
            cols,
            rowid,
            op: match tr.event {
                TriggerEvent::Insert => TrigOp::Insert,
                TriggerEvent::Update(_) => TrigOp::Update,
                TriggerEvent::Delete => TrigOp::Delete,
            },
        });
        let empty = Scope::new(&[], None);
        if let Some(w) = &tr.when {
            self.expr(w, &empty)?;
        }
        for st in &tr.body {
            match st {
                Statement::Select(s) => {
                    self.prep_select(s, Some(&empty))?;
                }
                Statement::Insert(ins) => {
                    if !ins.ctes.is_empty() || !ins.returning.is_empty() {
                        return Err(RErr::Unsupported("vm: ALTER over a trigger step shape"));
                    }
                    match &ins.source {
                        ast::InsertSource::Select(s) => {
                            self.prep_select(s, Some(&empty))?;
                        }
                        ast::InsertSource::Values(rows) => {
                            for row in rows {
                                for e in row {
                                    self.expr(e, &empty)?;
                                }
                            }
                        }
                        ast::InsertSource::DefaultValues => {}
                    }
                    let items = [self.step_target(&ins.table, ins.schema.as_deref(), None)?];
                    for u in &ins.upsert {
                        let mut sc = Scope::new(&items, None);
                        sc.upsert = Some(&items[0]);
                        for n in &u.target {
                            self.column_ref(None, &sc, None, None, n)?;
                        }
                        if let UpsertAction::Update {
                            assignments,
                            where_clause,
                        } = &u.action
                        {
                            for (_, e) in assignments {
                                self.expr(e, &sc)?;
                            }
                            if let Some(w) = where_clause {
                                self.expr(w, &sc)?;
                            }
                        }
                        if let Some(w) = &u.target_where {
                            self.expr(w, &sc)?;
                        }
                    }
                }
                Statement::Update(up) => {
                    if !up.ctes.is_empty()
                        || !up.order_by.is_empty()
                        || up.limit.is_some()
                        || !up.returning.is_empty()
                    {
                        return Err(RErr::Unsupported("vm: ALTER over a trigger step shape"));
                    }
                    let mut items = self.expand_from(up.from.as_ref(), None)?;
                    items.push(self.step_target(
                        &up.table,
                        up.schema.as_deref(),
                        up.alias.as_deref(),
                    )?);
                    if self.collect {
                        // The walker visits the subqueries of the step's FROM
                        // only (the step itself is not a SELECT).
                    }
                    let sc = Scope::new(&items, None);
                    for (_, e) in &up.assignments {
                        self.expr(e, &sc)?;
                    }
                    for (_, s) in &up.row_assignments {
                        self.prep_select(s, Some(&sc))?;
                    }
                    let n = items.len();
                    let sc_on = Scope::new(&items[..n - 1], None);
                    if let Some(f) = &up.from {
                        for j in &f.joins {
                            if let Some(on) = &j.on {
                                self.expr(on, &sc_on)?;
                            }
                        }
                    }
                    if let Some(w) = &up.where_clause {
                        self.expr(w, &sc)?;
                    }
                }
                Statement::Delete(d) => {
                    if !d.ctes.is_empty()
                        || !d.order_by.is_empty()
                        || d.limit.is_some()
                        || !d.returning.is_empty()
                    {
                        return Err(RErr::Unsupported("vm: ALTER over a trigger step shape"));
                    }
                    let items =
                        [self.step_target(&d.table, d.schema.as_deref(), d.alias.as_deref())?];
                    let sc = Scope::new(&items, None);
                    if let Some(w) = &d.where_clause {
                        self.expr(w, &sc)?;
                    }
                }
                _ => return Err(RErr::Unsupported("vm: ALTER over a trigger step shape")),
            }
        }
        Ok(())
    }

    /// The step tables of a trigger (`pStep->pSrc` names that are not
    /// subqueries).
    fn step_tables(tr: &'a CreateTrigger) -> Vec<&'a String> {
        let mut v = Vec::new();
        for st in &tr.body {
            match st {
                Statement::Insert(i) => v.push(&i.table),
                Statement::Delete(d) => v.push(&d.table),
                Statement::Update(u) => {
                    v.push(&u.table);
                    if let Some(f) = &u.from {
                        for t in core::iter::once(&f.first).chain(f.joins.iter().map(|j| &j.table))
                        {
                            if t.subquery.is_none() {
                                v.push(&t.name);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        v
    }

    /// `renameParseSql`'s parse actions for the object.
    fn parse_actions(&mut self, st: &'a Statement) -> RResult<()> {
        match st {
            Statement::CreateTable(ct) => {
                let legacy = self.flags.legacy_alter;
                let (exprs, check) = match self.mode {
                    Mode::Column => {
                        let own = ct.name.eq_ignore_ascii_case(&self.z_table_for_column());
                        if own {
                            self.target = Some(TabId::New);
                        }
                        (own, own)
                    }
                    Mode::Table => {
                        let own = ct.name.eq_ignore_ascii_case(&self.z_old);
                        if own {
                            self.target = Some(TabId::New);
                        }
                        (false, own && !legacy)
                    }
                    Mode::Quotefix => (true, true),
                    Mode::Test => (false, false),
                };
                self.create_table(ct, exprs, check)
            }
            Statement::CreateIndex(ci) => {
                let legacy = self.flags.legacy_alter;
                let (cols, wh) = match self.mode {
                    Mode::Column | Mode::Quotefix => (true, true),
                    Mode::Table => (false, !legacy),
                    Mode::Test => (false, false),
                };
                self.create_index(ci, cols, wh)
            }
            Statement::CreateTrigger(tr) => self.begin_trigger(tr),
            Statement::CreateView(_) | Statement::CreateVirtualTable(_) => Ok(()),
            _ => Err(RErr::Corrupt),
        }
    }

    /// The table of a column rename (stored in `z_table` via `join_ctx`
    /// independent state).
    fn z_table_for_column(&self) -> String {
        match self.target {
            Some(TabId::Cat(i)) => self.cat.objs[i].name.clone(),
            _ => String::new(),
        }
    }
}

// ---------------------------------------------------------------------
// The functions.
// ---------------------------------------------------------------------

/// `sqlite3_value_text`.
fn text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Integer(i) => Some(format!("{i}")),
        Value::Real(r) => Some(format!("{r}")),
        Value::Text(t) => Some(t.as_str().to_string()),
        Value::Blob(b) => Some(String::from_utf8_lossy(b).into_owned()),
    }
}

/// `sqlite3_value_int`.
fn int(v: &Value) -> i64 {
    match v {
        Value::Integer(i) => *i,
        Value::Real(r) => *r as i64,
        Value::Text(t) => t.as_str().trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// A function error of `SQLITE_CORRUPT`.
fn corrupt() -> Error {
    Error::Corrupt("malformed database schema (ALTER TABLE)".into())
}

fn unsupported(e: &RErr) -> Option<Error> {
    match e {
        RErr::Unsupported(m) => Some(Error::Unsupported(m)),
        _ => None,
    }
}

/// `renameParseSql`: the parse of `sql` and its token list.
fn rename_parse(sql: &str) -> RResult<(Statement, Vec<RenameToken>)> {
    if sql.len() < 7 || !sql.as_bytes()[..7].eq_ignore_ascii_case(b"CREATE ") {
        return Err(RErr::Corrupt);
    }
    match parse_rename(sql) {
        Ok(x) => Ok(x),
        Err(e) => Err(RErr::Msg(error_text(&e))),
    }
}

/// The `zErrMsg` of an error.
fn error_text(e: &Error) -> String {
    match e {
        Error::Error(m)
        | Error::ErrorAt(m, _)
        | Error::Parse(m)
        | Error::ParseAt(m, _)
        | Error::Corrupt(m) => m.clone(),
        other => other.to_string(),
    }
}

/// `renameColumnParseError`.
fn parse_error(z_when: &str, ty: &Value, obj: &Value, m: &str) -> Error {
    Error::Error(format!(
        "error in {} {}{}{}: {}",
        text(ty).unwrap_or_default(),
        text(obj).unwrap_or_default(),
        if z_when.is_empty() { "" } else { " " },
        z_when,
        m
    ))
}

/// `sqlite3IsIdChar`.
fn is_id_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80
}

/// `renameEditSql`.
fn edit_sql(sql: &str, mut hits: Vec<RenameToken>, z_new: Option<&str>, b_quote: bool) -> String {
    hits.sort_by_key(|t| core::cmp::Reverse(t.start));
    let src = sql.as_bytes();
    let mut out = src.to_vec();
    let quoted = z_new.map(|n| format!("\"{}\" ", n.replace('"', "\"\"")));
    for t in hits {
        let (s, e) = (t.start as usize, t.end as usize);
        let next = src.get(e).copied();
        let repl: String = match (z_new, &quoted) {
            (Some(n), Some(q)) => {
                if !b_quote && src.get(s).copied().is_some_and(is_id_char) {
                    n.to_string()
                } else if next == Some(b'"') {
                    q.clone()
                } else {
                    q[..q.len() - 1].to_string()
                }
            }
            _ => {
                let z = dequote(&sql[s..e]);
                format!(
                    "'{}'{}",
                    z.replace('\'', "''"),
                    if next == Some(b'\'') { " " } else { "" }
                )
            }
        };
        out.splice(s..e, repl.into_bytes());
    }
    String::from_utf8(out).unwrap_or_default()
}

type Arg<'x> = &'x dyn Fn(usize) -> Value;

/// `renameColumnFunc`.
fn rename_column_func(cat: &Catalog, flags: RenameFlags, arg: Arg) -> Result<Value> {
    let (Some(z_sql), Some(z_db), Some(z_table), Some(z_new)) =
        (text(&arg(0)), text(&arg(3)), text(&arg(4)), text(&arg(6)))
    else {
        return Ok(Value::Null);
    };
    let i_col = int(&arg(5));
    if i_col < 0 {
        return Ok(Value::Null);
    }
    let Some(i_db) = cat.db_index(&z_db) else {
        return Ok(Value::Null);
    };
    let obj_db = if int(&arg(8)) != 0 { 1 } else { i_db };
    let Some(tidx) = cat.find(&z_table, Some(i_db)) else {
        return Ok(Value::Null);
    };
    if matches!(cat.objs[tidx].kind, Kind::Virtual) || i_col as usize >= cat.objs[tidx].cols.len() {
        return Ok(Value::Null);
    }
    let z_old = cat.objs[tidx].cols[i_col as usize].clone();
    let b_quote = int(&arg(7)) != 0;
    let fail = |e: RErr| -> Result<Value> {
        match e {
            RErr::Unsupported(m) => Err(Error::Unsupported(m)),
            RErr::Corrupt => Err(corrupt()),
            RErr::Msg(m) => {
                if flags.writable_schema {
                    Ok(arg(0))
                } else {
                    Err(parse_error("", &arg(1), &arg(2), &m))
                }
            }
        }
    };
    let (stmt, tokens) = match rename_parse(&z_sql) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let mut r = R::new(cat, obj_db, flags, &z_sql, &tokens);
    r.mode = Mode::Column;
    r.target = Some(TabId::Cat(tidx));
    r.t_icol = i_col as i32;
    r.z_old = z_old.clone();
    let res = (|| -> RResult<()> {
        r.parse_actions(&stmt)?;
        match &stmt {
            Statement::CreateView(v) => {
                r.join_ctx = Some((true, v.name.clone()));
                r.collect = true;
                r.prep_select(&v.select, None)?;
            }
            Statement::CreateTable(ct) => {
                let own = ct.name.eq_ignore_ascii_case(&z_table);
                if own {
                    if let Some(c) = ct.columns.get(i_col as usize) {
                        r.hit(&c.name);
                    }
                    for k in &ct.constraints {
                        if let TableConstraint::ForeignKey(fk) = k {
                            for n in &fk.columns {
                                if ct
                                    .columns
                                    .iter()
                                    .position(|c| c.name.eq_ignore_ascii_case(n))
                                    == Some(i_col as usize)
                                {
                                    r.hit(n);
                                }
                            }
                        }
                    }
                }
                let fks = ct
                    .columns
                    .iter()
                    .flat_map(|c| c.constraints.iter())
                    .filter_map(|k| match k {
                        ColumnConstraint::References(fk) => Some(fk),
                        _ => None,
                    })
                    .chain(ct.constraints.iter().filter_map(|k| match k {
                        TableConstraint::ForeignKey(fk) => Some(fk),
                        _ => None,
                    }));
                for fk in fks {
                    if fk.ref_table.eq_ignore_ascii_case(&z_table) {
                        for n in &fk.ref_columns {
                            if n.eq_ignore_ascii_case(&z_old) {
                                r.hit(n);
                            }
                        }
                    }
                }
            }
            Statement::CreateTrigger(tr) => {
                r.join_ctx = Some((false, tr.name.clone()));
                r.collect = true;
                r.resolve_trigger(tr)?;
                let target = Some(TabId::Cat(tidx));
                for st in &tr.body {
                    let (tname, tschema, names): (&String, Option<&str>, Vec<&String>) = match st {
                        Statement::Insert(i) => {
                            let mut v: Vec<&String> = i.columns.iter().collect();
                            for u in &i.upsert {
                                if let UpsertAction::Update { assignments, .. } = &u.action {
                                    v.extend(assignments.iter().map(|(n, _)| n));
                                }
                            }
                            (&i.table, i.schema.as_deref(), v)
                        }
                        Statement::Update(u) => {
                            let mut v: Vec<&String> =
                                u.assignments.iter().map(|(n, _)| n).collect();
                            for (ns, _) in &u.row_assignments {
                                v.extend(ns.iter());
                            }
                            (&u.table, u.schema.as_deref(), v)
                        }
                        _ => continue,
                    };
                    if r.find_table(tname, tschema).ok().map(TabId::Cat) == target {
                        for n in names {
                            if n.eq_ignore_ascii_case(&z_old) {
                                r.hit(n);
                            }
                        }
                    }
                }
                if r.trigger.as_ref().map(|t| t.tab) == target
                    && let TriggerEvent::Update(cols) = &tr.event
                {
                    for n in cols {
                        if n.eq_ignore_ascii_case(&z_old) {
                            r.hit(n);
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    })();
    if let Err(e) = res {
        return fail(e);
    }
    if let Some(m) = r.join_err.take() {
        return Err(Error::Error(m));
    }
    let hits = core::mem::take(&mut r.hits);
    Ok(Value::Text(
        edit_sql(&z_sql, hits, Some(&z_new), b_quote).into(),
    ))
}

/// `renameTableFunc`.
fn rename_table_func(cat: &Catalog, flags: RenameFlags, arg: Arg) -> Result<Value> {
    let (Some(z_db), Some(z_input), Some(z_old), Some(z_new)) =
        (text(&arg(0)), text(&arg(3)), text(&arg(4)), text(&arg(5)))
    else {
        return Ok(Value::Null);
    };
    let Some(i_db) = cat.db_index(&z_db) else {
        return Ok(Value::Null);
    };
    let obj_db = if int(&arg(6)) != 0 { 1 } else { i_db };
    let legacy = flags.legacy_alter;
    let fail = |e: RErr| -> Result<Value> {
        match e {
            RErr::Unsupported(m) => Err(Error::Unsupported(m)),
            RErr::Corrupt => Err(corrupt()),
            RErr::Msg(m) => {
                if flags.writable_schema {
                    Ok(arg(3))
                } else {
                    Err(parse_error("", &arg(1), &arg(2), &m))
                }
            }
        }
    };
    let (stmt, tokens) = match rename_parse(&z_input) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let tidx = cat.find(&z_old, Some(i_db));
    let mut r = R::new(cat, obj_db, flags, &z_input, &tokens);
    r.mode = Mode::Table;
    r.target = tidx.map(TabId::Cat);
    r.z_old = z_old.clone();
    let res = (|| -> RResult<()> {
        r.parse_actions(&stmt)?;
        match &stmt {
            Statement::CreateView(v) => {
                if !legacy {
                    r.collect = true;
                    r.prep_select(&v.select, None)?;
                }
            }
            Statement::CreateTable(ct) => {
                if !legacy || flags.foreign_keys {
                    let fks = ct
                        .columns
                        .iter()
                        .flat_map(|c| c.constraints.iter())
                        .filter_map(|k| match k {
                            ColumnConstraint::References(fk) => Some(fk),
                            _ => None,
                        })
                        .chain(ct.constraints.iter().filter_map(|k| match k {
                            TableConstraint::ForeignKey(fk) => Some(fk),
                            _ => None,
                        }));
                    for fk in fks {
                        if fk.ref_table.eq_ignore_ascii_case(&z_old) {
                            r.hit(&fk.ref_table);
                        }
                    }
                }
                if ct.name.eq_ignore_ascii_case(&z_old) {
                    r.hit(&ct.name);
                }
            }
            Statement::CreateVirtualTable(vt) => {
                if vt.name.eq_ignore_ascii_case(&z_old) {
                    r.hit(&vt.name);
                }
            }
            Statement::CreateIndex(ci) => {
                // `pNewIndex->zName` is mapped to the `ON` table token (parse.y).
                r.hit(&ci.table);
            }
            Statement::CreateTrigger(tr) => {
                // ... the trigger's table, when it is the renamed one
                // (`sCtx.pTab->pSchema==pTrigger->pTabSchema`).
                if tr.table.eq_ignore_ascii_case(&z_old)
                    && (r.target.is_none()
                        || r.find_table(&tr.table, None).ok().map(TabId::Cat) == r.target)
                {
                    r.hit(&tr.table);
                }
                if !legacy {
                    r.collect = true;
                    r.resolve_trigger(tr)?;
                    for n in R::step_tables(tr) {
                        if r.find_table(n, None).ok().map(TabId::Cat) == r.target
                            && r.target.is_some()
                        {
                            r.hit(n);
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    })();
    if let Err(e) = res {
        return fail(e);
    }
    let hits = core::mem::take(&mut r.hits);
    Ok(Value::Text(
        edit_sql(&z_input, hits, Some(&z_new), true).into(),
    ))
}

/// `renameQuotefixFunc`.
fn rename_quotefix_func(cat: &Catalog, flags: RenameFlags, arg: Arg) -> Result<Value> {
    let (Some(z_db), Some(z_input)) = (text(&arg(0)), text(&arg(1))) else {
        return Ok(Value::Null);
    };
    let Some(obj_db) = cat.db_index(&z_db) else {
        return Ok(Value::Null);
    };
    let fail = |e: RErr| -> Result<Value> {
        match e {
            RErr::Unsupported(m) => Err(Error::Unsupported(m)),
            RErr::Msg(_) if flags.writable_schema => Ok(arg(1)),
            RErr::Msg(m) => Err(Error::Error(m)),
            RErr::Corrupt => Err(corrupt()),
        }
    };
    let (stmt, tokens) = match rename_parse(&z_input) {
        Ok(x) => x,
        Err(e) => return fail(e),
    };
    let mut r = R::new(cat, obj_db, flags, &z_input, &tokens);
    r.mode = Mode::Quotefix;
    let res = (|| -> RResult<()> {
        r.parse_actions(&stmt)?;
        match &stmt {
            Statement::CreateView(v) => {
                r.collect = true;
                r.prep_select(&v.select, None)?;
            }
            Statement::CreateTrigger(tr) => {
                r.collect = true;
                r.resolve_trigger(tr)?;
            }
            _ => {}
        }
        Ok(())
    })();
    if let Err(e) = res {
        return fail(e);
    }
    let hits = core::mem::take(&mut r.hits);
    Ok(Value::Text(edit_sql(&z_input, hits, None, false).into()))
}

/// `renameTableTest`.
fn rename_table_test(cat: &Catalog, flags: RenameFlags, arg: Arg) -> Result<Value> {
    let (Some(z_db), Some(z_input)) = (text(&arg(0)), text(&arg(1))) else {
        return Ok(Value::Null);
    };
    let Some(i_db) = cat.db_index(&z_db) else {
        return Ok(Value::Null);
    };
    let obj_db = if int(&arg(4)) != 0 { 1 } else { i_db };
    let legacy = flags.legacy_alter;
    let z_when = text(&arg(5));
    let no_dqs = int(&arg(6)) != 0;
    let parsed = rename_parse(&z_input);
    let tokens: Vec<RenameToken> = match &parsed {
        Ok((_, t)) => t.clone(),
        Err(_) => Vec::new(),
    };
    let mut r = R::new(cat, obj_db, flags, &z_input, &tokens);
    r.mode = Mode::Test;
    r.no_dqs = no_dqs;
    let mut result = Value::Null;
    let res = match &parsed {
        Err(e) => Err(e.clone()),
        Ok((stmt, _)) => (|| -> RResult<()> {
            r.parse_actions(stmt)?;
            match stmt {
                Statement::CreateView(v) if !legacy => {
                    r.prep_select(&v.select, None)?;
                }
                Statement::CreateTrigger(tr) => {
                    if !legacy {
                        r.resolve_trigger(tr)?;
                    }
                    result = Value::Integer(1);
                }
                _ => {}
            }
            Ok(())
        })(),
    };
    match res {
        Ok(()) => Ok(result),
        Err(e) => {
            if let Some(u) = unsupported(&e) {
                return Err(u);
            }
            match (&z_when, flags.writable_schema) {
                (Some(w), false) => {
                    let m = match e {
                        RErr::Msg(m) => m,
                        _ => String::new(),
                    };
                    Err(parse_error(w, &arg(2), &arg(3), &m))
                }
                _ => Ok(Value::Null),
            }
        }
    }
}

/// `dropColumnFunc`.
fn drop_column_func(_cat: &Catalog, _flags: RenameFlags, arg: Arg) -> Result<Value> {
    let Some(z_sql) = text(&arg(1)) else {
        return Err(corrupt());
    };
    let i_col = int(&arg(2));
    let (stmt, tokens) = match rename_parse(&z_sql) {
        Ok(x) => x,
        Err(RErr::Msg(m)) => return Err(Error::Error(m)),
        Err(RErr::Unsupported(m)) => return Err(Error::Unsupported(m)),
        Err(RErr::Corrupt) => return Err(corrupt()),
    };
    let Statement::CreateTable(ct) = &stmt else {
        return Err(corrupt());
    };
    let n = ct.columns.len();
    if n <= 1 || i_col < 0 || i_col as usize >= n {
        return Err(corrupt());
    }
    let i = i_col as usize;
    let tok = |s: &String| {
        let key = s.as_ptr() as usize;
        tokens.iter().find(|t| t.key == key).copied()
    };
    let (cut, end) = if i < n - 1 {
        let (Some(a), Some(b)) = (tok(&ct.columns[i].name), tok(&ct.columns[i + 1].name)) else {
            return Err(corrupt());
        };
        (a.start as usize, b.start as usize)
    } else {
        let Some(a) = tok(&ct.columns[i - 1].name) else {
            return Err(corrupt());
        };
        let toks = tokenize(&z_sql).map_err(|_| corrupt())?;
        let mut k = toks
            .iter()
            .position(|t| t.start == a.start as usize)
            .ok_or_else(corrupt)?;
        // getConstraintToken until the comma ending the previous column.
        let comma;
        loop {
            let t = toks.get(k).ok_or_else(corrupt)?;
            match t.token {
                Token::Comma => {
                    comma = t.start;
                    break;
                }
                Token::LParen => {
                    let mut depth = 1;
                    while depth > 0 {
                        k += 1;
                        match toks.get(k).ok_or_else(corrupt)?.token {
                            Token::LParen => depth += 1,
                            Token::RParen => depth -= 1,
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            k += 1;
        }
        let end = crate::vm::codegen::alter::add_col_offset(&z_sql).ok_or_else(corrupt)?;
        (comma, end)
    };
    if cut > end || end > z_sql.len() {
        return Err(corrupt());
    }
    Ok(Value::Text(
        format!("{}{}", &z_sql[..cut], &z_sql[end..]).into(),
    ))
}
