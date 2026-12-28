//! Source positions for name-resolution errors (`sqlite3_error_offset`).
//!
//! SQLite records the offending expression's position when it reports `no such
//! column` / `ambiguous column name` — the shell's `^--- error here` caret
//! points at it. Resolution here happens far from the parser, so the error is
//! raised position-less and [`locate`] attaches the offset afterwards, from the
//! spans the parser left on the statement's column references:
//!
//! * the earliest reference in the statement spelled exactly as the message
//!   names it (a table name in `FROM` or a same-named column under another
//!   qualifier is not a match, unlike a plain text search);
//! * an ambiguity that arose from expanding `*` / `t.*` (the message then
//!   names `db.table.column`, which is not in the text) points at the star;
//! * a reference inside a join's `ON` carries no position in SQLite (the term
//!   is moved into the `WHERE` without one), so none is reported.
//!
//! The schema-expression errors `parameters prohibited in …` and `the "."
//! operator prohibited in …` point at the first parameter / dotted reference.

use alloc::vec::Vec;

use crate::error::Error;
use crate::sql::ast::{
    Expr, FromClause, InsertSource, ResultColumn, Select, Statement, UpsertAction, WindowSpec,
};

/// Marks an error SQLite reports with no position (`sqlite3_error_offset` is
/// -1): the shell then prints no caret, rather than guessing one.
pub(crate) const NO_OFFSET: usize = usize::MAX;

/// Attach the source offset of the offending reference to a position-less
/// `no such column` / `ambiguous column name` error raised for `stmt`, parsed
/// from `sql`. Any other error is returned unchanged.
pub(super) fn locate(stmt: &Statement, sql: &str, e: Error) -> Error {
    let Error::Error(msg) = &e else { return e };
    let off = if msg.starts_with("parameters prohibited in ") {
        first_parameter(sql)
    } else if msg.starts_with("subqueries prohibited in ") {
        // SQLite places `x IN (SELECT …)` at its left operand, and has no
        // position for a scalar or `EXISTS` subquery.
        let mut refs = Refs::default();
        // sqlite3CreateIndex resolves the partial-index WHERE first; once
        // it raised the error, only the part of the first term the walk
        // still visits can raise it again (the later error is reported).
        let part;
        match stmt {
            Statement::CreateIndex(ci)
                if ci.where_clause.as_ref().is_some_and(|w| {
                    let mut r = Refs::default();
                    r.expr(w, false);
                    !r.subqueries.is_empty()
                }) =>
            {
                part = ci
                    .columns
                    .first()
                    .and_then(|t| crate::vm::codegen::ddl::after_error_part(&t.expr));
                refs.opt(part.as_ref());
                refs.opt(ci.where_clause.as_ref());
            }
            _ => refs.statement(stmt),
        }
        match refs.subqueries.first() {
            Some(Expr::InSelect { expr, .. }) => {
                let toks = crate::sql::token::tokenize(sql).unwrap_or_default();
                Some(left_chain_offset(sql, &toks, expr).unwrap_or(NO_OFFSET))
            }
            _ => Some(NO_OFFSET),
        }
    } else if msg.starts_with("the \".\" operator prohibited in ") {
        let mut refs = Refs::default();
        let qualified = |refs: &Refs| {
            refs.columns
                .iter()
                .filter_map(|(c, _, _)| match c {
                    Expr::Column {
                        schema,
                        table: Some(_),
                        span,
                        ..
                    } => span
                        .0
                        .map(|(s, _)| (s as usize, 1 + usize::from(schema.is_some()))),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let found = match stmt {
            // The walk of an index term goes on after the error, which the
            // term's last qualified column raises last; the first term in
            // error ends the statement.
            Statement::CreateIndex(ci) => ci.columns.iter().find_map(|t| {
                let mut r = Refs::default();
                r.expr(&t.expr, false);
                qualified(&r).into_iter().max_by_key(|&(s, _)| s)
            }),
            _ => {
                refs.statement(stmt);
                qualified(&refs).into_iter().min_by_key(|&(s, _)| s)
            }
        };
        found.map(|(s, quals)| qualifier_start(sql, s, quals))
    } else {
        locate_column(stmt, sql, msg)
    };
    match off {
        Some(off) => {
            let Error::Error(msg) = e else { unreachable!() };
            Error::ErrorAt(msg, off)
        }
        None => e,
    }
}

/// Check (and complete) the source offset the VM recorded for a
/// name-resolution error ([`Error::ErrorAt`], `sqlite3RecordErrorOffsetOfExpr`):
/// the token at the offset must spell the name the message reports — the
/// column (for `no such column` / `ambiguous column name`) or the function.
/// A column reference `tbl.col` was recorded at its column-name token, and
/// SQLite reports it at the qualifier (TK_DOT has no offset of its own, so
/// the error lands on its left operand): step back over the `tbl .`
/// tokens. Returns the error unchanged when it carries no VM offset, or —
/// should the token not match — as a plain, position-less error for
/// [`locate`] to place.
pub(super) fn vm_located(sql: &str, e: Error) -> Error {
    let Error::ErrorAt(msg, off) = e else {
        return e;
    };
    if off == NO_OFFSET {
        return Error::ErrorAt(msg, off);
    }
    let column = msg
        .strip_prefix("no such column: ")
        .or_else(|| msg.strip_prefix("ambiguous column name: "))
        .map(|r| r.split(" - ").next().unwrap_or(r));
    // The function-call errors the VM records at the call (`%#T`).
    const FUNC: &[&str] = &[
        "wrong number of arguments to function ",
        "misuse of aggregate function ",
        "misuse of window function ",
        "FILTER may not be used with non-aggregate ",
        "ORDER BY may not be used with non-aggregate ",
        "second argument to ",
    ];
    if msg == "row value misused" {
        // Recorded at the operand's leftmost node: a `tbl.col` (or
        // `db.tbl.col`) lands on its first qualifier.
        let Ok(toks) = crate::sql::token::tokenize(sql) else {
            return Error::ErrorAt(msg, off);
        };
        let Some(mut i) = toks.iter().position(|t| t.start == off) else {
            return Error::ErrorAt(msg, off);
        };
        let is_name = |t: &crate::sql::token::Token| {
            matches!(
                t,
                crate::sql::token::Token::Word(_)
                    | crate::sql::token::Token::Ident(_)
                    | crate::sql::token::Token::Str(_)
            )
        };
        if is_name(&toks[i].token) {
            for _ in 0..2 {
                if i >= 2
                    && matches!(toks[i - 1].token, crate::sql::token::Token::Dot)
                    && is_name(&toks[i - 2].token)
                {
                    i -= 2;
                }
            }
        }
        return Error::ErrorAt(msg, toks[i].start);
    }
    if column.is_none()
        && !FUNC.iter().any(|f| msg.starts_with(f))
        && !msg.ends_with("() may not be used as a window function")
    {
        return Error::ErrorAt(msg, off);
    }
    let Ok(toks) = crate::sql::token::tokenize(sql) else {
        return Error::Error(msg);
    };
    let Some(mut i) = toks.iter().position(|t| t.start == off) else {
        return Error::Error(msg);
    };
    // A column of a `*` expansion is reported at the `*` (selectExpander).
    if matches!(toks[i].token, crate::sql::token::Token::Star) {
        return Error::ErrorAt(msg, off);
    }
    let word = |t: &crate::sql::token::Token| match t {
        // (a name may be written as a string: `t.'c'`)
        crate::sql::token::Token::Word(w)
        | crate::sql::token::Token::Ident(w)
        | crate::sql::token::Token::Str(w) => Some(w.to_ascii_lowercase()),
        _ => None,
    };
    let Some(tok) = word(&toks[i].token) else {
        return Error::Error(msg);
    };
    let ok = match column {
        Some(name) => {
            let name = name.trim_matches('"').to_ascii_lowercase();
            if name.starts_with(&alloc::format!("{tok}."))
                && matches!(
                    toks.get(i + 1).map(|t| &t.token),
                    Some(crate::sql::token::Token::Dot)
                )
            {
                // Already at the qualifier.
                return Error::ErrorAt(msg, off);
            }
            name == tok || name.ends_with(&alloc::format!(".{tok}"))
        }
        None => msg
            .to_ascii_lowercase()
            .contains(&alloc::format!("{tok}()")),
    };
    if !ok {
        return Error::Error(msg);
    }
    if column.is_some() {
        for _ in 0..2 {
            if i >= 2
                && matches!(toks[i - 1].token, crate::sql::token::Token::Dot)
                && word(&toks[i - 2].token).is_some()
            {
                i -= 2;
            }
        }
    }
    Error::ErrorAt(msg, toks[i].start)
}

/// [`locate`] for `no such column` / `ambiguous column name`.
fn locate_column(stmt: &Statement, sql: &str, msg: &str) -> Option<usize> {
    let rest = msg
        .strip_prefix("no such column: ")
        .or_else(|| msg.strip_prefix("ambiguous column name: "))?;
    let name = rest.split(" - ").next().unwrap_or(rest);
    if let Statement::CreateIndex(ci) = stmt
        && let Some(w) = &ci.where_clause
    {
        // sqlite3CreateIndex resolves the partial-index WHERE first. Once
        // it raised the error, only the part of the first term the walk
        // still visits can raise it again, the later error being reported.
        let first_at = |e: &Expr| {
            let mut r = Refs::default();
            r.expr(e, false);
            r.columns
                .iter()
                .filter(|(c, _, _)| spelled(c, name))
                .filter_map(|(c, _, _)| match c {
                    Expr::Column { span, .. } => span.0.map(|(s, _)| s as usize),
                    _ => None,
                })
                .min()
        };
        if let Some(at) = first_at(w) {
            let again = ci
                .columns
                .first()
                .and_then(|t| {
                    use crate::vm::codegen::ddl::{after_error_part, string_term_as_id};
                    let id = string_term_as_id(&t.expr);
                    after_error_part(id.as_ref().unwrap_or(&t.expr))
                })
                .and_then(|p| first_at(&p));
            return Some(qualifier_start(
                sql,
                again.unwrap_or(at),
                name.matches('.').count(),
            ));
        }
    }
    if let Statement::Update(u) = stmt
        && u.row_assignments.is_empty()
        && msg.starts_with("no such column: ")
    {
        // `sqlite3Update` resolves each SET expression, then looks its
        // target column up (`no such column: X`, with no position); with a
        // FROM clause the expressions are resolved later, by the query.
        for (target, e) in &u.assignments {
            if u.from.is_none() {
                let mut refs = Refs::default();
                refs.expr(e, false);
                if let Some(s) = refs
                    .columns
                    .iter()
                    .filter(|(c, _, _)| spelled(c, name))
                    .filter_map(|(c, _, _)| match c {
                        Expr::Column { span, .. } => span.0.map(|(s, _)| s as usize),
                        _ => None,
                    })
                    .min()
                {
                    return Some(qualifier_start(sql, s, name.matches('.').count()));
                }
            }
            if target.eq_ignore_ascii_case(name) {
                return Some(NO_OFFSET);
            }
        }
    }
    let mut refs = Refs::default();
    refs.statement(stmt);
    // (A CHECK constraint or a partial index ignores the database of a
    // `db.tbl.col` reference: the message names `tbl.col`.)
    let quals = name.matches('.').count();
    let ignored_db = |c: &Expr| match c {
        Expr::Column {
            schema: Some(_),
            table,
            column,
            ..
        } if quals == 1 => spelled(
            &Expr::Column {
                schema: None,
                table: table.clone(),
                column: column.clone(),
                quoted: false,
                span: crate::sql::ast::Span::none(),
            },
            name,
        ),
        _ => false,
    };
    refs.columns
        .iter()
        .filter_map(|(c, on, rank)| {
            let q = if matches!(c, Expr::Literal(..)) {
                // A string term: its name is the whole string.
                if spelled(c, name) { 0 } else { return None }
            } else if spelled(c, name) {
                quals
            } else if ignored_db(c) {
                2
            } else {
                return None;
            };
            match c {
                Expr::Column { span, .. } | Expr::Literal(_, span) => {
                    span.0.map(|(s, _)| (rank, s as usize, *on, q))
                }
                _ => None,
            }
        })
        .min_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)))
        .map(|(_, s, on, q)| {
            if on {
                NO_OFFSET
            } else {
                // The span covers the column name; SQLite points at the start
                // of the whole dotted reference.
                qualifier_start(sql, s, q)
            }
        })
        .or_else(|| {
            // `*`-expanded ambiguity names `db.table.column` / `*.alias.column`.
            (msg.starts_with("ambiguous") && name.matches('.').count() == 2 && refs.wildcard)
                .then(|| first_wildcard(sql))
                .flatten()
        })
}

/// The byte offset of the first bound parameter in `sql`.
fn first_parameter(sql: &str) -> Option<usize> {
    let toks = crate::sql::token::tokenize(sql).ok()?;
    toks.iter()
        .find(|t| matches!(t.token, crate::sql::token::Token::Param(_)))
        .map(|t| t.start)
}

/// Whether column reference `c` is written as the message's `name`.
fn spelled(c: &Expr, name: &str) -> bool {
    if let Expr::Literal(crate::sql::ast::Literal::Str(z), _) = c {
        // A CREATE INDEX string term (sqlite3StringToId).
        return z.eq_ignore_ascii_case(name);
    }
    let Expr::Column {
        schema,
        table,
        column,
        quoted,
        ..
    } = c
    else {
        return false;
    };
    let mut want = alloc::string::String::new();
    for q in [schema, table].into_iter().flatten() {
        want.push_str(q);
        want.push('.');
    }
    if *quoted {
        want.push('"');
        want.push_str(column);
        want.push('"');
    } else {
        want.push_str(column);
    }
    want.eq_ignore_ascii_case(name)
}

/// Step back from the column-name token at `start` over `quals` preceding
/// `qualifier .` pairs.
/// `sqlite3RecordErrorOffsetOfExpr` over the parser's tree: the offset of
/// the first node down the `pLeft` chain of `e` that has one. Calls (named
/// at their name or operator token), names and literals carry their token's
/// offset (`LIKE`, `GLOB`, `->` and `->>` are calls at their operator
/// token); operator nodes (`TK_IN`, `TK_COLLATE`, `TK_CAST`, unary and
/// binary operators, …) have none and defer to their left operand.
fn left_chain_offset(sql: &str, toks: &[crate::sql::token::Spanned], e: &Expr) -> Option<usize> {
    let mut e = e;
    loop {
        e = match e {
            Expr::Column {
                schema,
                table,
                span,
                ..
            } => {
                let (s, _) = span.0?;
                let quals = usize::from(table.is_some()) + usize::from(schema.is_some());
                return Some(qualifier_start(sql, s as usize, quals));
            }
            Expr::Parameter(p, span) => {
                return match span.0 {
                    Some((s, _)) => Some(s as usize),
                    None => toks
                        .iter()
                        .find(|t| matches!(&t.token, crate::sql::token::Token::Param(q) if q == p))
                        .map(|t| t.start),
                };
            }
            Expr::Literal(_, span)
            | Expr::Function { span, .. }
            | Expr::Binary {
                op:
                    crate::sql::ast::BinaryOp::JsonExtract
                    | crate::sql::ast::BinaryOp::JsonExtractText
                    | crate::sql::ast::BinaryOp::Like
                    | crate::sql::ast::BinaryOp::Glob,
                span,
                ..
            } => {
                return span.0.map(|(s, _)| s as usize);
            }
            Expr::Paren(x)
            | Expr::Unary { expr: x, .. }
            | Expr::IsNull { expr: x, .. }
            | Expr::InList { expr: x, .. }
            | Expr::InSelect { expr: x, .. }
            | Expr::Between { expr: x, .. }
            | Expr::Cast { expr: x, .. }
            | Expr::Collate { expr: x, .. } => x,
            Expr::Case {
                operand: Some(x), ..
            } => x,
            Expr::Binary { left, .. } => left,
            _ => return None,
        };
    }
}

fn qualifier_start(sql: &str, start: usize, quals: usize) -> usize {
    if quals == 0 {
        return start;
    }
    let Ok(toks) = crate::sql::token::tokenize(sql) else {
        return start;
    };
    match toks.iter().position(|t| t.start == start) {
        Some(i) if i >= 2 * quals => toks[i - 2 * quals].start,
        _ => start,
    }
}

/// The byte offset of the first result-column `*` in `sql` (a star after
/// `SELECT` / `DISTINCT` / `ALL` / `,` / `.`, i.e. not a multiplication or
/// `count(*)`).
fn first_wildcard(sql: &str) -> Option<usize> {
    use crate::sql::token::Token;
    let toks = crate::sql::token::tokenize(sql).ok()?;
    let mut prev: Option<&Token> = None;
    for t in &toks {
        let (tok, start) = (&t.token, &t.start);
        if matches!(tok, Token::Star)
            && match prev {
                Some(Token::Comma | Token::Dot) => true,
                Some(Token::Word(w)) => ["select", "distinct", "all"]
                    .iter()
                    .any(|k| w.eq_ignore_ascii_case(k)),
                _ => false,
            }
        {
            return Some(*start);
        }
        prev = Some(tok);
    }
    None
}

/// Every column reference of a statement (subqueries included), each flagged
/// with whether it sits in a join's `ON` constraint.
#[derive(Default)]
struct Refs<'a> {
    /// Each reference, whether it is in an `ON`, and its resolution rank.
    columns: Vec<(&'a Expr, bool, Vec<usize>)>,
    /// The rank of the compound arm (or `VALUES` row) being walked: SQLite
    /// resolves a compound's arms last-to-first (its `pPrior` chain).
    rank: Vec<usize>,
    /// Subquery expressions (scalar, `EXISTS`, `IN (SELECT …)`), in walk order.
    subqueries: Vec<&'a Expr>,
    wildcard: bool,
}

impl<'a> Refs<'a> {
    fn statement(&mut self, stmt: &'a Statement) {
        match stmt {
            Statement::Select(s) => self.select(s),
            Statement::CreateTable(ct) => {
                use crate::sql::ast::{ColumnConstraint, TableConstraint};
                for c in &ct.columns {
                    for k in &c.constraints {
                        match k {
                            ColumnConstraint::Check(e, _)
                            | ColumnConstraint::Default(e, _)
                            | ColumnConstraint::Generated { expr: e, .. } => self.expr(e, false),
                            _ => {}
                        }
                    }
                }
                for tc in &ct.constraints {
                    if let TableConstraint::Check(e, _) = tc {
                        self.expr(e, false);
                    }
                }
            }
            Statement::CreateIndex(ci) => {
                for t in &ci.columns {
                    // sqlite3StringToId: a string term (under an optional
                    // COLLATE) names a column, at the string's token.
                    let inner = match &t.expr {
                        Expr::Collate { expr, .. } => expr,
                        e => e,
                    };
                    if let Expr::Literal(crate::sql::ast::Literal::Str(_), _) = inner {
                        self.columns.push((inner, false, self.rank.clone()));
                    } else {
                        self.expr(&t.expr, false);
                    }
                }
                self.opt(ci.where_clause.as_ref());
            }
            Statement::Explain { stmt, .. } => self.statement(stmt),
            Statement::Insert(ins) => {
                for c in &ins.ctes {
                    self.select(&c.select);
                }
                match &ins.source {
                    InsertSource::Select(s) => self.select(s),
                    InsertSource::Values(rows) => {
                        for (i, row) in rows.iter().enumerate() {
                            self.rank.push(rows.len() - 1 - i);
                            row.iter().for_each(|e| self.expr(e, false));
                            self.rank.pop();
                        }
                    }
                    InsertSource::DefaultValues => {}
                }
                for u in &ins.upsert {
                    self.opt(u.target_where.as_ref());
                    if let UpsertAction::Update {
                        assignments,
                        where_clause,
                    } = &u.action
                    {
                        assignments.iter().for_each(|(_, e)| self.expr(e, false));
                        for (_, s) in &u.row_assignments {
                            self.select(s);
                        }
                        self.opt(where_clause.as_ref());
                    }
                }
                self.result_columns(&ins.returning);
            }
            Statement::Update(u) => {
                for c in &u.ctes {
                    self.select(&c.select);
                }
                u.assignments.iter().for_each(|(_, e)| self.expr(e, false));
                for (_, s) in &u.row_assignments {
                    self.select(s);
                }
                if let Some(f) = &u.from {
                    self.from(f);
                }
                self.opt(u.where_clause.as_ref());
                u.order_by.iter().for_each(|t| self.expr(&t.expr, false));
                self.opt(u.limit.as_ref());
                self.opt(u.offset.as_ref());
                self.result_columns(&u.returning);
            }
            Statement::Delete(d) => {
                for c in &d.ctes {
                    self.select(&c.select);
                }
                self.opt(d.where_clause.as_ref());
                d.order_by.iter().for_each(|t| self.expr(&t.expr, false));
                self.opt(d.limit.as_ref());
                self.opt(d.offset.as_ref());
                self.result_columns(&d.returning);
            }
            _ => {}
        }
    }

    fn opt(&mut self, e: Option<&'a Expr>) {
        if let Some(e) = e {
            self.expr(e, false);
        }
    }

    fn result_columns(&mut self, cols: &'a [ResultColumn]) {
        for c in cols {
            match c {
                ResultColumn::Expr { expr, .. } => self.expr(expr, false),
                _ => self.wildcard = true,
            }
        }
    }

    fn from(&mut self, f: &'a FromClause) {
        for t in core::iter::once(&f.first).chain(f.joins.iter().map(|j| &j.table)) {
            if let Some(s) = &t.subquery {
                self.select(s);
            }
            t.tvf_args
                .iter()
                .flatten()
                .for_each(|e| self.expr(e, false));
        }
        for j in &f.joins {
            if let Some(on) = &j.on {
                self.expr(on, true);
            }
        }
    }

    fn window(&mut self, w: &'a WindowSpec) {
        w.partition_by.iter().for_each(|e| self.expr(e, false));
        w.order_by.iter().for_each(|t| self.expr(&t.expr, false));
    }

    fn select(&mut self, sel: &'a Select) {
        for c in &sel.ctes {
            self.select(&c.select);
        }
        let arms: Vec<&'a Select> = core::iter::once(sel)
            .chain(sel.compound.iter().map(|(_, a)| a))
            .collect();
        let n = arms.len();
        for (i, arm) in arms.into_iter().enumerate() {
            self.rank.push(n - 1 - i);
            self.result_columns(&arm.columns);
            if let Some(f) = &arm.from {
                self.from(f);
            }
            self.opt(arm.where_clause.as_ref());
            arm.group_by.iter().for_each(|e| self.expr(e, false));
            self.opt(arm.having.as_ref());
            for (_, w) in &arm.window_defs {
                self.window(w);
            }
            self.rank.pop();
        }
        sel.order_by.iter().for_each(|t| self.expr(&t.expr, false));
        self.opt(sel.limit.as_ref());
        self.opt(sel.offset.as_ref());
    }

    /// Collect the column references of `e` (iteratively: the tree may be as
    /// deep as SQLite allows), descending into its subqueries.
    fn expr(&mut self, e: &'a Expr, on: bool) {
        let mut subs: Vec<&'a Select> = Vec::new();
        let mut windows: Vec<&'a WindowSpec> = Vec::new();
        let _ = crate::sql::ast::try_walk_operands(e, &mut |n| {
            match n {
                Expr::Column { .. } => self.columns.push((n, on, self.rank.clone())),
                Expr::Subquery(s) => {
                    self.subqueries.push(n);
                    subs.push(s)
                }
                Expr::Exists { select, .. } | Expr::InSelect { select, .. } => {
                    self.subqueries.push(n);
                    subs.push(select)
                }
                Expr::Function { over: Some(w), .. } => windows.push(w),
                _ => {}
            }
            Ok::<(), ()>(())
        });
        for w in windows {
            self.window(w);
        }
        for s in subs {
            self.select(s);
        }
    }
}
