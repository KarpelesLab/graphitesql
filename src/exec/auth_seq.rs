//! The authorizer's call sequence: which `sqlite3_set_authorizer` callbacks a
//! statement triggers while it is prepared, with SQLite's arguments and in
//! SQLite's order (what the `sqlite3` shell prints under `.auth on`).
//!
//! SQLite consults the authorizer from its parser, name resolver and code
//! generator, so the sequence mirrors those phases:
//!
//! * the statement-level action (`SELECT`, `INSERT t`, `CREATE_TABLE t`, …);
//! * name resolution, which authorizes each resolved column (`READ`) and
//!   function call (`FUNCTION`) in `resolveSelectStep` order: `LIMIT`, `FROM`
//!   subqueries (with the view / CTE name as the context argument), the result
//!   list, `HAVING`, `WHERE` (then the `ON` terms it absorbed), table-function
//!   arguments, `ORDER BY`, `GROUP BY` — a compound's arms right to left;
//! * code generation: a `SELECT` per flattened or coded subquery and a
//!   `READ tbl ''` for each `FROM` table none of whose columns is used;
//! * the nested statements SQLite runs on its schema table for DDL
//!   (`INSERT`/`UPDATE`/`DELETE` of `sqlite_master`, …) and the compiled
//!   trigger programs of DML (context argument: the trigger name).
//!
//! Not reproduced: the `FUNCTION` checks SQLite makes when it codes a read of
//! a column whose `DEFAULT` calls a function, the internal statements of
//! `ALTER TABLE`, and SQLite's hash order for `ANALYZE` / `REINDEX` of a whole
//! database (graphite uses schema order).

use super::{Connection, DbRef, auth_action as a};
use crate::schema::ObjectType;
use crate::sql::ast::{
    ColumnConstraint, CreateTable, CreateTrigger, Cte, Expr, InsertSource, Literal, OrderTerm,
    ResultColumn, Select, Statement, TableConstraint, TableRef, TriggerEvent, TriggerTiming,
    UpsertAction,
};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// One authorizer call: action code, the two arguments, the database name and
/// the innermost trigger or view context.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Ev {
    pub(super) code: i32,
    pub(super) a1: Option<String>,
    pub(super) a2: Option<String>,
    pub(super) db: Option<String>,
    pub(super) ctx: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// A real table: its column reads are authorized.
    Table,
    /// A view: reads of its columns are authorized under the view's name.
    View,
    /// A subquery or CTE: no authorization of its columns.
    Sub,
}

/// A `FROM` source in a name-resolution scope.
struct Src {
    /// The name a qualifier matches (the alias, else the table name).
    name: String,
    /// The table / view name reported in `READ`.
    real: String,
    /// The database name reported in `READ`.
    db: Option<String>,
    /// The database name reported for an unused table (`READ tbl ''`): the
    /// qualifier as written, or the view's database for a table read inside
    /// a view.
    written_db: Option<String>,
    cols: Vec<String>,
    /// The column name a rowid reference reads (`ROWID` or the INTEGER
    /// PRIMARY KEY), `None` without a rowid.
    rowid: Option<String>,
    kind: Kind,
    /// Only reachable through its qualifier (`new`/`old`/`excluded`).
    qual_only: bool,
    /// Columns a `*` skips (the right-hand copies of `USING`/`NATURAL` columns).
    star_skip: Vec<String>,
    used_result: bool,
    used_other: bool,
    /// The resolved subquery / view / CTE body.
    sub: Option<SelOut>,
    /// The codegen context of the subquery (its name, else the outer context).
    sub_ctx: Option<String>,
    flatten: bool,
}

impl Src {
    fn pseudo(name: &str, cols: Vec<String>) -> Src {
        Src {
            name: name.into(),
            real: String::new(),
            db: None,
            written_db: None,
            cols,
            rowid: None,
            kind: Kind::Sub,
            qual_only: true,
            star_skip: Vec::new(),
            used_result: false,
            used_other: false,
            sub: None,
            sub_ctx: None,
            flatten: false,
        }
    }
}

/// A name-resolution scope (one `SELECT` core, or a DML statement's target).
#[derive(Default)]
struct Scope {
    srcs: Vec<Src>,
    /// `AS` aliases of the result list, usable from `WHERE`/`GROUP BY`/….
    aliases: Vec<(String, Expr)>,
    use_alias: bool,
    in_result: bool,
    /// Deferred codegen calls of expression subqueries resolved in this scope.
    post: Vec<Ev>,
    /// Correlated `EXISTS` terms of `WHERE`, which SQLite turns into joins.
    exists_joins: Vec<SelOut>,
}

/// The deferred code-generation calls of a resolved `SELECT`.
#[derive(Default)]
struct SelOut {
    pre: Vec<Ev>,
    items: Vec<Item>,
    post: Vec<Ev>,
    /// Whether SQLite could flatten it into an outer query.
    simple: bool,
    /// Whether it references a column of an enclosing query.
    correlated: bool,
}

enum Item {
    /// A `FROM` table: `READ tbl ''` when none of its columns is used.
    Unused {
        ev: Ev,
        used_result: bool,
        used_other: bool,
    },
    Evs(Vec<Ev>),
}

impl SelOut {
    fn into_events(self) -> Vec<Ev> {
        let mut out = self.pre;
        for it in self.items {
            match it {
                Item::Unused {
                    ev,
                    used_result,
                    used_other,
                } => {
                    if !used_result && !used_other {
                        out.push(ev);
                    }
                }
                Item::Evs(v) => out.extend(v),
            }
        }
        out.extend(self.post);
        out
    }
}

fn ev(code: i32, a1: Option<&str>, a2: Option<&str>, db: Option<&str>, ctx: &Option<String>) -> Ev {
    Ev {
        code,
        a1: a1.map(String::from),
        a2: a2.map(String::from),
        db: db.map(String::from),
        ctx: ctx.clone(),
    }
}

fn master_name(db: &str) -> &'static str {
    if db.eq_ignore_ascii_case("temp") {
        "sqlite_temp_master"
    } else {
        "sqlite_master"
    }
}

const BUILTIN_AGGREGATES: &[&str] = &[
    "avg",
    "count",
    "group_concat",
    "string_agg",
    "sum",
    "total",
    "json_group_array",
    "json_group_object",
    "jsonb_group_array",
    "jsonb_group_object",
    "median",
    "percentile",
    "percentile_cont",
    "percentile_disc",
];

/// The columns of the built-in table-valued functions.
fn tvf_columns(name: &str) -> Vec<String> {
    let cols: &[&str] = match name.to_ascii_lowercase().as_str() {
        "json_each" | "json_tree" | "jsonb_each" | "jsonb_tree" => &[
            "key", "value", "type", "atom", "id", "parent", "fullkey", "path", "json", "root",
        ],
        "generate_series" => &["value", "start", "stop", "step"],
        _ => &[],
    };
    cols.iter().map(|s| String::from(*s)).collect()
}

/// The hidden (argument) columns of the built-in table-valued functions.
fn tvf_hidden(name: &str) -> Vec<String> {
    let cols: &[&str] = match name.to_ascii_lowercase().as_str() {
        "json_each" | "json_tree" | "jsonb_each" | "jsonb_tree" => &["json", "root"],
        "generate_series" => &["start", "stop", "step"],
        _ => &[],
    };
    cols.iter().map(|s| String::from(*s)).collect()
}

struct Gen<'c> {
    conn: &'c Connection,
    out: Vec<Ev>,
    ctx: Option<String>,
    scopes: Vec<Scope>,
    ctes: Vec<Cte>,
    /// CTEs / views being expanded (recursion guard).
    expanding: Vec<String>,
    /// Triggers being compiled (recursion guard).
    triggers: Vec<String>,
    /// Inside a view body: unused tables report the view's database.
    view_db: Option<String>,
    /// For each query being resolved: the scope depth it starts at, and
    /// whether it referenced an outer scope (is correlated).
    sel_bases: Vec<(usize, bool)>,
}

/// A table or view found in the catalog.
struct Obj {
    db: String,
    is_view: bool,
    name: String,
    cols: Vec<String>,
    rowid: Option<String>,
    view: Option<(Vec<String>, Select)>,
    defaults: Vec<Option<Expr>>,
    autoincrement: bool,
}

impl<'c> Gen<'c> {
    fn push(&mut self, code: i32, a1: Option<&str>, a2: Option<&str>, db: Option<&str>) {
        let e = ev(code, a1, a2, db, &self.ctx);
        self.out.push(e);
    }

    fn db_refs(&self) -> Vec<DbRef> {
        let mut v = Vec::new();
        if self.conn.temp_db.is_some() {
            v.push(DbRef::Temp);
        }
        v.push(DbRef::Main);
        for i in 0..self.conn.attached.len() {
            v.push(DbRef::Attached(i));
        }
        v
    }

    /// The database a (possibly qualified) object name lives in.
    fn locate(&self, schema: Option<&str>, name: &str, ty: &[ObjectType]) -> Option<DbRef> {
        let cands = match schema {
            Some(q) => alloc::vec![self.conn.resolve_db(Some(q)).ok()?],
            None => self.db_refs(),
        };
        cands.into_iter().find(|&r| {
            (r != DbRef::Temp || self.conn.temp_db.is_some())
                && self
                    .conn
                    .db_parts(r)
                    .0
                    .objects()
                    .iter()
                    .any(|o| ty.contains(&o.obj_type) && o.name.eq_ignore_ascii_case(name))
        })
    }

    fn lookup(&self, schema: Option<&str>, name: &str) -> Option<Obj> {
        let lname = name.to_ascii_lowercase();
        if matches!(lname.as_str(), "sqlite_master" | "sqlite_schema")
            || matches!(lname.as_str(), "sqlite_temp_master" | "sqlite_temp_schema")
        {
            let temp =
                lname.contains("temp") || schema.is_some_and(|s| s.eq_ignore_ascii_case("temp"));
            let db = match schema {
                Some(s) if !temp => self
                    .conn
                    .resolve_db(Some(s))
                    .map(|r| self.conn.db_label(r))
                    .ok()?,
                _ if temp => "temp".into(),
                _ => "main".into(),
            };
            return Some(Obj {
                name: master_name(&db).into(),
                db,
                is_view: false,
                cols: ["type", "name", "tbl_name", "rootpage", "sql"]
                    .iter()
                    .map(|s| String::from(*s))
                    .collect(),
                rowid: Some("ROWID".into()),
                view: None,
                defaults: Vec::new(),
                autoincrement: false,
            });
        }
        let r = self.locate(schema, name, &[ObjectType::Table, ObjectType::View])?;
        let schema_ref = self.conn.db_parts(r).0;
        let o = schema_ref.objects().iter().find(|o| {
            matches!(o.obj_type, ObjectType::Table | ObjectType::View)
                && o.name.eq_ignore_ascii_case(name)
        })?;
        let db = self.conn.db_label(r);
        if o.obj_type == ObjectType::View {
            let stmt = schema_ref.parse_sql(o.sql.as_deref()?).ok()?;
            let Statement::CreateView(cv) = &*stmt else {
                return None;
            };
            return Some(Obj {
                db,
                is_view: true,
                name: o.name.clone(),
                cols: Vec::new(),
                rowid: None,
                view: Some((cv.columns.clone(), (*cv.select).clone())),
                defaults: Vec::new(),
                autoincrement: false,
            });
        }
        let meta = self.conn.table_meta_in(schema_ref, &o.name, None).ok()?;
        let rowid = if meta.without_rowid {
            None
        } else {
            Some(match meta.ipk {
                Some(i) => meta.columns[i].name.clone(),
                None => "ROWID".into(),
            })
        };
        Some(Obj {
            db,
            is_view: false,
            name: o.name.clone(),
            cols: meta.columns.iter().map(|c| c.name.clone()).collect(),
            rowid,
            view: None,
            defaults: meta.defaults.clone(),
            autoincrement: meta.autoincrement,
        })
    }

    fn function_event(&mut self, name: &str) {
        let lname = name.to_ascii_lowercase();
        if self.conn.function_known(&lname) {
            self.push(a::FUNCTION, None, Some(&lname), None);
        }
    }

    fn is_aggregate_call(&self, e: &Expr) -> bool {
        let mut agg = false;
        super::window::visit(e, &mut |n| {
            if let Expr::Function {
                name, args, over, ..
            } = n
                && over.is_none()
            {
                let l = name.to_ascii_lowercase();
                agg |= BUILTIN_AGGREGATES.contains(&l.as_str())
                    || (matches!(l.as_str(), "min" | "max") && args.len() == 1)
                    || self.conn.aggregates.contains_key(&l);
            }
        });
        agg
    }

    // ---- expressions -------------------------------------------------------

    fn expr(&mut self, e: &Expr) {
        match e {
            Expr::Literal(_) | Expr::Parameter(_) => {}
            Expr::Column {
                schema,
                table,
                column,
                ..
            } => self.column(schema.as_deref(), table.as_deref(), column),
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Collate { expr, .. }
            | Expr::Paren(expr) => self.expr(expr),
            Expr::Binary { left, right, .. } => {
                self.expr(left);
                self.expr(right);
            }
            Expr::Function {
                name,
                args,
                filter,
                order_by,
                over,
                ..
            } => {
                self.function_event(name);
                for x in args {
                    self.expr(x);
                }
                if let Some(f) = filter {
                    self.expr(f);
                }
                self.order_terms(order_by);
                if let Some(w) = over {
                    for x in &w.partition_by {
                        self.expr(x);
                    }
                    self.order_terms(&w.order_by);
                }
            }
            Expr::InList { expr, list, .. } => {
                self.expr(expr);
                for x in list {
                    self.expr(x);
                }
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.expr(expr);
                self.expr(low);
                self.expr(high);
            }
            Expr::Case {
                operand,
                when_then,
                else_result,
            } => {
                if let Some(o) = operand {
                    self.expr(o);
                }
                for (w, t) in when_then {
                    self.expr(w);
                    self.expr(t);
                }
                if let Some(x) = else_result {
                    self.expr(x);
                }
            }
            Expr::RowValue(items) => {
                for x in items {
                    self.expr(x);
                }
            }
            Expr::Subquery(s) | Expr::Exists { select: s, .. } => self.expr_subquery(s),
            Expr::InSelect { expr, select, .. } => {
                // The subquery is resolved before the left operand.
                if self.in_uses_btree(select) {
                    let out = self.select(select);
                    let post = out.post;
                    if let Some(sc) = self.scopes.last_mut() {
                        sc.post.extend(post);
                    }
                } else {
                    self.expr_subquery(select);
                }
                self.expr(expr);
            }
        }
    }

    /// A `WHERE` clause: a correlated `EXISTS (SELECT … FROM one_table …)`
    /// term of its top-level AND chain becomes a join in SQLite, so it is
    /// coded without a `SELECT` of its own.
    fn where_terms(&mut self, w: &Expr) {
        match w {
            Expr::Binary {
                op: crate::sql::ast::BinaryOp::And,
                left,
                right,
            } => {
                self.where_terms(left);
                self.where_terms(right);
            }
            Expr::Exists {
                select,
                negated: false,
            } if select.compound.is_empty()
                && select.limit.is_none()
                && select.group_by.is_empty()
                && select
                    .from
                    .as_ref()
                    .is_some_and(|f| f.joins.is_empty() && f.first.subquery.is_none()) =>
            {
                let out = self.select(select);
                if !self.scopes.is_empty() {
                    self.scopes.last_mut().unwrap().exists_joins.push(out);
                } else {
                    let mut evs = alloc::vec![ev(a::SELECT, None, None, None, &self.ctx)];
                    evs.extend(out.into_events());
                    if let Some(sc) = self.scopes.last_mut() {
                        sc.post.extend(evs);
                    }
                }
            }
            _ => self.expr(w),
        }
    }

    fn order_terms(&mut self, terms: &[OrderTerm]) {
        for t in terms {
            self.expr(&t.expr);
        }
    }

    /// Whether `x IN (SELECT col FROM tbl)` reads `tbl` (or an index on
    /// `col`) directly instead of running the subquery — SQLite's
    /// `sqlite3FindInIndex`, which then codes no `SELECT`.
    fn in_uses_btree(&self, s: &Select) -> bool {
        let Some(from) = &s.from else { return false };
        if !s.compound.is_empty()
            || s.distinct
            || s.limit.is_some()
            || s.where_clause.is_some()
            || !s.group_by.is_empty()
            || s.having.is_some()
            || !from.joins.is_empty()
            || from.first.subquery.is_some()
            || from.first.tvf_args.is_some()
            || s.columns.len() != 1
        {
            return false;
        }
        let ResultColumn::Expr {
            expr: Expr::Column { column, .. },
            ..
        } = &s.columns[0]
        else {
            return false;
        };
        if from.first.schema.is_none() && self.find_cte(&from.first.name).is_some() {
            return false;
        }
        let Some(o) = self.lookup(from.first.schema.as_deref(), &from.first.name) else {
            return false;
        };
        if o.is_view {
            return false;
        }
        if super::eval::is_rowid_alias(column)
            && !o.cols.iter().any(|c| c.eq_ignore_ascii_case(column))
            || o.rowid
                .as_deref()
                .is_some_and(|r| r.eq_ignore_ascii_case(column))
        {
            return true;
        }
        // An index whose leftmost column is `column`.
        let Ok(r) = self.conn.resolve_db(Some(&o.db)) else {
            return false;
        };
        let sc = self.conn.db_parts(r).0;
        sc.indexes_on(&o.name).any(|ix| {
            ix.sql.as_deref().is_some_and(|sql| {
                sc.parse_sql(sql).ok().is_some_and(|st| match &*st {
                    Statement::CreateIndex(ci) => ci.where_clause.is_none()
                        && ci.columns.first().is_some_and(|t| {
                            matches!(&t.expr, Expr::Column { column: c, .. } if c.eq_ignore_ascii_case(column))
                        }),
                    _ => false,
                })
            })
        })
    }

    /// A subquery inside an expression: resolved now, coded (with its own
    /// `SELECT` authorization) after the enclosing query's `FROM` loop.
    fn expr_subquery(&mut self, s: &Select) {
        let out = self.select(s);
        let mut evs = alloc::vec![ev(a::SELECT, None, None, None, &self.ctx)];
        evs.extend(out.into_events());
        if let Some(sc) = self.scopes.last_mut() {
            sc.post.extend(evs);
        } else {
            self.out.extend(evs);
        }
    }

    fn column(&mut self, schema: Option<&str>, table: Option<&str>, col: &str) {
        for si in (0..self.scopes.len()).rev() {
            let mut hit: Option<(usize, String)> = None;
            let mut via_rowid = false;
            {
                let sc = &self.scopes[si];
                let matches = |s: &Src| match table {
                    Some(q) => {
                        s.name.eq_ignore_ascii_case(q)
                            && schema.is_none_or(|d| {
                                s.db.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(d))
                            })
                    }
                    None => !s.qual_only,
                };
                for (i, s) in sc.srcs.iter().enumerate() {
                    if !matches(s) {
                        continue;
                    }
                    if let Some(c) = s.cols.iter().find(|c| c.eq_ignore_ascii_case(col)) {
                        hit = Some((i, c.clone()));
                        break;
                    }
                }
                if hit.is_none() && super::eval::is_rowid_alias(col) {
                    for (i, s) in sc.srcs.iter().enumerate() {
                        if matches(s)
                            && let Some(r) = &s.rowid
                        {
                            hit = Some((i, r.clone()));
                            via_rowid = true;
                            break;
                        }
                    }
                }
            }
            if let Some((i, c)) = hit {
                let in_result = self.scopes[si].in_result;
                for b in self.sel_bases.iter_mut() {
                    if b.0 > si {
                        b.1 = true;
                    }
                }
                let s = &mut self.scopes[si].srcs[i];
                // A rowid (or INTEGER PRIMARY KEY) reference is not a column
                // use: SQLite still reports such a table as unread.
                let rowid_col = s.kind == Kind::Table
                    && s.rowid
                        .as_deref()
                        .is_some_and(|r| r.eq_ignore_ascii_case(&c));
                if !via_rowid && !rowid_col {
                    if in_result {
                        s.used_result = true;
                    } else {
                        s.used_other = true;
                    }
                }
                if matches!(s.kind, Kind::Table | Kind::View) {
                    let (real, db) = (s.real.clone(), s.db.clone());
                    self.push(a::READ, Some(&real), Some(&c), db.as_deref());
                }
                return;
            }
            if table.is_none() && self.scopes[si].use_alias {
                let alias = self.scopes[si]
                    .aliases
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(col))
                    .map(|(_, e)| e.clone());
                if let Some(e) = alias {
                    // SQLite substitutes (and re-resolves) the aliased expression.
                    self.scopes[si].use_alias = false;
                    self.expr(&e);
                    self.scopes[si].use_alias = true;
                    return;
                }
            }
        }
    }

    /// Expand `*` / `tbl.*`, authorizing each column read.
    fn wildcard(&mut self, qual: Option<&str>) {
        let Some(sc) = self.scopes.last() else { return };
        let mut reads: Vec<(usize, String)> = Vec::new();
        for (i, s) in sc.srcs.iter().enumerate() {
            if s.qual_only || qual.is_some_and(|q| !s.name.eq_ignore_ascii_case(q)) {
                continue;
            }
            for c in &s.cols {
                if qual.is_none() && s.star_skip.iter().any(|x| x.eq_ignore_ascii_case(c)) {
                    continue;
                }
                reads.push((i, c.clone()));
            }
        }
        for (i, c) in reads {
            let in_result = self.scopes.last().is_some_and(|s| s.in_result);
            let s = &mut self.scopes.last_mut().unwrap().srcs[i];
            if in_result {
                s.used_result = true;
            } else {
                s.used_other = true;
            }
            if matches!(s.kind, Kind::Table | Kind::View) {
                let (real, db) = (s.real.clone(), s.db.clone());
                self.push(a::READ, Some(&real), Some(&c), db.as_deref());
            }
        }
    }

    fn result_columns(&mut self, cols: &[ResultColumn]) {
        for rc in cols {
            match rc {
                ResultColumn::Wildcard => self.wildcard(None),
                ResultColumn::TableWildcard(q) => self.wildcard(Some(q)),
                ResultColumn::Expr { expr, .. } => self.expr(expr),
            }
        }
    }

    // ---- SELECT -----------------------------------------------------------

    /// The output column names of a query.
    fn select_names(&mut self, sel: &Select) -> Vec<String> {
        let mut names = Vec::new();
        for rc in &sel.columns {
            match rc {
                ResultColumn::Expr { alias: Some(n), .. } => names.push(n.clone()),
                ResultColumn::Expr {
                    expr: Expr::Column { column, .. },
                    ..
                } => names.push(column.clone()),
                ResultColumn::Expr { source, .. } => names.push(source.clone().unwrap_or_default()),
                ResultColumn::Wildcard | ResultColumn::TableWildcard(_) => {
                    let q = match rc {
                        ResultColumn::TableWildcard(q) => Some(q.as_str()),
                        _ => None,
                    };
                    if let Some(from) = &sel.from {
                        for tr in
                            core::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table))
                        {
                            let tname = tr.alias.as_deref().unwrap_or(&tr.name);
                            if q.is_some_and(|q| !q.eq_ignore_ascii_case(tname)) {
                                continue;
                            }
                            names.extend(self.source_names(tr));
                        }
                    }
                }
            }
        }
        names
    }

    fn source_names(&mut self, tr: &TableRef) -> Vec<String> {
        if let Some(s) = &tr.subquery {
            return self.select_names(s);
        }
        if tr.tvf_args.is_some() {
            return tvf_columns(&tr.name);
        }
        if tr.schema.is_none()
            && let Some(c) = self.find_cte(&tr.name)
        {
            if !c.columns.is_empty() {
                return c.columns.clone();
            }
            if self
                .expanding
                .iter()
                .any(|x| x.eq_ignore_ascii_case(&c.name))
            {
                return Vec::new();
            }
            self.expanding.push(c.name.clone());
            let n = self.select_names(&c.select);
            self.expanding.pop();
            return n;
        }
        match self.lookup(tr.schema.as_deref(), &tr.name) {
            Some(o) => match o.view {
                Some((cols, _)) if !cols.is_empty() => cols,
                Some((_, sel)) => {
                    if self
                        .expanding
                        .iter()
                        .any(|x| x.eq_ignore_ascii_case(&o.name))
                    {
                        return Vec::new();
                    }
                    self.expanding.push(o.name.clone());
                    let n = self.select_names(&sel);
                    self.expanding.pop();
                    n
                }
                None => o.cols,
            },
            None => Vec::new(),
        }
    }

    fn find_cte(&self, name: &str) -> Option<Cte> {
        self.ctes
            .iter()
            .rev()
            .find(|c| c.name.eq_ignore_ascii_case(name))
            .cloned()
    }

    /// Resolve a whole query (compound arms right to left) and return its
    /// deferred codegen calls.
    fn select(&mut self, sel: &Select) -> SelOut {
        self.sel_bases.push((self.scopes.len(), false));
        let mut out = self.select_inner(sel);
        out.correlated = self.sel_bases.pop().is_some_and(|b| b.1);
        out
    }

    fn select_inner(&mut self, sel: &Select) -> SelOut {
        let ncte = self.ctes.len();
        self.ctes.extend(sel.ctes.iter().cloned());
        // LIMIT / OFFSET first, in an empty name context.
        self.scopes.push(Scope::default());
        for x in sel.limit.iter().chain(sel.offset.iter()) {
            self.expr(x);
        }
        let limit_post = core::mem::take(&mut self.scopes.last_mut().unwrap().post);
        self.scopes.pop();
        let out = if sel.compound.is_empty() {
            let mut o = self.core(sel, &sel.order_by);
            o.simple &= sel.limit.is_none() && !sel.distinct;
            o
        } else {
            let mut core0 = sel.clone();
            core0.compound.clear();
            let mut arms: Vec<&Select> = alloc::vec![&core0];
            arms.extend(sel.compound.iter().map(|(_, s)| s));
            let mut outs: Vec<SelOut> = Vec::new();
            for arm in arms.iter().rev() {
                outs.push(self.core(arm, &[]));
            }
            outs.reverse();
            let mut o = SelOut::default();
            if sel.values_rows > 1 && sel.values_rows == sel.compound.len() + 1 {
                // A multi-row VALUES is one co-routine.
                o.pre.push(ev(a::SELECT, None, None, None, &self.ctx));
                for arm_out in outs {
                    o.post.extend(arm_out.post);
                }
                return o;
            }
            for arm_out in outs {
                o.pre.push(ev(a::SELECT, None, None, None, &self.ctx));
                o.pre.extend(arm_out.into_events());
            }
            o
        };
        let mut out = out;
        out.post.splice(0..0, limit_post);
        self.ctes.truncate(ncte);
        out
    }

    /// Build the `FROM` sources of a query core, resolving their bodies.
    fn source_of(&mut self, tr: &TableRef) -> Src {
        let name = tr.alias.clone().unwrap_or_else(|| tr.name.clone());
        let mut src = Src::pseudo(&name, Vec::new());
        src.qual_only = false;
        if let Some(s) = &tr.subquery {
            src.cols = self.select_names(s);
            src.sub = Some(self.select(s));
            src.sub_ctx = self.ctx.clone();
            src.flatten = src.sub.as_ref().is_some_and(|o| o.simple);
            return src;
        }
        if tr.tvf_args.is_some() {
            src.kind = Kind::Table;
            src.real = tr.name.to_ascii_lowercase();
            src.db = Some(tr.schema.clone().unwrap_or_else(|| "main".into()));
            src.cols = tvf_columns(&tr.name);
            src.star_skip = tvf_hidden(&tr.name);
            src.used_other = true;
            return src;
        }
        if tr.schema.is_none()
            && let Some(c) = self.find_cte(&tr.name)
            && !self
                .expanding
                .iter()
                .any(|x| x.eq_ignore_ascii_case(&c.name))
        {
            src.cols = if c.columns.is_empty() {
                self.select_names(&c.select)
            } else {
                c.columns.clone()
            };
            src.real = c.name.clone();
            let saved = self.ctx.replace(c.name.clone());
            self.expanding.push(c.name.clone());
            // A CTE body sees only the CTEs declared before it.
            let pos = self
                .ctes
                .iter()
                .rposition(|x| x.name.eq_ignore_ascii_case(&c.name))
                .unwrap_or(0);
            let tail = self.ctes.split_off(pos);
            let mut sub = self.select(&c.select);
            let recursive = c.select.compound.iter().any(|(_, arm)| {
                arm.from.as_ref().is_some_and(|f| {
                    core::iter::once(&f.first)
                        .chain(f.joins.iter().map(|j| &j.table))
                        .any(|t| t.schema.is_none() && t.name.eq_ignore_ascii_case(&c.name))
                })
            });
            if recursive {
                sub.pre
                    .insert(0, ev(a::RECURSIVE, None, None, None, &Some(c.name.clone())));
            }
            self.ctes.extend(tail);
            self.expanding.pop();
            self.ctx = saved;
            src.flatten = sub.simple && c.materialized != Some(true);
            src.sub = Some(sub);
            src.sub_ctx = Some(c.name.clone());
            return src;
        }
        let Some(o) = self.lookup(tr.schema.as_deref(), &tr.name) else {
            return src;
        };
        src.real = o.name.clone();
        src.db = Some(o.db.clone());
        if let Some((cols, sel)) = o.view {
            src.kind = Kind::View;
            src.cols = if cols.is_empty() {
                self.select_names(&sel)
            } else {
                cols
            };
            if self
                .expanding
                .iter()
                .any(|x| x.eq_ignore_ascii_case(&o.name))
            {
                return src;
            }
            let saved = self.ctx.replace(o.name.clone());
            let saved_vdb = self.view_db.replace(o.db.clone());
            let saved_ctes = core::mem::take(&mut self.ctes);
            self.expanding.push(o.name.clone());
            let sub = self.select(&sel);
            self.expanding.pop();
            self.ctes = saved_ctes;
            self.view_db = saved_vdb;
            self.ctx = saved;
            src.flatten = sub.simple;
            src.sub = Some(sub);
            src.sub_ctx = Some(o.name.clone());
            return src;
        }
        src.kind = Kind::Table;
        src.cols = o.cols;
        src.rowid = o.rowid;
        src.written_db = self.view_db.clone().or_else(|| tr.schema.clone());
        src
    }

    fn core(&mut self, core: &Select, order_by: &[OrderTerm]) -> SelOut {
        let mut srcs: Vec<Src> = Vec::new();
        let mut ons: Vec<&Expr> = Vec::new();
        if let Some(from) = &core.from {
            srcs.push(self.source_of(&from.first));
            for j in &from.joins {
                let mut s = self.source_of(&j.table);
                let common: Vec<String> = if j.natural {
                    s.cols
                        .iter()
                        .filter(|c| {
                            srcs.iter()
                                .any(|p| p.cols.iter().any(|x| x.eq_ignore_ascii_case(c)))
                        })
                        .cloned()
                        .collect()
                } else {
                    j.using.clone()
                };
                if !common.is_empty() {
                    // The join's equality terms are built already resolved:
                    // no READ, but both sides count as used.
                    s.used_other = true;
                    for p in &mut srcs {
                        if p.cols
                            .iter()
                            .any(|x| common.iter().any(|c| c.eq_ignore_ascii_case(x)))
                        {
                            p.used_other = true;
                        }
                    }
                    s.star_skip = common;
                }
                if let Some(on) = &j.on {
                    ons.push(on);
                }
                srcs.push(s);
            }
        }
        let aliases = core
            .columns
            .iter()
            .filter_map(|rc| match rc {
                ResultColumn::Expr {
                    expr,
                    alias: Some(n),
                    ..
                } => Some((n.clone(), expr.clone())),
                _ => None,
            })
            .collect();
        self.scopes.push(Scope {
            srcs,
            aliases,
            use_alias: false,
            in_result: true,
            ..Scope::default()
        });
        self.result_columns(&core.columns);
        {
            let sc = self.scopes.last_mut().unwrap();
            sc.in_result = false;
            sc.use_alias = true;
        }
        if let Some(h) = &core.having {
            self.expr(h);
        }
        if let Some(w) = &core.where_clause {
            self.where_terms(w);
        }
        for on in ons {
            self.expr(on);
        }
        if let Some(from) = &core.from {
            for tr in core::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)) {
                for x in tr.tvf_args.iter().flatten() {
                    self.expr(x);
                }
            }
        }
        for t in order_by {
            if matches!(t.expr, Expr::Literal(Literal::Integer(_))) {
                continue;
            }
            if let Expr::Column {
                table: None,
                column,
                ..
            } = &t.expr
                && self
                    .scopes
                    .last()
                    .unwrap()
                    .aliases
                    .iter()
                    .any(|(n, _)| n.eq_ignore_ascii_case(column))
            {
                continue;
            }
            self.expr(&t.expr);
        }
        for g in &core.group_by {
            if !matches!(g, Expr::Literal(Literal::Integer(_))) {
                self.expr(g);
            }
        }
        let sc = self.scopes.pop().unwrap();
        let has_window = core.columns.iter().any(|rc| match rc {
            ResultColumn::Expr { expr, .. } => {
                let mut w = false;
                super::window::visit(expr, &mut |n| {
                    w |= matches!(n, Expr::Function { over: Some(_), .. })
                });
                w
            }
            _ => false,
        });
        let aggregate = !core.group_by.is_empty()
            || core.columns.iter().any(|rc| match rc {
                ResultColumn::Expr { expr, .. } => self.is_aggregate_call(expr),
                _ => false,
            });
        let mut out = SelOut {
            simple: !has_window && !aggregate && core.from.is_some(),
            ..SelOut::default()
        };
        if has_window {
            out.pre.push(ev(a::SELECT, None, None, None, &self.ctx));
        }
        for s in sc.srcs {
            match s.sub {
                Some(sub) if s.flatten => {
                    out.pre.push(ev(a::SELECT, None, None, None, &s.sub_ctx));
                    out.pre.extend(sub.pre);
                    for it in sub.items {
                        out.items.push(match it {
                            Item::Unused {
                                ev,
                                used_result,
                                used_other,
                            } => Item::Unused {
                                ev: Ev {
                                    ctx: self.ctx.clone(),
                                    ..ev
                                },
                                used_result: used_result && s.used_result,
                                used_other: used_other || (used_result && s.used_other),
                            },
                            other => other,
                        });
                    }
                    out.post.extend(sub.post);
                }
                Some(sub) => {
                    let mut evs = alloc::vec![ev(a::SELECT, None, None, None, &s.sub_ctx)];
                    evs.extend(sub.into_events());
                    out.items.push(Item::Evs(evs));
                }
                None if s.kind == Kind::Table => {
                    out.items.push(Item::Unused {
                        ev: ev(
                            a::READ,
                            Some(&s.real),
                            Some(""),
                            s.written_db.as_deref(),
                            &self.ctx,
                        ),
                        used_result: s.used_result,
                        used_other: s.used_other,
                    });
                }
                None => {}
            }
        }
        for ej in sc.exists_joins {
            // The EXISTS result list is dropped: only its WHERE uses count.
            out.pre.extend(ej.pre);
            out.items.extend(ej.items.into_iter().map(|it| match it {
                Item::Unused { ev, used_other, .. } => Item::Unused {
                    ev,
                    used_result: false,
                    used_other,
                },
                other => other,
            }));
            out.post.extend(ej.post);
        }
        out.post.extend(sc.post);
        out
    }

    /// A top-level query: `SELECT`, its resolution, then its codegen.
    fn top_select(&mut self, sel: &Select) {
        self.push(a::SELECT, None, None, None);
        let out = self.select(sel);
        self.out.extend(out.into_events());
    }

    // ---- DML --------------------------------------------------------------

    fn target_src(&self, o: &Obj, alias: Option<&str>) -> Src {
        let mut s = Src::pseudo(alias.unwrap_or(&o.name), o.cols.clone());
        s.qual_only = false;
        s.kind = if o.is_view { Kind::View } else { Kind::Table };
        s.real = o.name.clone();
        s.db = Some(o.db.clone());
        s.rowid = o.rowid.clone();
        s
    }

    fn pseudo_row(&self, name: &str, o: &Obj) -> Src {
        let mut s = self.target_src(o, Some(name));
        s.qual_only = true;
        s
    }

    fn finish_scope(&mut self) {
        if let Some(sc) = self.scopes.pop() {
            self.out.extend(sc.post);
        }
    }

    fn returning(&mut self, o: &Obj, cols: &[ResultColumn]) {
        if cols.is_empty() {
            return;
        }
        let src = self.target_src(o, None);
        self.scopes.push(Scope {
            srcs: alloc::vec![src],
            ..Scope::default()
        });
        self.result_columns(cols);
        self.finish_scope();
    }

    fn insert(&mut self, ins: &crate::sql::ast::Insert) {
        let Some(o) = self.lookup(ins.schema.as_deref(), &ins.table) else {
            return;
        };
        let ncte = self.ctes.len();
        self.ctes.extend(ins.ctes.iter().cloned());
        let multi_values = matches!(&ins.source, InsertSource::Values(r) if r.len() > 1);
        if multi_values {
            // A multi-row VALUES is parsed into a SELECT, authorized first.
            self.push(a::SELECT, None, None, None);
        }
        self.push(a::INSERT, Some(&o.name), None, Some(&o.db));
        match &ins.source {
            InsertSource::Values(rows) => {
                self.scopes.push(Scope::default());
                for x in rows.iter().flatten() {
                    self.expr(x);
                }
                self.finish_scope();
            }
            InsertSource::Select(s) => self.top_select(s),
            InsertSource::DefaultValues => {}
        }
        // The DEFAULT of each column the INSERT leaves out.
        for (i, c) in o.cols.iter().enumerate() {
            let given = match &ins.source {
                InsertSource::DefaultValues => false,
                _ if ins.columns.is_empty() => true,
                _ => ins.columns.iter().any(|x| x.eq_ignore_ascii_case(c)),
            };
            if !given && let Some(Some(d)) = o.defaults.get(i) {
                self.default_functions(d);
            }
        }
        for u in &ins.upsert {
            let mut excluded = self.pseudo_row("excluded", &o);
            excluded.kind = Kind::Sub;
            self.scopes.push(Scope {
                srcs: alloc::vec![self.target_src(&o, None), excluded],
                ..Scope::default()
            });
            for t in &u.target {
                self.column(None, None, t);
            }
            if let Some(w) = &u.target_where {
                self.expr(w);
            }
            if let UpsertAction::Update {
                assignments,
                where_clause,
            } = &u.action
            {
                for (c, x) in assignments {
                    self.expr(x);
                    self.update_event(&o, c);
                }
                if let Some(w) = where_clause {
                    self.expr(w);
                }
            }
            self.finish_scope();
        }
        self.fire_triggers(&o, &TriggerEvent::Insert, &[]);
        self.returning(&o, &ins.returning);
        self.ctes.truncate(ncte);
    }

    fn default_functions(&mut self, d: &Expr) {
        super::window::visit(d, &mut |n| {
            if let Expr::Function { name, .. } = n {
                let l = name.to_ascii_lowercase();
                if self.conn.function_known(&l) {
                    // A DEFAULT's calls are reported as written (the token).
                    let e = ev(a::FUNCTION, None, Some(name), None, &self.ctx);
                    self.out.push(e);
                }
            }
        });
    }

    fn update_event(&mut self, o: &Obj, col: &str) {
        let name = match o.cols.iter().find(|c| c.eq_ignore_ascii_case(col)) {
            Some(c) => c.clone(),
            None if super::eval::is_rowid_alias(col) => "ROWID".into(),
            None => return,
        };
        self.push(a::UPDATE, Some(&o.name), Some(&name), Some(&o.db));
    }

    fn update(&mut self, u: &crate::sql::ast::Update) {
        let Some(o) = self.lookup(u.schema.as_deref(), &u.table) else {
            return;
        };
        let ncte = self.ctes.len();
        self.ctes.extend(u.ctes.iter().cloned());
        let assigned: Vec<String> = u
            .assignments
            .iter()
            .map(|(c, _)| c.clone())
            .chain(
                u.row_assignments
                    .iter()
                    .flat_map(|(cs, _)| cs.iter().cloned()),
            )
            .collect();
        if let Some(from) = &u.from {
            // UPDATE … FROM is coded as a join SELECT.
            for c in &assigned {
                self.update_event(&o, c);
            }
            self.push(a::SELECT, None, None, None);
            let mut srcs = alloc::vec![self.target_src(&o, u.alias.as_deref())];
            srcs.push(self.source_of(&from.first));
            for j in &from.joins {
                srcs.push(self.source_of(&j.table));
            }
            self.scopes.push(Scope {
                srcs,
                in_result: true,
                ..Scope::default()
            });
            for (_, x) in &u.assignments {
                self.expr(x);
            }
            for (_, s) in &u.row_assignments {
                self.expr_subquery(s);
            }
            self.scopes.last_mut().unwrap().in_result = false;
            if let Some(w) = &u.where_clause {
                self.expr(w);
            }
            for j in &from.joins {
                if let Some(on) = &j.on {
                    self.expr(on);
                }
            }
            let sc = self.scopes.pop().unwrap();
            for s in sc.srcs {
                if s.kind == Kind::Table && !s.used_result && !s.used_other {
                    let e = ev(
                        a::READ,
                        Some(&s.real),
                        Some(""),
                        s.written_db.as_deref(),
                        &self.ctx,
                    );
                    self.out.push(e);
                } else if let Some(sub) = s.sub {
                    let e = ev(a::SELECT, None, None, None, &s.sub_ctx);
                    self.out.push(e);
                    self.out.extend(sub.into_events());
                }
            }
            self.out.extend(sc.post);
        } else {
            self.scopes.push(Scope {
                srcs: alloc::vec![self.target_src(&o, u.alias.as_deref())],
                ..Scope::default()
            });
            for (c, x) in &u.assignments {
                self.expr(x);
                self.update_event(&o, c);
            }
            for (cs, s) in &u.row_assignments {
                self.expr_subquery(s);
                for c in cs {
                    self.update_event(&o, c);
                }
            }
            if let Some(w) = &u.where_clause {
                self.expr(w);
            }
            self.order_terms(&u.order_by);
            for x in u.limit.iter().chain(u.offset.iter()) {
                self.expr(x);
            }
            self.finish_scope();
        }
        self.fire_triggers(&o, &TriggerEvent::Update(Vec::new()), &assigned);
        self.returning(&o, &u.returning);
        self.ctes.truncate(ncte);
    }

    fn delete(&mut self, d: &crate::sql::ast::Delete) {
        let Some(o) = self.lookup(d.schema.as_deref(), &d.table) else {
            return;
        };
        let ncte = self.ctes.len();
        self.ctes.extend(d.ctes.iter().cloned());
        self.push(a::DELETE, Some(&o.name), None, Some(&o.db));
        self.scopes.push(Scope {
            srcs: alloc::vec![self.target_src(&o, d.alias.as_deref())],
            ..Scope::default()
        });
        if let Some(w) = &d.where_clause {
            self.expr(w);
        }
        self.order_terms(&d.order_by);
        for x in d.limit.iter().chain(d.offset.iter()) {
            self.expr(x);
        }
        self.finish_scope();
        self.fire_triggers(&o, &TriggerEvent::Delete, &[]);
        self.returning(&o, &d.returning);
        self.ctes.truncate(ncte);
    }

    /// The triggers on `o` (temp-database triggers first), parsed.
    fn triggers_on(&self, o: &Obj) -> Vec<(String, CreateTrigger)> {
        let mut out = Vec::new();
        let mut dbs = Vec::new();
        if self.conn.temp_db.is_some() {
            dbs.push(DbRef::Temp);
        }
        if let Ok(r) = self.conn.resolve_db(Some(&o.db))
            && r != DbRef::Temp
        {
            dbs.push(r);
        }
        for r in dbs {
            let schema = self.conn.db_parts(r).0;
            for t in schema.objects().iter().rev() {
                if t.obj_type != ObjectType::Trigger || !t.tbl_name.eq_ignore_ascii_case(&o.name) {
                    continue;
                }
                if let Some(sql) = &t.sql
                    && let Ok(stmt) = schema.parse_sql(sql)
                    && let Statement::CreateTrigger(ct) = &*stmt
                {
                    out.push((self.conn.db_label(r), ct.clone()));
                }
            }
        }
        out
    }

    /// Compile the triggers a change to `o` fires (BEFORE then AFTER), each
    /// under its own name as the authorization context.
    fn fire_triggers(&mut self, o: &Obj, event: &TriggerEvent, assigned: &[String]) {
        let all = self.triggers_on(o);
        for before in [true, false] {
            for (_, t) in &all {
                let fires = match (&t.event, event) {
                    (TriggerEvent::Insert, TriggerEvent::Insert)
                    | (TriggerEvent::Delete, TriggerEvent::Delete) => true,
                    (TriggerEvent::Update(cols), TriggerEvent::Update(_)) => {
                        cols.is_empty()
                            || cols
                                .iter()
                                .any(|c| assigned.iter().any(|x| x.eq_ignore_ascii_case(c)))
                    }
                    _ => false,
                };
                let is_before = !matches!(t.timing, TriggerTiming::After);
                if !fires || is_before != before {
                    continue;
                }
                if self
                    .triggers
                    .iter()
                    .any(|x| x.eq_ignore_ascii_case(&t.name))
                {
                    continue;
                }
                self.triggers.push(t.name.clone());
                let saved_ctx = self.ctx.replace(t.name.clone());
                let saved_scopes = core::mem::take(&mut self.scopes);
                let saved_ctes = core::mem::take(&mut self.ctes);
                let (mut new, mut old) = (self.pseudo_row("new", o), self.pseudo_row("old", o));
                // An INSTEAD OF trigger's NEW.* / OLD.* are the view's
                // columns (read as such: SQLITE_READ of the view).
                if let Some((cols, sel)) = &o.view {
                    let cols = if cols.is_empty() {
                        self.select_names(sel)
                    } else {
                        cols.clone()
                    };
                    new.cols.clone_from(&cols);
                    old.cols = cols;
                }
                let base = Scope {
                    srcs: alloc::vec![new, old],
                    ..Scope::default()
                };
                self.scopes.push(base);
                if let Some(w) = &t.when {
                    self.expr(w);
                }
                for step in &t.body {
                    self.statement(step);
                }
                self.scopes = saved_scopes;
                self.ctes = saved_ctes;
                self.ctx = saved_ctx;
                self.triggers.pop();
            }
        }
    }

    // ---- DDL --------------------------------------------------------------

    /// The nested `UPDATE sqlite_master SET type=…, name=…, …` that finishes a
    /// `CREATE TABLE/VIEW`.
    fn master_update(&mut self, db: &str) {
        let m = master_name(db);
        for c in ["type", "name", "tbl_name", "rootpage", "sql"] {
            self.push(a::UPDATE, Some(m), Some(c), Some(db));
        }
        self.push(a::READ, Some(m), Some("ROWID"), Some(db));
    }

    fn nested_delete(&mut self, db: &str, cols: &[&str]) {
        let m = master_name(db);
        self.push(a::DELETE, Some(m), None, Some(db));
        for c in cols {
            self.push(a::READ, Some(m), Some(c), Some(db));
        }
    }

    fn destroy_root(&mut self, db: &str) {
        let m = master_name(db);
        self.push(a::UPDATE, Some(m), Some("rootpage"), Some(db));
        self.push(a::READ, Some(m), Some("rootpage"), Some(db));
    }

    fn create_db(&self, schema: Option<&str>) -> String {
        match schema {
            Some(s) => self
                .conn
                .resolve_db(Some(s))
                .map(|r| self.conn.db_label(r))
                .unwrap_or_else(|_| s.into()),
            None => "main".into(),
        }
    }

    fn exists(&self, db: &str, name: &str, ty: ObjectType) -> bool {
        self.locate(Some(db), name, &[ty]).is_some()
    }

    fn create_table(&mut self, ct: &CreateTable) {
        let db = self.create_db(ct.schema.as_deref());
        let temp = db == "temp";
        self.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
        let code = if temp {
            a::CREATE_TEMP_TABLE
        } else {
            a::CREATE_TABLE
        };
        self.push(code, Some(&ct.name), None, Some(&db));
        if ct.if_not_exists
            && (self.exists(&db, &ct.name, ObjectType::Table)
                || self.exists(&db, &ct.name, ObjectType::View))
        {
            return;
        }
        let cols: Vec<String> = ct.columns.iter().map(|c| c.name.clone()).collect();
        let mut src = Src::pseudo(&ct.name, cols.clone());
        src.qual_only = false;
        src.kind = Kind::Table;
        src.real = ct.name.clone();
        src.db = Some(db.clone());
        let mut nidx = 0;
        let index_code = if temp {
            a::CREATE_TEMP_INDEX
        } else {
            a::CREATE_INDEX
        };
        let mut autoindex = |g: &mut Gen, keys: Vec<String>| {
            nidx += 1;
            let name = format!("sqlite_autoindex_{}_{nidx}", ct.name);
            g.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
            g.push(index_code, Some(&name), Some(&ct.name), Some(&db));
            for k in keys {
                let c = cols
                    .iter()
                    .find(|c| c.eq_ignore_ascii_case(&k))
                    .cloned()
                    .unwrap_or(k);
                g.push(a::READ, Some(&ct.name), Some(&c), Some(&db));
            }
            g.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
        };
        let is_ipk = |c: &crate::sql::ast::ColumnDef| {
            !ct.without_rowid
                && c.type_name
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("integer"))
        };
        for c in &ct.columns {
            for k in &c.constraints {
                match k {
                    ColumnConstraint::Default(e, _) => self.default_functions(e),
                    ColumnConstraint::PrimaryKey { descending, .. }
                        if !(is_ipk(c) && !descending) =>
                    {
                        autoindex(self, alloc::vec![c.name.clone()])
                    }
                    ColumnConstraint::Unique(_) => autoindex(self, alloc::vec![c.name.clone()]),
                    _ => {}
                }
            }
        }
        for tc in &ct.constraints {
            match tc {
                TableConstraint::PrimaryKey(keys, _) => {
                    let single_ipk = keys.len() == 1
                        && ct
                            .columns
                            .iter()
                            .find(|c| c.name.eq_ignore_ascii_case(&keys[0].0))
                            .is_some_and(|c| is_ipk(c) && !keys[0].1);
                    if !single_ipk {
                        autoindex(self, keys.iter().map(|(k, _)| k.clone()).collect());
                    }
                }
                TableConstraint::Unique(keys, _) => {
                    autoindex(self, keys.iter().map(|(k, _)| k.clone()).collect())
                }
                _ => {}
            }
        }
        // CHECK constraints, then generated columns, resolved against the new
        // table at the end of the statement.
        self.scopes.push(Scope {
            srcs: alloc::vec![src],
            ..Scope::default()
        });
        for c in &ct.columns {
            for k in &c.constraints {
                if let ColumnConstraint::Check(e, _) = k {
                    self.expr(e);
                }
            }
        }
        for tc in &ct.constraints {
            if let TableConstraint::Check(e, _) = tc {
                self.expr(e);
            }
        }
        for c in &ct.columns {
            for k in &c.constraints {
                if let ColumnConstraint::Generated { expr, .. } = k {
                    self.expr(expr);
                }
            }
        }
        self.finish_scope();
        if let Some(sel) = &ct.as_select {
            let out = self.select(sel);
            self.push(a::SELECT, None, None, None);
            self.out.extend(out.into_events());
        }
        self.master_update(&db);
        // The first AUTOINCREMENT table creates sqlite_sequence.
        let autoinc = ct.columns.iter().any(|c| {
            c.constraints.iter().any(|k| {
                matches!(
                    k,
                    ColumnConstraint::PrimaryKey {
                        autoincrement: true,
                        ..
                    }
                )
            })
        });
        if autoinc && !self.exists(&db, "sqlite_sequence", ObjectType::Table) {
            self.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
            let code = if temp {
                a::CREATE_TEMP_TABLE
            } else {
                a::CREATE_TABLE
            };
            self.push(code, Some("sqlite_sequence"), None, Some(&db));
            self.master_update(&db);
        }
    }

    fn create_index(&mut self, ci: &crate::sql::ast::CreateIndex) {
        let Some(o) = self.lookup(ci.schema.as_deref(), &ci.table) else {
            return;
        };
        let db = o.db.clone();
        // An existing index with IF NOT EXISTS is a no-op before any check.
        if ci.if_not_exists && self.exists(&db, &ci.name, ObjectType::Index) {
            return;
        }
        self.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
        let code = if db == "temp" {
            a::CREATE_TEMP_INDEX
        } else {
            a::CREATE_INDEX
        };
        self.push(code, Some(&ci.name), Some(&o.name), Some(&db));
        self.scopes.push(Scope {
            srcs: alloc::vec![self.target_src(&o, None)],
            ..Scope::default()
        });
        if let Some(w) = &ci.where_clause {
            self.expr(w);
        }
        self.order_terms(&ci.columns);
        self.finish_scope();
        self.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
        self.push(a::REINDEX, Some(&ci.name), None, Some(&db));
    }

    fn clear_stats(&mut self, db: &str, col: &str) {
        for n in [
            "sqlite_stat1",
            "sqlite_stat2",
            "sqlite_stat3",
            "sqlite_stat4",
        ] {
            if self.exists(db, n, ObjectType::Table) {
                self.push(a::DELETE, Some(n), None, Some(db));
                self.push(a::READ, Some(n), Some(col), Some(db));
            }
        }
    }

    fn drop_trigger(&mut self, db: &str, name: &str, table: &str) {
        let code = if db == "temp" {
            a::DROP_TEMP_TRIGGER
        } else {
            a::DROP_TRIGGER
        };
        self.push(code, Some(name), Some(table), Some(db));
        self.push(a::DELETE, Some(master_name(db)), None, Some(db));
        self.nested_delete(db, &["name", "type"]);
    }

    fn drop(&mut self, d: &crate::sql::ast::Drop) {
        use crate::sql::ast::DropKind;
        match d.kind {
            DropKind::Table | DropKind::View => {
                let Some(o) = self.lookup(d.schema.as_deref(), &d.name) else {
                    return;
                };
                let db = o.db.clone();
                let temp = db == "temp";
                self.push(a::DELETE, Some(master_name(&db)), None, Some(&db));
                let (code, arg2) = if o.is_view {
                    (
                        if temp {
                            a::DROP_TEMP_VIEW
                        } else {
                            a::DROP_VIEW
                        },
                        None,
                    )
                } else if let Some(module) = self.vtab_module(&db, &o.name) {
                    (a::DROP_VTABLE, Some(module))
                } else {
                    (
                        if temp {
                            a::DROP_TEMP_TABLE
                        } else {
                            a::DROP_TABLE
                        },
                        None,
                    )
                };
                self.push(code, Some(&o.name), arg2.as_deref(), Some(&db));
                self.push(a::DELETE, Some(&o.name), None, Some(&db));
                self.clear_stats(&db, "tbl");
                for (tdb, t) in self.triggers_on(&o) {
                    self.drop_trigger(&tdb, &t.name, &o.name);
                }
                if o.autoincrement {
                    self.push(a::DELETE, Some("sqlite_sequence"), None, Some(&db));
                    self.push(a::READ, Some("sqlite_sequence"), Some("name"), Some(&db));
                }
                self.nested_delete(&db, &["tbl_name", "type"]);
                if !o.is_view && arg2.is_none() {
                    let nidx = self
                        .conn
                        .resolve_db(Some(&db))
                        .map(|r| self.conn.db_parts(r).0.indexes_on(&o.name).count())
                        .unwrap_or(0);
                    for _ in 0..=nidx {
                        self.destroy_root(&db);
                    }
                }
            }
            DropKind::Index => {
                let Some(r) = self.locate(d.schema.as_deref(), &d.name, &[ObjectType::Index])
                else {
                    return;
                };
                let db = self.conn.db_label(r);
                let Some(idx) = self
                    .conn
                    .db_parts(r)
                    .0
                    .index(&d.name)
                    .map(|o| (o.name.clone(), o.tbl_name.clone()))
                else {
                    return;
                };
                self.push(a::DELETE, Some(master_name(&db)), None, Some(&db));
                let code = if db == "temp" {
                    a::DROP_TEMP_INDEX
                } else {
                    a::DROP_INDEX
                };
                self.push(code, Some(&idx.0), Some(&idx.1), Some(&db));
                self.nested_delete(&db, &["name", "type"]);
                self.clear_stats(&db, "idx");
                self.destroy_root(&db);
            }
            DropKind::Trigger => {
                let Some(r) = self.locate(d.schema.as_deref(), &d.name, &[ObjectType::Trigger])
                else {
                    return;
                };
                let db = self.conn.db_label(r);
                let tbl = self
                    .conn
                    .db_parts(r)
                    .0
                    .objects()
                    .iter()
                    .find(|o| {
                        o.obj_type == ObjectType::Trigger && o.name.eq_ignore_ascii_case(&d.name)
                    })
                    .map(|o| (o.name.clone(), o.tbl_name.clone()));
                if let Some((name, tbl)) = tbl {
                    self.drop_trigger(&db, &name, &tbl);
                }
            }
        }
    }

    fn vtab_module(&self, db: &str, name: &str) -> Option<String> {
        let r = self.conn.resolve_db(Some(db)).ok()?;
        let schema = self.conn.db_parts(r).0;
        let sql = schema.table(name)?.sql.clone()?;
        match &*schema.parse_sql(&sql).ok()? {
            Statement::CreateVirtualTable(v) => Some(v.module.clone()),
            _ => None,
        }
    }

    fn analyze(&mut self, target: Option<&str>) {
        let refs: Vec<DbRef> = match target {
            Some(t) => match self.conn.resolve_db(Some(t)) {
                Ok(r)
                    if t.eq_ignore_ascii_case("main")
                        || t.eq_ignore_ascii_case("temp")
                        || self
                            .conn
                            .attached
                            .iter()
                            .any(|d| d.name.eq_ignore_ascii_case(t)) =>
                {
                    alloc::vec![r]
                }
                _ => {
                    // A table or index name.
                    let Some(r) = self.locate(None, t, &[ObjectType::Table, ObjectType::Index])
                    else {
                        return;
                    };
                    let schema = self.conn.db_parts(r).0;
                    let is_index = schema.table(t).is_none();
                    let tbl = schema
                        .table(t)
                        .or_else(|| schema.index(t))
                        .map(|o| (o.name.clone(), o.tbl_name.clone()));
                    let db = self.conn.db_label(r);
                    if self.exists(&db, "sqlite_stat1", ObjectType::Table) {
                        // The old statistics of just this table / index go.
                        self.push(a::DELETE, Some("sqlite_stat1"), None, Some(&db));
                        let col = if is_index { "idx" } else { "tbl" };
                        self.push(a::READ, Some("sqlite_stat1"), Some(col), Some(&db));
                    }
                    self.stat_table(&db);
                    let tbl = tbl.map(|(_, t)| t);
                    if let Some(tbl) = tbl {
                        self.push(a::ANALYZE, Some(&tbl), None, Some(&db));
                    }
                    self.stat_load(&db);
                    return;
                }
            },
            None => self
                .db_refs()
                .into_iter()
                .filter(|&r| r != DbRef::Temp)
                .collect(),
        };
        for r in refs {
            let db = self.conn.db_label(r);
            self.stat_table(&db);
            let tables: Vec<String> = self
                .conn
                .db_parts(r)
                .0
                .objects()
                .iter()
                .filter(|o| {
                    o.obj_type == ObjectType::Table
                        && !o.name.to_ascii_lowercase().starts_with("sqlite_")
                        && o.rootpage != 0
                })
                .map(|o| o.name.clone())
                .collect();
            // SQLite walks its schema hash, which (below ten entries) lists
            // tables newest first.
            for t in tables.into_iter().rev() {
                self.push(a::ANALYZE, Some(&t), None, Some(&db));
            }
            self.stat_load(&db);
        }
    }

    fn stat_table(&mut self, db: &str) {
        if !self.exists(db, "sqlite_stat1", ObjectType::Table) {
            self.push(a::INSERT, Some(master_name(db)), None, Some(db));
            let code = if db == "temp" {
                a::CREATE_TEMP_TABLE
            } else {
                a::CREATE_TABLE
            };
            self.push(code, Some("sqlite_stat1"), None, Some(db));
            self.master_update(db);
        }
    }

    /// `sqlite3AnalysisLoad`'s query, prepared when the new statistics load.
    fn stat_load(&mut self, db: &str) {
        self.push(a::SELECT, None, None, None);
        for c in ["tbl", "idx", "stat"] {
            self.push(a::READ, Some("sqlite_stat1"), Some(c), Some(db));
        }
    }

    /// `REINDEX [name]`: every matching index, table by table in SQLite's
    /// schema-hash order (newest table first), each table's indexes newest
    /// first (a WITHOUT ROWID table's primary-key index last).
    fn reindex(&mut self, schema: Option<&str>, name: Option<&str>) {
        let mut targets: Vec<(String, String)> = Vec::new();
        let refs = match schema {
            Some(s) => self.conn.resolve_db(Some(s)).ok().into_iter().collect(),
            None => self.db_refs(),
        };
        for r in refs {
            let db = self.conn.db_label(r);
            let sc = self.conn.db_parts(r).0;
            let tables: Vec<&crate::schema::SchemaObject> = sc
                .objects()
                .iter()
                .filter(|o| o.obj_type == ObjectType::Table)
                .collect();
            for t in tables.into_iter().rev() {
                let mut idx: Vec<(String, Option<String>)> = sc
                    .objects()
                    .iter()
                    .filter(|o| {
                        o.obj_type == ObjectType::Index && o.tbl_name.eq_ignore_ascii_case(&t.name)
                    })
                    .map(|o| (o.name.clone(), o.sql.clone()))
                    .collect();
                idx.reverse();
                if let Some(sql) = &t.sql
                    && let Ok(stmt) = sc.parse_sql(sql)
                    && let Statement::CreateTable(ct) = &*stmt
                    && ct.without_rowid
                {
                    let pk = format!("sqlite_autoindex_{}_1", t.name);
                    if !idx.iter().any(|(n, _)| n.eq_ignore_ascii_case(&pk)) {
                        idx.push((pk, None));
                    }
                }
                for (n, sql) in idx {
                    let hit = match name {
                        None => true,
                        Some(want) => {
                            n.eq_ignore_ascii_case(want)
                                || t.name.eq_ignore_ascii_case(want)
                                || sql.as_deref().is_some_and(|s| {
                                    s.to_ascii_lowercase()
                                        .contains(&format!("collate {}", want.to_ascii_lowercase()))
                                })
                        }
                    };
                    if hit {
                        targets.push((n, db.clone()));
                    }
                }
            }
        }
        for (n, db) in targets {
            self.push(a::REINDEX, Some(&n), None, Some(&db));
        }
    }

    fn statement(&mut self, stmt: &Statement) {
        match stmt {
            Statement::Select(s) => self.top_select(s),
            Statement::Insert(i) => self.insert(i),
            Statement::Update(u) => self.update(u),
            Statement::Delete(d) => self.delete(d),
            Statement::CreateTable(ct) => self.create_table(ct),
            Statement::CreateIndex(ci) => self.create_index(ci),
            Statement::CreateView(cv) => {
                let db = self.create_db(cv.schema.as_deref());
                self.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
                let code = if db == "temp" {
                    a::CREATE_TEMP_VIEW
                } else {
                    a::CREATE_VIEW
                };
                self.push(code, Some(&cv.name), None, Some(&db));
                if !(cv.if_not_exists && self.exists(&db, &cv.name, ObjectType::View)) {
                    self.master_update(&db);
                }
            }
            Statement::CreateTrigger(ct) => {
                let tdb = self
                    .lookup(None, &ct.table)
                    .map(|o| o.db)
                    .unwrap_or_else(|| "main".into());
                let db = match ct.schema.as_deref() {
                    Some(_) => self.create_db(ct.schema.as_deref()),
                    None if tdb == "temp" => "temp".into(),
                    None => "main".into(),
                };
                let code = if db == "temp" {
                    a::CREATE_TEMP_TRIGGER
                } else {
                    a::CREATE_TRIGGER
                };
                self.push(code, Some(&ct.name), Some(&ct.table), Some(&db));
                self.push(a::INSERT, Some(master_name(&tdb)), None, Some(&tdb));
                if !(ct.if_not_exists && self.exists(&db, &ct.name, ObjectType::Trigger)) {
                    self.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
                }
            }
            Statement::CreateVirtualTable(v) => {
                let db = self.create_db(v.schema.as_deref());
                self.push(a::INSERT, Some(master_name(&db)), None, Some(&db));
                self.push(a::CREATE_VTABLE, Some(&v.name), Some(&v.module), Some(&db));
                if !(v.if_not_exists && self.exists(&db, &v.name, ObjectType::Table)) {
                    self.master_update(&db);
                }
            }
            Statement::Drop(d) => self.drop(d),
            Statement::Alter(al) => {
                if let Some(o) = self.lookup(al.schema.as_deref(), &al.table) {
                    let col = match &al.action {
                        crate::sql::ast::AlterAction::RenameColumn { old, .. } => {
                            Some(old.as_str())
                        }
                        crate::sql::ast::AlterAction::DropColumn(c) => Some(c.as_str()),
                        _ => None,
                    };
                    self.push(a::ALTER_TABLE, Some(&o.db), Some(&o.name), col);
                }
            }
            Statement::Pragma(p) => {
                let val = p.value.as_ref().map(pragma_arg);
                self.push(
                    a::PRAGMA,
                    Some(&p.name),
                    val.as_deref(),
                    p.schema.as_deref(),
                );
            }
            Statement::Begin(_) => self.push(a::TRANSACTION, Some("BEGIN"), None, None),
            Statement::Commit => self.push(a::TRANSACTION, Some("COMMIT"), None, None),
            Statement::Rollback => self.push(a::TRANSACTION, Some("ROLLBACK"), None, None),
            Statement::Savepoint(n) => self.push(a::SAVEPOINT, Some("BEGIN"), Some(n), None),
            Statement::Release(n) => self.push(a::SAVEPOINT, Some("RELEASE"), Some(n), None),
            Statement::RollbackTo(n) => self.push(a::SAVEPOINT, Some("ROLLBACK"), Some(n), None),
            Statement::Attach { file, .. } => {
                let f = match file {
                    Expr::Literal(Literal::Str(s)) => Some(s.clone()),
                    Expr::Column {
                        table: None,
                        column,
                        ..
                    } => Some(column.clone()),
                    _ => None,
                };
                self.push(a::ATTACH, f.as_deref(), None, None);
            }
            Statement::Detach(n) => self.push(a::DETACH, Some(n), None, None),
            Statement::Analyze(t) => self.analyze(t.as_deref()),
            Statement::Reindex { schema, name } => self.reindex(schema.as_deref(), name.as_deref()),
            Statement::Explain { stmt, .. } => self.statement(stmt),
            Statement::Vacuum { .. } => {}
        }
    }
}

/// A `PRAGMA` argument as SQLite passes it to the authorizer: the token text
/// (a string literal dequoted, a negative number with its sign).
fn pragma_arg(e: &Expr) -> String {
    match e {
        Expr::Literal(Literal::Str(s)) => s.clone(),
        Expr::Literal(Literal::Integer(i)) => i.to_string(),
        Expr::Literal(Literal::Real(r)) => format!("{r}"),
        Expr::Literal(Literal::Boolean(b)) => String::from(if *b { "true" } else { "false" }),
        Expr::Literal(Literal::Null) => "null".into(),
        Expr::Column { column, .. } => column.clone(),
        Expr::Unary { expr, .. } => format!("-{}", pragma_arg(expr)),
        _ => String::new(),
    }
}

impl Connection {
    /// The authorizer calls preparing `stmt` makes, in order.
    pub(super) fn auth_sequence(&self, stmt: &Statement) -> Vec<Ev> {
        let mut g = Gen {
            conn: self,
            out: Vec::new(),
            ctx: None,
            scopes: Vec::new(),
            ctes: Vec::new(),
            expanding: Vec::new(),
            triggers: Vec::new(),
            view_db: None,
            sel_bases: Vec::new(),
        };
        g.statement(stmt);
        g.out
    }

    /// Run `f` with the authorizer detached (for the inner execution of a
    /// statement whose authorization already ran), restoring it afterwards
    /// unless `f` installed another.
    pub(super) fn without_authorizer<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        let saved = self.authorizer.borrow_mut().take();
        let r = f(self);
        let mut slot = self.authorizer.borrow_mut();
        if slot.is_none() {
            *slot = saved;
        }
        r
    }

    /// The authorizer the VM compiles the statement with: the live callback
    /// while [`vm_authorize`](Self::vm_authorize) runs, else a replay of the
    /// answers of the last authorizer run when one was `SQLITE_IGNORE` (the
    /// application's callback is not called again; the compile makes the
    /// same calls in the same order, so the replay answers the n-th call with
    /// the n-th answer, falling back on a lookup by arguments).
    pub(super) fn vm_auth_replay(&self) -> Option<crate::vm::codegen::auth::Authorizer> {
        if let Some(live) = &*self.vm_auth_live.borrow() {
            return Some(live.clone());
        }
        if !self.auth_ignored.get() || self.authorizer.borrow().is_none() {
            return None;
        }
        let answers = self.auth_ignores.borrow().clone();
        let same = |a: &Option<String>, b: Option<&str>| match (a.as_deref(), b) {
            (None, None) => true,
            (Some(x), Some(y)) => x.eq_ignore_ascii_case(y),
            _ => false,
        };
        let next = core::cell::Cell::new(0usize);
        Some(crate::vm::codegen::auth::Authorizer::new(
            alloc::boxed::Box::new(move |code, a1, a2, db, _ctx| {
                let hit = |(c, x1, x2, xdb, _): &crate::vm::codegen::auth::AuthAnswer| {
                    *c == code && same(x1, a1) && same(x2, a2) && same(xdb, db)
                };
                let i = next.get();
                next.set(i + 1);
                match answers.get(i) {
                    Some(ans) if hit(ans) => ans.4,
                    _ => answers
                        .iter()
                        .find(|ans| hit(ans) && ans.4 == 2)
                        .map_or(0, |ans| ans.4),
                }
            }),
        ))
    }

    /// VM-auth: authorize `stmt` (whose text is `sql`) the way SQLite does,
    /// by preparing it: the VM's code generator consults the authorizer at
    /// every point the C code does (auth.c). `None` when the VM does not
    /// compile the statement (the legacy sequence then authorizes it);
    /// nothing has been called then, which a dry compile that allows
    /// everything makes sure of.
    ///
    /// The answers are kept for the compile that runs the statement
    /// ([`vm_auth_replay`](Self::vm_auth_replay)); an `SQLITE_IGNORE` of a
    /// statement-level action whose program does nothing makes the statement
    /// a silent no-op ([`auth_noop`](Self::auth_noop)).
    pub(super) fn vm_authorize(
        &self,
        stmt: &Statement,
        sql: &str,
    ) -> Option<crate::error::Result<()>> {
        use crate::vm::codegen::auth::{Authorizer, SQLITE_IGNORE, SQLITE_OK};
        if !self.use_vm() {
            return None;
        }
        let compile = |c: &Self| match stmt {
            Statement::Select(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_) => c.vm_compile_unrouted(stmt),
            Statement::Explain { .. } => None,
            _ => c.vm_compile_ddl(stmt, sql, false),
        };
        *self.vm_auth_live.borrow_mut() = Some(Authorizer::allow_all());
        let probe = compile(self);
        *self.vm_auth_live.borrow_mut() = None;
        if let Some(Err(e)) = &probe
            && self.vm_error_is_catalogue_gap(e)
        {
            return None;
        }
        probe.as_ref()?;
        let cb = self.authorizer.borrow_mut().take()?;
        let live = Authorizer::new(cb);
        *self.vm_auth_live.borrow_mut() = Some(live.clone());
        let r = compile(self);
        *self.vm_auth_live.borrow_mut() = None;
        let answers = live.answers();
        if let Some(cb) = live.into_inner() {
            let mut slot = self.authorizer.borrow_mut();
            if slot.is_none() {
                *slot = Some(cb);
            }
        }
        let ignored = answers.iter().any(|a| a.4 == SQLITE_IGNORE);
        let denied = answers
            .iter()
            .any(|a| a.4 != SQLITE_OK && a.4 != SQLITE_IGNORE);
        let stmt_ignored = answers.iter().any(|a| {
            a.4 == SQLITE_IGNORE
                && a.0 != crate::vm::codegen::auth::action::READ
                && a.0 != crate::vm::codegen::auth::action::FUNCTION
        });
        self.auth_ignored.set(ignored);
        *self.auth_ignores.borrow_mut() = answers;
        match r {
            Some(Ok(prog)) => {
                self.auth_noop
                    .set(stmt_ignored && program_does_nothing(&prog));
                Some(Ok(()))
            }
            // A denial (or a malfunctioning authorizer) fails the statement;
            // any other error is the statement's own, reported when it runs.
            Some(Err(e)) if denied => Some(Err(e)),
            _ => Some(Ok(())),
        }
    }

    /// Run the authorizer over `stmt`'s legacy call sequence (the statements
    /// the VM does not compile). `SQLITE_DENY` fails the statement with
    /// SQLite's message; `SQLITE_IGNORE` of a column read or a function is
    /// accepted (recorded in `auth_ignores`), and of any other action
    /// rejects the statement.
    /// The authorizer calls of `sqlite3AnalysisLoad` after an ANALYZE
    /// (`OP_LoadAnalysis` of each database of `prog`): it reads the
    /// statistics back with `SELECT tbl,idx,stat FROM "db".sqlite_stat1`,
    /// prepared with the authorizer in place. The answers do not change
    /// the outcome (a failed load only leaves the estimates unchanged).
    pub(super) fn auth_analysis_load(&self, prog: &crate::vm::vdbe::Vdbe) {
        if !self.has_authorizer() {
            return;
        }
        for op in &prog.a_op {
            if op.opcode != crate::vm::opcodes::OP_LoadAnalysis {
                continue;
            }
            let db = match op.p1 {
                0 => String::from("main"),
                1 => String::from("temp"),
                i => match self.attached.get(i as usize - 2) {
                    Some(d) => d.name.clone(),
                    None => continue,
                },
            };
            let calls = [
                (a::SELECT, None, None, None),
                (
                    a::READ,
                    Some("sqlite_stat1"),
                    Some("tbl"),
                    Some(db.as_str()),
                ),
                (
                    a::READ,
                    Some("sqlite_stat1"),
                    Some("idx"),
                    Some(db.as_str()),
                ),
                (
                    a::READ,
                    Some("sqlite_stat1"),
                    Some("stat"),
                    Some(db.as_str()),
                ),
            ];
            for (code, a1, a2, a3) in calls {
                let taken = self.authorizer.borrow_mut().take();
                let Some(mut cb) = taken else { return };
                cb(code, a1, a2, a3, None);
                let mut slot = self.authorizer.borrow_mut();
                if slot.is_none() {
                    *slot = Some(cb);
                }
            }
        }
    }

    pub(super) fn run_auth_sequence(&self, stmt: &Statement) -> crate::error::Result<()> {
        use crate::error::Error;
        self.auth_ignored.set(false);
        self.auth_ignores.borrow_mut().clear();
        for e in self.auth_sequence(stmt) {
            let taken = self.authorizer.borrow_mut().take();
            let Some(mut cb) = taken else { return Ok(()) };
            let rc = cb(
                e.code,
                e.a1.as_deref(),
                e.a2.as_deref(),
                e.db.as_deref(),
                e.ctx.as_deref(),
            );
            let mut slot = self.authorizer.borrow_mut();
            if slot.is_none() {
                *slot = Some(cb);
            }
            drop(slot);
            if rc == 0 {
                continue;
            }
            match e.code {
                a::READ | a::FUNCTION if rc != 1 => {
                    self.auth_ignored.set(true);
                    self.auth_ignores
                        .borrow_mut()
                        .push((e.code, e.a1, e.a2, e.db, rc));
                    continue;
                }
                a::READ => {
                    let mut what =
                        format!("{}.{}", e.a1.unwrap_or_default(), e.a2.unwrap_or_default());
                    let db = e.db.unwrap_or_default();
                    if !self.attached.is_empty() || !db.eq_ignore_ascii_case("main") {
                        what = format!("{db}.{what}");
                    }
                    return Err(Error::Error(format!("access to {what} is prohibited")));
                }
                a::FUNCTION => {
                    return Err(Error::Error(format!(
                        "not authorized to use function: {}",
                        e.a2.unwrap_or_default()
                    )));
                }
                _ => return Err(Error::Error("not authorized".into())),
            }
        }
        Ok(())
    }
}

/// Whether `prog` does nothing: what is left of a statement whose
/// statement-level action the authorizer answered `SQLITE_IGNORE`.
#[allow(non_upper_case_globals)]
fn program_does_nothing(prog: &crate::vm::vdbe::Vdbe) -> bool {
    use crate::vm::opcodes::{
        OP_Expire, OP_Goto, OP_Halt, OP_Init, OP_Noop, OP_TableLock, OP_Transaction,
    };
    prog.a_op.iter().all(|op| {
        matches!(
            op.opcode,
            OP_Init | OP_Halt | OP_Goto | OP_Noop | OP_Transaction | OP_TableLock | OP_Expire
        )
    })
}
