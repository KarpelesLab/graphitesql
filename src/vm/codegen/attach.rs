//! `ATTACH` / `DETACH` (attach.c `codeAttach`).
//!
//! The statement compiles to a call of the internal `sqlite_attach(file,
//! name, key)` / `sqlite_detach(name)` function and an `OP_Expire`. At run
//! time the function call hands the request to the connection, which opens
//! or closes the database (`attachFunc` / `detachFunc`).

use super::Parse;
use crate::error::Result;
use crate::sql::ast::{self, Expr, Literal};
use crate::vm::opcodes::*;
use crate::vm::schema::FuncDef;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

/// The name of the `attach_func` `FuncDef`.
pub const ATTACH_FUNC: &str = "sqlite_attach";
/// The name of the `detach_func` `FuncDef`.
pub const DETACH_FUNC: &str = "sqlite_detach";

/// `resolveAttachExpr`: a bare identifier (`TK_ID`) becomes a string; any
/// other expression is resolved with an empty name context (so a column
/// reference is `no such column`), then converted for coding.
fn attach_arg(p: &mut Parse, e: &Expr) -> Result<super::tree::Expr> {
    let e = match strip_parens(e) {
        Expr::Column {
            schema: None,
            table: None,
            column,
            ..
        } => Expr::literal(Literal::Str(column.clone())),
        _ => e.clone(),
    };
    // A parse action: a multi-row VALUES co-routine lands in the program.
    let mut x =
        super::select::sqlite3_run_parser(p, |p| super::tree::expr_from_ast(&e, &mut p.vars))?;
    let mut nc = super::resolve::NameContext {
        p_src_list: None,
        nc_flags: 0,
    };
    super::resolve::sqlite3_resolve_expr_names(p, &mut nc, &mut x)?;
    Ok(x)
}

/// `e` without the parentheses around it (SQLite builds no node for them).
fn strip_parens(mut e: &Expr) -> &Expr {
    while let Expr::Paren(inner) = e {
        e = inner;
    }
    e
}

/// `codeAttach`: code `args` (`None` is a NULL expression) into a 4-register
/// range, call `func` on the last `n_arg` of the first three, then
/// `OP_Expire expire`.
fn code_attach(
    p: &mut Parse,
    func: &str,
    n_arg: i32,
    args: [Option<super::tree::Expr>; 3],
    expire: i32,
) -> Result<()> {
    let reg_args = p.get_temp_range(4);
    for (i, a) in args.iter().enumerate() {
        let reg = reg_args + i as i32;
        match a {
            Some(x) => super::expr::sqlite3_expr_code(p, x, reg)?,
            None => {
                p.v.add_op2(OP_Null, 0, reg);
            }
        }
    }
    let def = Rc::new(FuncDef {
        name: String::from(func),
        n_arg: n_arg as i16,
        // SQLITE_UTF8 (the attach_func / detach_func FUNCTION definitions).
        func_flags: 1,
        i_arg: 0,
        x_finalize: false,
        x_value: false,
        vtab_func: None,
        fid: crate::func::Fid::Other,
    });
    super::expr::sqlite3_vdbe_add_function_call(
        p,
        0,
        reg_args + 3 - n_arg,
        reg_args + 3,
        n_arg,
        def,
        0,
    );
    p.v.add_op1(OP_Expire, expire);
    Ok(())
}

/// `ATTACH [DATABASE] file AS name [KEY key]` (`sqlite3Attach`). The
/// schema name is `name_expr` when the parser kept one (a general
/// expression), else the identifier / string `name`.
pub fn sqlite3_attach(
    p: &mut Parse,
    file: &ast::Expr,
    name: &str,
    name_expr: Option<&ast::Expr>,
    key: Option<&ast::Expr>,
) -> Result<()> {
    // The authorizer's argument: the file name, when it is a string
    // (`pAuthArg->op==TK_STRING`, after resolveAttachExpr).
    let z_auth = match strip_parens(file) {
        Expr::Literal(Literal::Str(z), _) => Some(z.clone()),
        Expr::Column {
            schema: None,
            table: None,
            column,
            ..
        } => Some(column.clone()),
        _ => None,
    };
    let file = attach_arg(p, file)?;
    let name = match name_expr {
        Some(e) => attach_arg(p, e)?,
        None => attach_arg(p, &Expr::literal(Literal::Str(String::from(name))))?,
    };
    let key = match key {
        Some(e) => Some(attach_arg(p, e)?),
        None => None,
    };
    if !auth_attach(p, super::auth::action::ATTACH, z_auth.as_deref())? {
        return Ok(());
    }
    code_attach(p, ATTACH_FUNC, 3, [Some(file), Some(name), key], 1)
}

/// The authorizer check of `codeAttach` (`SQLITE_IGNORE`: nothing is
/// coded).
fn auth_attach(p: &mut Parse, code: i32, z_arg: Option<&str>) -> Result<bool> {
    super::auth::auth_check(p, code, z_arg, None, None)
}

/// `DETACH [DATABASE] name` (`sqlite3Detach`).
pub fn sqlite3_detach(p: &mut Parse, name: &str) -> Result<()> {
    if !auth_attach(p, super::auth::action::DETACH, Some(name))? {
        return Ok(());
    }
    let name = attach_arg(p, &Expr::literal(Literal::Str(String::from(name))))?;
    code_attach(p, DETACH_FUNC, 1, [None, None, Some(name)], 0)
}

/// `DETACH [DATABASE] expr` with a general schema-name expression
/// (`sqlite3Detach`; the authorizer gets no argument, as the expression is
/// not a `TK_STRING`).
pub fn sqlite3_detach_expr(p: &mut Parse, e: &ast::Expr) -> Result<()> {
    let name = attach_arg(p, e)?;
    if !auth_attach(p, super::auth::action::DETACH, None)? {
        return Ok(());
    }
    code_attach(p, DETACH_FUNC, 1, [None, None, Some(name)], 0)
}

/// `DbFixer` (attach.c `sqlite3FixInit`): the check that a view, trigger
/// or index of database `i_db` references objects of its own database
/// only (`"%s %T cannot reference objects in database %s"`) and uses no
/// variables (`"%s cannot use variables"`). A TEMP object may reference
/// any database.
pub struct DbFixer<'a> {
    /// `db->aDb[i].zDbSName`, by database index (main, temp, attached).
    names: &'a [String],
    /// The database of the object being created.
    i_db: i32,
    /// `pFix->zType`: "view", "trigger" or "index".
    z_type: &'a str,
    /// `pFix->pName`: the object name as reported.
    z_name: &'a str,
}

impl<'a> DbFixer<'a> {
    /// `sqlite3FixInit`.
    pub fn new(names: &'a [String], i_db: i32, z_type: &'a str, z_name: &'a str) -> Self {
        DbFixer {
            names,
            i_db,
            z_type,
            z_name,
        }
    }

    /// `sqlite3FindDbName(zDb) != iDb`.
    fn other_db(&self, z: &str) -> bool {
        let i = self
            .names
            .iter()
            .position(|n| n.eq_ignore_ascii_case(z))
            .map(|i| i as i32);
        i != Some(self.i_db)
    }

    /// `fixSelectCb` on one `FROM` item, then its `ON` expression.
    fn fix_table_ref(&self, t: &ast::TableRef, on: Option<&Expr>) -> Option<String> {
        if self.i_db != 1
            && t.subquery.is_none()
            && let Some(z) = t.schema.as_deref()
            && self.other_db(z)
        {
            return Some(format!(
                "{} {} cannot reference objects in database {z}",
                self.z_type, self.z_name
            ));
        }
        on.and_then(|e| self.fix_expr(e))
    }

    /// `fixSelectCb` on a `FROM` clause.
    fn fix_from(&self, f: Option<&ast::FromClause>) -> Option<String> {
        let f = f?;
        self.fix_table_ref(&f.first, None).or_else(|| {
            f.joins
                .iter()
                .find_map(|j| self.fix_table_ref(&j.table, j.on.as_ref()))
        })
    }

    /// `sqlite3FixSelect`.
    pub fn fix_select(&self, s: &ast::Select) -> Option<String> {
        // SQLite's compound list starts at its rightmost arm (the head,
        // which carries the ORDER BY / LIMIT of the whole compound).
        let mut arms: Vec<&ast::Select> = s.compound.iter().rev().map(|(_, c)| c).collect();
        arms.push(s);
        for (k, arm) in arms.iter().enumerate() {
            if let Some(m) = self.fix_from(arm.from.as_ref()) {
                return Some(m);
            }
            if let Some(m) = arm.ctes.iter().find_map(|c| self.fix_select(&c.select)) {
                return Some(m);
            }
            let mut exprs: Vec<&Expr> = Vec::new();
            for c in &arm.columns {
                if let ast::ResultColumn::Expr { expr, .. } = c {
                    exprs.push(expr);
                }
            }
            exprs.extend(arm.where_clause.iter());
            exprs.extend(arm.group_by.iter());
            exprs.extend(arm.having.iter());
            if k == 0 {
                exprs.extend(s.order_by.iter().map(|o| &o.expr));
                exprs.extend(s.limit.iter());
                exprs.extend(s.offset.iter());
            }
            if let Some(m) = exprs.into_iter().find_map(|e| self.fix_expr(e)) {
                return Some(m);
            }
            if let Some(m) = arm.window_defs.iter().find_map(|(_, w)| self.fix_window(w)) {
                return Some(m);
            }
            if let Some(f) = &arm.from {
                let items = core::iter::once(&f.first).chain(f.joins.iter().map(|j| &j.table));
                for t in items {
                    if let Some(sub) = &t.subquery
                        && let Some(m) = self.fix_select(sub)
                    {
                        return Some(m);
                    }
                    if let Some(args) = &t.tvf_args
                        && let Some(m) = args.iter().find_map(|e| self.fix_expr(e))
                    {
                        return Some(m);
                    }
                }
            }
        }
        None
    }

    /// `sqlite3FixExpr`: variables, and the subqueries of the expression.
    pub fn fix_expr(&self, e: &Expr) -> Option<String> {
        let mut err = None;
        ast::walk_shallow(e, &mut |x| {
            if err.is_some() {
                return;
            }
            err = match x {
                Expr::Parameter(_, _) => Some(format!("{} cannot use variables", self.z_type)),
                Expr::Subquery(s) | Expr::Exists { select: s, .. } => self.fix_select(s),
                Expr::InSelect { select, .. } => self.fix_select(select),
                // The parts of a call that are not its arguments: the
                // FILTER, the aggregate ORDER BY and the window.
                Expr::Function {
                    filter,
                    order_by,
                    over,
                    ..
                } => filter
                    .as_deref()
                    .and_then(|f| self.fix_expr(f))
                    .or_else(|| order_by.iter().find_map(|o| self.fix_expr(&o.expr)))
                    .or_else(|| over.as_ref().and_then(|w| self.fix_window(w))),
                _ => None,
            };
        });
        err
    }

    /// `sqlite3FixExprList` over a window's PARTITION BY / ORDER BY and
    /// frame bounds.
    fn fix_window(&self, w: &ast::WindowSpec) -> Option<String> {
        let bound = |b: &ast::FrameBound| match b {
            ast::FrameBound::Preceding(e) | ast::FrameBound::Following(e) => self.fix_expr(e),
            _ => None,
        };
        w.partition_by
            .iter()
            .find_map(|e| self.fix_expr(e))
            .or_else(|| w.order_by.iter().find_map(|o| self.fix_expr(&o.expr)))
            .or_else(|| {
                w.frame
                    .as_ref()
                    .and_then(|f| bound(&f.start).or_else(|| bound(&f.end)))
            })
    }

    /// `sqlite3FixTriggerStep` on one step of a trigger body.
    pub fn fix_trigger_step(&self, s: &ast::Statement) -> Option<String> {
        use ast::Statement as S;
        let opt = |e: &Option<Expr>| e.as_ref().and_then(|e| self.fix_expr(e));
        let upserts = |u: &[ast::Upsert]| {
            u.iter().find_map(|u| {
                opt(&u.target_where).or_else(|| match &u.action {
                    ast::UpsertAction::Nothing => None,
                    ast::UpsertAction::Update {
                        assignments,
                        where_clause,
                    } => assignments
                        .iter()
                        .find_map(|(_, e)| self.fix_expr(e))
                        .or_else(|| {
                            u.row_assignments
                                .iter()
                                .find_map(|(_, s)| self.fix_select(s))
                        })
                        .or_else(|| opt(where_clause)),
                })
            })
        };
        match s {
            S::Select(sel) => self.fix_select(sel),
            S::Insert(i) => match &i.source {
                ast::InsertSource::Select(sel) => self.fix_select(sel),
                ast::InsertSource::Values(rows) => {
                    rows.iter().flatten().find_map(|e| self.fix_expr(e))
                }
                ast::InsertSource::DefaultValues => None,
            }
            .or_else(|| upserts(&i.upsert)),
            S::Update(u) => opt(&u.where_clause)
                .or_else(|| u.assignments.iter().find_map(|(_, e)| self.fix_expr(e)))
                .or_else(|| {
                    u.row_assignments
                        .iter()
                        .find_map(|(_, s)| self.fix_select(s))
                })
                .or_else(|| self.fix_from(u.from.as_ref())),
            S::Delete(d) => opt(&d.where_clause),
            _ => None,
        }
    }
}

/// Whether a view's `SELECT` uses a variable (`pParse->nVar > 0`:
/// "parameters are not allowed in views").
pub fn select_has_variables(s: &ast::Select) -> bool {
    let names = [String::from("main")];
    DbFixer::new(&names, 1, "", "").fix_select(s).is_some()
}

/// The `sqlite3FixSelect` / `sqlite3FixTriggerStep` checks of a `CREATE
/// VIEW` / `CREATE TRIGGER` (and `sqlite3CreateView`'s "parameters are not
/// allowed in views") of database `i_db`: the error to report, if any.
/// `sql` is the statement text (the offsets of the view errors' carets);
/// `names` lists the database names by index.
pub fn sqlite3_fix_create(
    stmt: &ast::Statement,
    sql: &str,
    names: &[String],
    i_db: i32,
) -> Option<crate::error::Error> {
    use crate::error::Error as E;
    match stmt {
        ast::Statement::CreateView(cv) => {
            if select_has_variables(&cv.select) {
                return Some(E::ErrorAt(
                    String::from("parameters are not allowed in views"),
                    usize::MAX,
                ));
            }
            let (name, ofs) =
                create_name_token(sql, "view").unwrap_or((cv.name.clone(), usize::MAX));
            DbFixer::new(names, i_db, "view", &name)
                .fix_select(&cv.select)
                .map(|m| E::ErrorAt(m, ofs))
        }
        ast::Statement::CreateTrigger(ct) => {
            let fixer = DbFixer::new(names, i_db, "trigger", &ct.name);
            ct.body
                .iter()
                .find_map(|s| fixer.fix_trigger_step(s))
                .or_else(|| ct.when.as_ref().and_then(|w| fixer.fix_expr(w)))
                .map(|m| E::ErrorAt(m, usize::MAX))
        }
        _ => None,
    }
}

/// The object-name token of a `CREATE … kw [IF NOT EXISTS] [db.]name`
/// statement: its text and offset in `sql`.
pub fn create_name_token(sql: &str, kw: &str) -> Option<(String, usize)> {
    let toks = crate::sql::token::tokenize(sql).ok()?;
    let word = |i: usize, w: &str| {
        toks.get(i)
            .is_some_and(|t| sql[t.start..t.end].eq_ignore_ascii_case(w))
    };
    let mut i = (0..toks.len()).find(|&i| word(i, kw))? + 1;
    if word(i, "if") && word(i + 1, "not") && word(i + 2, "exists") {
        i += 3;
    }
    if toks
        .get(i + 1)
        .is_some_and(|t| t.token == crate::sql::token::Token::Dot)
    {
        i += 2;
    }
    toks.get(i)
        .map(|t| (String::from(&sql[t.start..t.end]), t.start))
}
