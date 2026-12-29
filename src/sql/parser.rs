//! A hand-written recursive-descent parser with a Pratt expression core.
//!
//! It turns a token stream into [`Statement`]s. The grammar source of truth is
//! SQLite's `parse.y`; this implements the commonly-used core and grows toward
//! it. Precedence follows SQLite's operator table (`lang_expr.html`): from
//! loosest to tightest — `OR`, `AND`, `NOT`, comparison/`IS`/`IN`/`LIKE`/
//! `BETWEEN`, relational, bitwise, additive, multiplicative, `||`, then unary.

use crate::error::{Error, Result};
use crate::sql::ast::*;
use crate::sql::token::{Spanned, Token, tokenize};
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

// Binding powers (higher binds tighter).
const BP_OR: u8 = 10;
const BP_AND: u8 = 20;
const BP_NOT_PREFIX: u8 = 35;
const BP_EQ: u8 = 40; // = != IS IN LIKE GLOB BETWEEN
const BP_REL: u8 = 50; // < <= > >=
const BP_BIT: u8 = 60; // & | << >>
const BP_ADD: u8 = 70;
const BP_MUL: u8 = 80;
const BP_CONCAT: u8 = 90;
const BP_UNARY: u8 = 100;
// parse.y: COLLATE binds tighter than every binary operator, but the prefix
// operators (`-` `+` `~`, BITNOT precedence) bind tighter still:
// `-x COLLATE c` is `(-x) COLLATE c`.
const BP_COLLATE: u8 = 95;

/// Parse a SQL string into a list of statements (split on `;`).
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    parse_with_limits(sql, ParseLimits::default())
}

/// [`parse`] under a connection's own parse-time [`ParseLimits`].
pub(crate) fn parse_with_limits(sql: &str, limits: ParseLimits) -> Result<Vec<Statement>> {
    parse_one_with_limits_deep(sql, limits, false).map(|(v, _)| v)
}

/// `defer_tail`: the statements are a connection's own, compiled by the VM,
/// which raises a [`CreateTable::deferred_error`] /
/// [`CreateTrigger::deferred_error`] after its schema checks. Every other
/// caller (schema text, module declarations, analysis) gets the error.
fn parse_one_with_limits_deep(
    sql: &str,
    limits: ParseLimits,
    defer_tail: bool,
) -> Result<(Vec<Statement>, bool)> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser::new(tokens, sql);
    parser.limits = limits;
    parser.defer_tail = defer_tail;
    let deep = alloc::rc::Rc::new(core::cell::Cell::new(false));
    parser.deep = Some(alloc::rc::Rc::clone(&deep));
    let stmts = parse_tokens(parser)?;
    Ok((stmts, deep.get()))
}

/// [`parse_one`] under a connection's own parse-time [`ParseLimits`]. Also
/// reports whether the statement nests deeply (expression height or parser
/// depth in the hundreds) — such a tree is better not copied around (e.g.
/// into a statement cache).
pub(crate) fn parse_one_with_limits(sql: &str, limits: ParseLimits) -> Result<(Statement, bool)> {
    let (stmts, deep) = parse_one_with_limits_deep(sql, limits, true)?;
    Ok((one_statement(stmts)?, deep))
}

/// Parse SQL given as raw bytes, which need not be valid UTF-8: SQLite accepts
/// arbitrary bytes inside string literals (kept verbatim in the resulting text
/// value), quoted identifiers and comments. Valid UTF-8 input parses exactly as
/// [`parse`]. A string literal holding non-UTF-8 bytes is represented as
/// `CAST(x'…' AS TEXT)`, the byte-preserving way to spell such a text value.
pub fn parse_bytes(sql: &[u8]) -> Result<Vec<Statement>> {
    match core::str::from_utf8(sql) {
        Ok(s) => parse(s),
        Err(_) => {
            let shadow = crate::sql::token::utf8_shadow(sql);
            let tokens = crate::sql::token::tokenize_bytes(&shadow, sql)?;
            let mut parser = Parser::new(tokens, &shadow);
            parser.raw = Some(sql.to_vec());
            parse_tokens(parser)
        }
    }
}

/// `renameParseSql`'s `sqlite3RunParser` in `PARSE_MODE_RENAME`: parse the
/// single schema statement `sql`, also returning the `RenameToken` list that
/// maps the name strings of the tree to their source tokens.
pub(crate) fn parse_rename(sql: &str) -> Result<(Statement, Vec<RenameToken>)> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser::new(tokens, sql);
    parser.rename = Some(Vec::new());
    let stmts = parse_tokens_in(&mut parser)?;
    let list = parser.rename.take().unwrap_or_default();
    Ok((one_statement(stmts)?, list))
}

fn parse_tokens(mut parser: Parser) -> Result<Vec<Statement>> {
    parse_tokens_in(&mut parser)
}

fn parse_tokens_in(parser: &mut Parser) -> Result<Vec<Statement>> {
    let mut statements = Vec::new();
    loop {
        while parser.eat(&Token::Semicolon) {}
        if parser.at_end() {
            break;
        }
        parser.max_param = 0; // parameters are numbered per statement
        parser.param_names.clear();
        parser.register_ref = None; // `#N` diagnostics are per statement too
        parser.hex_err = None;
        parser.hex_neg_lit = None;
        parser.hex_carry = parser.defer_tail && parser.at_coded_statement();
        parser.has_with = false;
        parser.depth.set(STMT_BASE_DEPTH);
        let result = parser.statement().and_then(|stmt| {
            if !parser.at_end() && !parser.check(&Token::Semicolon) {
                Err(parser.err("expected ';' or end of input after statement"))
            } else {
                crate::sql::depth::check_statement(&stmt, parser.limits.expr_depth)?;
                Ok(stmt)
            }
        });
        let result = match (result, parser.hex_err.take()) {
            // The literals are carried to the VM, which raises the error if
            // it codes one.
            (Ok(stmt), Some(_)) if parser.hex_carry && codes_hex_literals(&stmt) => Ok(stmt),
            (Ok(_), Some(e)) => Err(e),
            (r, _) => r,
        };
        statements.push(parser.apply_register_ref(result)?);
    }
    Ok(statements)
}

/// Resolve `WINDOW name AS (base …)` refinement chains in place (SQLite's
/// `sqlite3WindowChain`). A definition that names a base window inherits the
/// base's `PARTITION BY` / `ORDER BY`; it may **not** override them, nor supply a
/// frame when the base already carries one — each is rejected with the same text
/// SQLite uses, checked PARTITION → ORDER BY → frame. The frame itself is never
/// inherited (a base with a frame is an error, so there is none to copy). A base
/// that is not an *earlier* definition in the same clause is silently dropped, as
/// SQLite ignores forward and unknown base references inside a `WINDOW` clause.
fn resolve_window_def_chains(defs: &mut [(String, WindowSpec)]) -> Result<()> {
    for i in 0..defs.len() {
        let Some(base) = defs[i].1.base_name.clone() else {
            continue;
        };
        // Only *earlier* definitions are visible (and are already resolved).
        let Some(pexist) = defs[..i]
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(&base))
            .map(|(_, s)| s.clone())
        else {
            defs[i].1.base_name = None;
            continue;
        };
        let spec = &defs[i].1;
        let zerr = if !spec.partition_by.is_empty() {
            Some("PARTITION clause")
        } else if !pexist.order_by.is_empty() && !spec.order_by.is_empty() {
            Some("ORDER BY clause")
        } else if pexist.frame.is_some() {
            Some("frame specification")
        } else {
            None
        };
        if let Some(zerr) = zerr {
            return Err(Error::Error(format!(
                "cannot override {zerr} of window: {base}"
            )));
        }
        let spec = &mut defs[i].1;
        spec.partition_by = pexist.partition_by;
        if !pexist.order_by.is_empty() {
            spec.order_by = pexist.order_by;
        }
        spec.base_name = None;
    }
    Ok(())
}

/// Reject `f(…) FILTER (WHERE …) OVER (…)` when `f` is a non-aggregate window
/// function (a ranking/value function like `rank`, `row_number`, `first_value`,
/// `lag`, …). `FILTER` is only meaningful on aggregate window functions, so
/// SQLite raises "FILTER clause may only be used with aggregate window functions"
/// at prepare time. Aggregate window functions (`sum`/`count`/… `OVER (…)`) keep
/// their `FILTER`.
fn reject_filter_on_nonaggregate_window(
    name: &str,
    filter: &Option<Box<Expr>>,
    over: &Option<WindowSpec>,
) -> Result<()> {
    if filter.is_some()
        && over.is_some()
        && matches!(
            name.to_ascii_lowercase().as_str(),
            "row_number"
                | "rank"
                | "dense_rank"
                | "percent_rank"
                | "cume_dist"
                | "ntile"
                | "first_value"
                | "last_value"
                | "nth_value"
                | "lag"
                | "lead"
        )
    {
        return Err(Error::Error(
            "FILTER clause may only be used with aggregate window functions".into(),
        ));
    }
    Ok(())
}

/// `when_then.push((*cond, *result))` out of line, keeping the unboxed
/// pair out of [`Parser::case_expr`]'s (recursive) frame.
#[inline(never)]
#[allow(clippy::boxed_local)] // the operands arrive boxed on purpose
fn push_when_then(when_then: &mut Vec<(Expr, Expr)>, cond: Box<Expr>, result: Box<Expr>) {
    when_then.push((*cond, *result));
}

/// Wrap a `lag`/`lead` offset expression so a **non-integer** offset yields the
/// function's default (SQLite's behavior): `lag(v, 1.9)` is `NULL` for every row,
/// `lag(v, 2.5, 'D')` is `'D'`. SQLite requires the offset be integer-valued
/// under numeric affinity — `2.0`, `'2'`, `'2x'`, and `1+1` all pass, but `1.9`,
/// `1.5+0.5`… and `NULL` do not — and a non-integer makes the target row fall out
/// of the partition, so the default is returned. We reproduce that without a
/// runtime special-case by desugaring the offset to
/// `CASE WHEN CAST(off AS INTEGER) = CAST(off AS REAL) THEN off ELSE <far> END`,
/// where `<far>` is a sentinel larger than any partition so the shift always
/// lands outside it (chosen to never overflow `i64` when added to a row index).
fn lag_lead_offset_guard(off: Expr) -> Expr {
    // 10^15: beyond any in-memory partition, yet `row_index + far` cannot overflow.
    const FAR: i64 = 1_000_000_000_000_000;
    let cast = |ty: &str| Expr::Cast {
        expr: Box::new(off.clone()),
        type_name: ty.into(),
    };
    Expr::Case {
        operand: None,
        when_then: alloc::vec![(
            Expr::Binary {
                op: BinaryOp::Eq,
                left: Box::new(cast("INTEGER")),
                right: Box::new(cast("REAL")),
                span: Span::none(),
            },
            off,
        )],
        else_result: Some(Box::new(Expr::literal(Literal::Integer(FAR)))),
    }
}

/// A string literal whose bytes are not valid UTF-8, spelled as
/// `CAST(x'…' AS TEXT)`: the cast preserves the bytes exactly, yielding the same
/// text value SQLite produces for the literal.
fn raw_text_literal(bytes: Vec<u8>) -> Expr {
    Expr::Cast {
        expr: Box::new(Expr::literal(Literal::Blob(bytes))),
        type_name: String::from("TEXT"),
    }
}

/// Parse exactly one statement, erroring if there is trailing input.
pub fn parse_one(sql: &str) -> Result<Statement> {
    one_statement(parse(sql)?)
}

/// The "hex literal too big: …" that coding the statement `sql` (a trigger
/// step's text) raises, if any: SQLite reports it when the step is coded,
/// as the trigger fires, so CREATE TRIGGER keeps a placeholder instead.
pub(crate) fn hex_literal_error(sql: &str) -> Option<String> {
    if !sql.contains("0x") && !sql.contains("0X") {
        return None;
    }
    match parse_one(sql) {
        Err(Error::ParseAt(m, _)) if m.starts_with("hex literal too big") => Some(m),
        _ => None,
    }
}

/// The terms of the first PRIMARY KEY / UNIQUE table constraint of the
/// `CREATE TABLE` statement `sql` that has an expression term, up to that
/// term (a `COLLATE` dropped): `sqlite3CreateIndex` resolves each in turn
/// before refusing the expression with "expressions prohibited in PRIMARY
/// KEY and UNIQUE constraints"; and the byte offset of the list.
pub(crate) fn pk_expr_terms(sql: &str) -> (Vec<Expr>, usize) {
    let Ok(tokens) = tokenize(sql) else {
        return (Vec::new(), 0);
    };
    let mut parser = Parser::new(tokens, sql);
    parser.pk_expr_terms = Some((Vec::new(), 0));
    let _ = parse_tokens_in(&mut parser);
    parser.pk_expr_terms.take().unwrap_or_default()
}

/// [`hex_literal_error`] with the literal's byte offset in `sql`.
pub(crate) fn hex_literal_error_at(sql: &str) -> Option<(String, usize)> {
    if !sql.contains("0x") && !sql.contains("0X") {
        return None;
    }
    match parse_one(sql) {
        Err(Error::ParseAt(m, o)) if m.starts_with("hex literal too big") => Some((m, o)),
        _ => None,
    }
}

/// Parse one statement of a nested parse (`sqlite3NestedParse`, the VM's
/// code generator for DDL): `#N` is a register reference, kept as the
/// parameter `Param::Named("#N")`.
pub(crate) fn parse_nested(sql: &str) -> Result<Statement> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser::new(tokens, sql);
    parser.nested = true;
    one_statement(parse_tokens(parser)?)
}

/// Parse one statement read back from a `sqlite_schema` row
/// (`db->init.busy`): a `CREATE TRIGGER`'s `ON db.table` qualifier is not
/// checked against the trigger's database (`sqlite3BeginTrigger` drops it).
pub(crate) fn parse_schema(sql: &str) -> Result<Statement> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser::new(tokens, sql);
    parser.schema_text = true;
    one_statement(parse_tokens(parser)?)
}

/// [`parse_one`] for raw byte SQL (see [`parse_bytes`]).
pub fn parse_one_bytes(sql: &[u8]) -> Result<Statement> {
    one_statement(parse_bytes(sql)?)
}

fn one_statement(mut stmts: Vec<Statement>) -> Result<Statement> {
    match stmts.len() {
        1 => Ok(stmts.pop().unwrap()),
        0 => Err(Error::Parse("empty statement".into())),
        _ => Err(Error::Parse("expected a single statement".into())),
    }
}

/// Render one token of a `CREATE VIRTUAL TABLE … USING m(…)` argument back to
/// the string a virtual-table module receives. Module arguments are not SQL
/// expressions — SQLite hands them over verbatim — so this reproduces the
/// literal's value (e.g. `Integer(5)` → `"5"`, `Str("a")` → `"a"`).
/// Resolve the schema qualifier of a `CREATE TEMP <object>`: an absent qualifier
/// becomes the implicit `temp` database, an explicit `temp` is kept, and `main`
/// (always a real, non-temp database) is rejected — sqlite requires a temporary
/// object's name to be unqualified. An unknown attached-database qualifier is left
/// as-is: the executor reports `unknown database <x>` for it, which sqlite also
/// checks before the temp-qualification rule.
/// `sqlite3Dequote` of a column's type text: a type that starts with a
/// quote character is the content of that quoted string (doubled quotes
/// folded), whatever follows it; any other type is unchanged.
/// `sqlite3AddColumn`'s standard-typename check of the type text `t`:
/// `sqlite3DequoteToken` (a token quoted all around, with no quote inside)
/// then a case-insensitive match of one of `sqlite3StdType`.
fn is_std_type_token(t: &str) -> bool {
    let b = t.as_bytes();
    if b.len() < 3 {
        return false;
    }
    let is_quote = |c: u8| matches!(c, b'"' | b'\'' | b'`' | b'[');
    let z = if is_quote(b[0]) && !b[1..b.len() - 1].iter().any(|&c| is_quote(c)) {
        &b[1..b.len() - 1]
    } else {
        b
    };
    ["INT", "INTEGER", "REAL", "TEXT", "BLOB", "ANY"]
        .iter()
        .any(|k| z.eq_ignore_ascii_case(k.as_bytes()))
}

fn dequote_type(t: &str) -> String {
    let b = t.as_bytes();
    let close = match b.first() {
        Some(b'\'') => b'\'',
        Some(b'"') => b'"',
        Some(b'`') => b'`',
        Some(b'[') => b']',
        _ => return String::from(t),
    };
    let mut out = Vec::new();
    let mut i = 1;
    while i < b.len() {
        if b[i] == close {
            if b.get(i + 1) == Some(&close) {
                out.push(close);
                i += 2;
                continue;
            }
            break;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// An expression without its (node-less) parentheses.
fn strip_parens(mut e: &Expr) -> &Expr {
    while let Expr::Paren(x) = e {
        e = x;
    }
    e
}

/// Whether every term of a VALUES row is certainly constant to
/// `sqlite3ExprListIsConstant` (and has no COLLATE): literals, parameters,
/// the CURRENT_* keywords and operators over them. Anything else (function
/// calls, columns, subqueries, RAISE, …) answers false — those rows are
/// left to the compiler, which knows the functions.
fn values_row_is_constant(row: &[Expr]) -> bool {
    fn constant(e: &Expr) -> bool {
        match e {
            Expr::Literal(_, _) | Expr::Parameter(_, _) => true,
            Expr::Function {
                name,
                args,
                filter: None,
                over: None,
                ..
            } if args.is_empty() => matches!(
                name.to_ascii_lowercase().as_str(),
                "current_date" | "current_time" | "current_timestamp"
            ),
            Expr::Paren(x) | Expr::Unary { expr: x, .. } | Expr::Cast { expr: x, .. } => {
                constant(x)
            }
            // Names are not resolved yet: `IS` / `IS NOT` (`TRUE` could be
            // a column) is not constant (`exprIsConst(…, 6)`), unless its
            // right side is NULL (`binaryToUnaryIfNull`: TK_ISNULL).
            Expr::Binary {
                op: BinaryOp::Is | BinaryOp::IsNot,
                left,
                right,
                ..
            } => matches!(**right, Expr::Literal(Literal::Null, _)) && constant(left),
            Expr::Binary { left, right, .. } => constant(left) && constant(right),
            Expr::IsNull { expr, .. } => constant(expr),
            Expr::RowValue(v) => v.iter().all(constant),
            // `x IN ()` is the constant FALSE (`x NOT IN ()` TRUE).
            Expr::InList { list, .. } if list.is_empty() => true,
            Expr::Between {
                expr, low, high, ..
            } => constant(expr) && constant(low) && constant(high),
            _ => false,
        }
    }
    row.iter().all(constant)
}

fn temp_object_schema(schema: Option<String>, unqualified_msg: &str) -> Result<Option<String>> {
    match schema.as_deref() {
        None => Ok(Some("temp".into())),
        Some(s) if s.eq_ignore_ascii_case("temp") => Ok(schema),
        Some(s) if s.eq_ignore_ascii_case("main") => Err(Error::Parse(unqualified_msg.into())),
        Some(_) => Ok(schema),
    }
}

/// The parse-time limits SQLite enforces while building the parse tree.
///
/// - `expr_depth` (`SQLITE_LIMIT_EXPR_DEPTH`): the maximum expression-tree
///   height, checked as each node is built — `Expression tree is too large
///   (maximum depth N)`. Parentheses add no height (SQLite builds no node for
///   them); every operator, function, `CASE`, `CAST`, `COLLATE` and subquery
///   adds one. The same limit bounds the *sum* of the heights of the enclosing
///   expressions of a nested subquery (SQLite's name resolver accumulates
///   `Parse.nHeight` as it descends), which is what limits nested scalar
///   subqueries to a few dozen levels.
/// - `parser_depth` (`SQLITE_LIMIT_PARSER_DEPTH`): the maximum depth of the
///   LALR parser stack — `Recursion limit`. The recursive-descent parser
///   emulates the stack depth each nested construct costs in SQLite's
///   grammar (one entry per open parenthesis, three per nested function call,
///   …), so nesting is refused at the same point.
/// - `compound_select` (`SQLITE_LIMIT_COMPOUND_SELECT`): the maximum number of
///   arms in one compound `SELECT` — `too many terms in compound SELECT`.
///
/// Together these bound the depth of every tree the parser produces, which is
/// what keeps the recursive passes over it (name resolution, planning,
/// evaluation, `Clone`/`Drop`) inside the native stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ParseLimits {
    /// `SQLITE_LIMIT_EXPR_DEPTH` (`<= 0` disables the check).
    pub expr_depth: i32,
    /// `SQLITE_LIMIT_PARSER_DEPTH`.
    pub parser_depth: i32,
    /// `SQLITE_LIMIT_COMPOUND_SELECT` (`<= 0` disables the check).
    pub compound_select: i32,
    /// The connection has read its schema (`DBFLAG_EncodingFixed`). A
    /// parse-action error (`#N`, an out-of-range `?N`) triggered by the
    /// statement's terminator is raised after the `cmd` reduction; its byte
    /// offset survives only when that reduction did not load the schema
    /// (whose nested statements reset `errByteOffset`).
    pub schema_read: bool,
}

impl Default for ParseLimits {
    fn default() -> Self {
        let d = &crate::limits::DEFAULTS;
        ParseLimits {
            expr_depth: d[crate::limits::EXPR_DEPTH as usize],
            parser_depth: d[crate::limits::PARSER_DEPTH as usize],
            compound_select: d[crate::limits::COMPOUND_SELECT as usize],
            schema_read: false,
        }
    }
}

/// Emulated LALR stack depth at the start of every statement: the initial
/// state entry, the reduced (empty) `explain` prefix, plus one entry reserved
/// for the innermost leaf token, which SQLite shifts before reducing it.
const STMT_BASE_DEPTH: usize = 3;

/// Expression height / parser depth past which a statement counts as deeply
/// nested (see [`parse_one_with_limits`]).
const DEEP_HEIGHT: u32 = 100;
const DEEP_PARSER_DEPTH: usize = 300;

struct Parser {
    tokens: Vec<Spanned>,
    /// The original SQL text, for slicing verbatim spans (e.g. result-column
    /// names of unaliased expressions).
    source: String,
    /// The original bytes when the SQL was not valid UTF-8 (`source` is then its
    /// same-length UTF-8 shadow — see [`crate::sql::token::utf8_shadow`]).
    raw: Option<Vec<u8>>,
    pos: usize,
    /// Emulated depth of SQLite's LALR parser stack at the current position
    /// (see [`ParseLimits::parser_depth`]).
    ///
    /// Shared via [`Rc`] so a [`DepthGuard`] can restore it on drop without
    /// borrowing the parser, which stays mutably borrowed during recursion.
    depth: alloc::rc::Rc<core::cell::Cell<usize>>,
    /// Parse-time limits.
    limits: ParseLimits,
    /// SQLite expression height (`Expr.nHeight`) of the expression most
    /// recently returned by an expression-parsing method — a side channel that
    /// lets each new node's height be derived from its children's without
    /// re-walking them. A `SELECT` parse leaves its `heightOfSelect` here.
    last_h: u32,
    /// Set once the parse nests deeply (see [`parse_one_with_limits`]).
    deep: Option<alloc::rc::Rc<core::cell::Cell<bool>>>,
    /// Largest positional parameter number assigned so far in the CURRENT
    /// statement. A bare `?` is numbered one greater (SQLite's rule), so its
    /// index is fixed by parse position rather than evaluation order (which would
    /// mis-map under AND/OR short-circuit). Reset per statement in [`parse`].
    max_param: u32,
    /// Named parameters seen so far in the CURRENT statement. SQLite gives a
    /// name its number on first appearance (one greater than the largest so
    /// far), so names take part in the numbering of a later bare `?`
    /// (`SELECT :a, ?` numbers `?` as 2). Reset with [`max_param`](Self::max_param).
    param_names: Vec<String>,
    /// True while parsing the statements of a `CREATE TRIGGER … BEGIN … END`
    /// body. SQLite's trigger-step grammar forbids the `ORDER BY`/`LIMIT`
    /// row-limit extension on a body `UPDATE`/`DELETE`, so those are flagged only
    /// in this context.
    in_trigger_body: bool,
    /// The last table-level `PRIMARY KEY(…)` list ended in `AUTOINCREMENT`.
    pk_autoinc: bool,
    /// Whether errors past a CREATE TABLE's name / in a trigger body are
    /// deferred into the statement (see [`parse_one_with_limits_deep`]).
    defer_tail: bool,
    /// The error of the last table-level `PRIMARY KEY` / `UNIQUE` column
    /// list (an expression or a `NULLS` term), raised by its reduction.
    pk_list_err: Option<String>,
    /// [`pk_expr_terms`]: records the terms of the first PRIMARY KEY /
    /// UNIQUE table constraint that has an expression term.
    pk_expr_terms: Option<(Vec<Expr>, usize)>,
    /// The explicit `COLLATE` of each term of the last `PRIMARY KEY` /
    /// `UNIQUE` sortlist [`Parser::paren_columns_dir`] parsed.
    key_colls: Vec<Option<String>>,
    /// `pParse->bHasWith`: a common table expression was named earlier in
    /// the statement (multi-row VALUES then never uses a co-routine).
    has_with: bool,
    /// An error a CREATE TABLE parse action raises that the compiler also
    /// raises for a statement that parses (see `create_table`): only a
    /// syntax error after its token needs it. `(message, token index)`.
    soft_reduce: Option<(String, usize)>,
    /// CREATE TABLE: the first error of a parse action on the new table
    /// (a PRIMARY KEY / UNIQUE constraint's), with the index of the token
    /// whose arrival reduces it. Kept apart from [`register_ref`]: with
    /// `IF NOT EXISTS` naming an existing table the action does nothing.
    ///
    /// [`register_ref`]: Self::register_ref
    ct_action_err: Option<(String, usize)>,
    /// CREATE TABLE: the column definition being parsed, as far as its
    /// parse actions have run (name, type, the constraints so far).
    col_partial: Option<ColumnDef>,
    /// CREATE TABLE: the columns and table constraints whose parse actions
    /// ran before a syntax error (with the PRIMARY KEY / UNIQUE term
    /// collations): their errors (`sqlite3AddColumn`, `sqlite3AddCollateType`,
    /// …) come first.
    ct_partial: Option<CtPartial>,
    /// CREATE TABLE: for each column, the index of the token after its type
    /// (whose arrival reduces `sqlite3AddColumn`) and after each of its
    /// constraints; an error at or before that token stops the parse
    /// before the action runs.
    ct_col_ends: Vec<Vec<usize>>,
    /// CREATE TABLE: the same for each table constraint.
    ct_tcons_ends: Vec<usize>,
    /// First trigger-body grammar violation seen while `in_trigger_body`, recorded
    /// rather than thrown so the executor can surface it only after resolving the
    /// trigger target (see [`ast::CreateTrigger::body_error`]). First-wins.
    trigger_body_err: Option<String>,
    /// Like `trigger_body_err`, but ignoring the qualified-DML-target violation,
    /// which SQLite only raises for a trigger that does not live in `temp` (see
    /// [`ast::CreateTrigger::body_error_temp`]). First-wins.
    trigger_body_err_temp: Option<String>,
    /// The first error recorded while parsing the current trigger step
    /// where SQLite stops parsing: its message, the byte offset of the
    /// token it is raised at, and its caret offset (if it names the token).
    trigger_body_rec: Option<(String, usize, Option<usize>)>,
    /// A `#N` register reference seen in an expression (`SELECT #1`). SQLite's
    /// grammar accepts these only in a *nested* parse, which user SQL never is;
    /// its `expr ::= VARIABLE` action raises `near "#N": syntax error` but the
    /// LALR automaton keeps processing the token that triggered the reduction,
    /// so a syntax error raised at that same token replaces this one. Recorded
    /// (first-wins) and resolved by [`Parser::apply_register_ref`].
    register_ref: Option<RegisterRef>,
    /// VM DDL area: this is a nested parse (`sqlite3NestedParse`), where a
    /// `#N` register reference is an expression (`TK_REGISTER`).
    nested: bool,
    /// ALTER area: `PARSE_MODE_RENAME` — the `RenameToken` list
    /// (`Parse.pRename`) that [`parse_rename`] builds; `None` in a normal
    /// parse, which then records nothing.
    rename: Option<Vec<RenameToken>>,
    /// `codeInteger`'s "hex literal too big" for the statement being parsed:
    /// SQLite raises it while *coding* the expression, so a syntax error
    /// anywhere in the statement outranks it, and of several the last one
    /// coded (here: the last in source order) wins. Resolved once the
    /// statement parses (see [`parse_tokens_in`]).
    hex_err: Option<Error>,
    /// Token index of a hex literal whose negated error was already recorded
    /// at its unary minus (so the literal itself records nothing).
    hex_neg_lit: Option<usize>,
    /// The statement being parsed is one whose expressions the VM codes as
    /// SQLite does (and a connection's own): its too-big hex literals are
    /// [`hex_carrier`]s, raised only if coded.
    hex_carry: bool,
    /// Schema text (`db->init.busy`): a statement read back from a
    /// `sqlite_schema` row. `sqlite3BeginTrigger` then ignores the database
    /// qualifier of the trigger's table (it is the schema's own).
    schema_text: bool,
}

/// A `RenameToken` (alter.c): the source token a name string of the parse
/// tree was created from. The parse-tree element is identified by the heap
/// address of its `String`, the counterpart of the C `const void *p` (the
/// address of an `Expr`, or of a `zName` buffer): it is unique while the
/// tree is alive, and a clone of the string gets a new address, exactly as a
/// duplicated C object is not in the map.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RenameToken {
    /// `p`: the address of the name's bytes (`str::as_ptr`).
    pub key: usize,
    /// `t.z`: byte offset of the token in the SQL text.
    pub start: u32,
    /// `t.z + t.n`: byte offset just past the token.
    pub end: u32,
}

/// A recorded `#N` register-reference diagnostic (see [`Parser::register_ref`]).
struct RegisterRef {
    /// The `near "#N": syntax error` message.
    msg: String,
    /// Byte offset of the `#N` token, for the CLI's `^--- error here` caret
    /// (`None` for a message without a `%T` token).
    offset: Option<usize>,
    /// Index of the token *after* `#N` — the lookahead that triggers sqlite's
    /// erroring `expr ::= VARIABLE` reduction, and the last token its parser
    /// processes before abandoning the statement.
    trigger_idx: usize,
    /// The erroring action built no expression (`#N`: `A = 0`), so the
    /// enclosing reductions see none and raise nothing of their own.
    null_expr: bool,
    /// Raised by a semantic check of a parse action (`sqlite3ErrorMsg`
    /// outside the grammar): reported as [`Error::Error`].
    semantic: bool,
}

impl RegisterRef {
    /// The recorded error, with its offset when it has one.
    fn error(&self) -> Error {
        match (self.offset, self.semantic) {
            (_, true) => Error::Error(self.msg.clone()),
            (Some(o), false) => Error::ParseAt(self.msg.clone(), o),
            (None, false) => Error::Parse(self.msg.clone()),
        }
    }
}

/// One parsed `seltablist` term (see [`Parser::seltab_term`]).
enum FromTerm {
    /// An ordinary term.
    One(TableRef),
    /// A leading parenthesized list with no alias or `ON` / `USING`: its
    /// terms are spliced into the enclosing list.
    Flatten(FromClause),
}

/// Restores the parser's emulated stack depth when dropped, so the accounting
/// stays balanced across every exit path (including the `?` operator).
struct DepthGuard {
    depth: alloc::rc::Rc<core::cell::Cell<usize>>,
    prev: usize,
}

impl core::ops::Drop for DepthGuard {
    fn drop(&mut self) {
        self.depth.set(self.prev);
    }
}

/// Whether `e` is SQLite's `EP_IsFalse` integer literal `0` — the operand that
/// lets `sqlite3ExprAnd` fold a whole `AND` to `0` at parse time.
fn is_false_literal(e: &Expr) -> bool {
    matches!(e, Expr::Literal(Literal::Integer(0), _)) || is_folded_int(e) == Some(0)
}

/// Whether `e` contains a function call outside any subquery (SQLite's
/// propagated `EP_HasFunc` flag), which blocks the parse-time `AND` fold.
/// The infix `LIKE` / `GLOB` / `->` / `->>` operators are function calls
/// in SQLite (`sqlite3ExprFunction`).
fn has_func(e: &Expr) -> bool {
    let mut found = false;
    crate::sql::ast::walk_shallow(e, &mut |n| {
        if matches!(
            n,
            Expr::Function { .. }
                | Expr::Binary {
                    op: BinaryOp::Like
                        | BinaryOp::Glob
                        | BinaryOp::JsonExtract
                        | BinaryOp::JsonExtractText,
                    ..
                }
        ) {
            found = true;
        }
    });
    found
}

/// Whether parsing `e` did something SQLite keeps after deleting it (the
/// `sqlite3ExprAnd` fold): a subquery took a `selId`, a parameter took a
/// number.
fn parse_side_effects(e: &Expr) -> bool {
    let mut found = false;
    crate::sql::ast::walk_shallow(e, &mut |n| {
        found |= matches!(
            n,
            Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::InSelect { .. }
                | Expr::Parameter(..)
                | Expr::FalseAnd { .. }
        );
    });
    found
}

/// `sqlite3PExprIsNull`: `x ISNULL` / `x NOTNULL` where `x` is a non-NULL
/// literal (under any `+`/`-` prefixes) folds to the integer `0`/`1` at parse
/// time, so a chain of them never grows the tree. The folded integer is not
/// a plain literal (`Expr.op2` is set: it is no ORDER BY column number), so
/// it stays an `IsNull` node over the literal `0` ([`is_folded_int`]).
fn fold_is_null(expr: Expr, negated: bool) -> Expr {
    let mut p = &expr;
    while let Expr::Unary {
        op: UnaryOp::Negate | UnaryOp::Identity,
        expr: x,
    }
    | Expr::Paren(x) = p
    {
        p = x;
    }
    let folded = is_folded_int(p).is_some();
    let folds = folded
        || matches!(
            p,
            Expr::Literal(
                Literal::Integer(_) | Literal::Real(_) | Literal::Str(_) | Literal::Blob(_),
                _
            )
        );
    let inner = if !folds {
        expr
    } else if folded && !matches!(p, Expr::IsNull { expr, .. } if is_zero_literal(expr)) {
        // A fold that keeps deleted operands (see [`Expr::FalseAnd`]):
        // it stays the operand, so that their parse actions are repeated.
        let mut e = expr;
        loop {
            match e {
                Expr::Unary {
                    op: UnaryOp::Negate | UnaryOp::Identity,
                    expr: x,
                }
                | Expr::Paren(x) => e = *x,
                other => break other,
            }
        }
    } else {
        Expr::literal(Literal::Integer(0))
    };
    Expr::IsNull {
        expr: Box::new(inner),
        negated,
    }
}

fn is_zero_literal(e: &Expr) -> bool {
    *e == Expr::literal(Literal::Integer(0))
}

/// The value of an integer the parser folded (`x ISNULL` / `x NOTNULL` of a
/// literal, `0 AND x`): an `IsNull` node over the literal `0`.
pub(crate) fn is_folded_int(e: &Expr) -> Option<i64> {
    match e {
        // (Over a fold that keeps deleted operands, the folded int.)
        Expr::IsNull { expr, negated }
            if is_zero_literal(expr)
                || matches!(**expr, Expr::FalseAnd { .. } | Expr::IsNull { .. })
                    && is_folded_int(expr).is_some() =>
        {
            Some(i64::from(*negated))
        }
        Expr::FalseAnd { .. } => Some(0),
        _ => None,
    }
}

/// The marker that opens the type name of a [`hex_carrier`] cast.
const HEX_CARRIER: char = '\u{0}';

/// A hex literal too big for 64 bits, as the parse tree of a statement the
/// VM compiles keeps it: `codeInteger` raises its "hex literal too big"
/// only if the literal is coded (after every resolution error, and not at
/// all where it is folded away or never coded). A `CAST` whose type name —
/// which no SQL text can spell — holds the message, over the literal's byte
/// offset.
fn hex_carrier_expr(msg: &str, offset: usize) -> Expr {
    Expr::Cast {
        expr: Box::new(Expr::literal(Literal::Integer(offset as i64))),
        type_name: alloc::format!("{HEX_CARRIER}{msg}"),
    }
}

/// The `(message, byte offset)` of a [`hex_carrier_expr`] node.
pub(crate) fn hex_carrier(e: &Expr) -> Option<(&str, usize)> {
    match e {
        Expr::Cast { expr, type_name } => {
            let msg = type_name.strip_prefix(HEX_CARRIER)?;
            match **expr {
                Expr::Literal(Literal::Integer(o), _) => Some((msg, usize::try_from(o).ok()?)),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Whether the VM codes the expressions of `stmt` as SQLite does, so that a
/// "hex literal too big" can wait for the literal to be coded (see
/// [`hex_carrier`]).
fn codes_hex_literals(stmt: &Statement) -> bool {
    match stmt {
        Statement::Explain { stmt, .. } => codes_hex_literals(stmt),
        Statement::Select(_)
        | Statement::Insert(_)
        | Statement::Update(_)
        | Statement::Delete(_)
        | Statement::Attach { .. }
        | Statement::DetachExpr(_)
        | Statement::Vacuum { .. }
        | Statement::CreateIndex(_) => true,
        // Never coded by CREATE (the VM raises the error after the
        // statement's own checks unless under EXPLAIN, as the stored text
        // would not parse back).
        Statement::CreateView(_) | Statement::CreateTrigger(_) => true,
        _ => false,
    }
}

/// The columns, table constraints and PRIMARY KEY / UNIQUE term collations
/// of a CREATE TABLE parsed before an error (see `Parser::ct_partial`).
type CtPartial = (
    Vec<ColumnDef>,
    Vec<TableConstraint>,
    Vec<Vec<Option<String>>>,
);

/// An operator waiting for its right-hand operand in the iterative Pratt loop
/// of [`Parser::expr_bp`].
enum Pending {
    /// A prefix operator.
    Unary(UnaryOp),
    /// `left OP …`, with the left operand's height.
    Binary(Expr, u32, BinaryOp, Span),
    /// `left MATCH|REGEXP …` (function sugar), optionally negated.
    FuncOp(Expr, u32, String, bool, Span),
    /// `left GLOB …`, with the operator as written (it names the call of
    /// `GLOB … ESCAPE`).
    Glob(Expr, u32, String, Span),
    /// `left NOT GLOB …`, likewise.
    NotGlob(Expr, u32, String, Span),
    /// An open parenthesis; the row-value items before the current one and
    /// their maximum height.
    Paren(Vec<Expr>, u32),
}

/// One suspended level of [`Parser::expr_bp`]: what to build once the operand
/// is complete, the binding power to resume with, and the emulated parser-
/// stack depth the level occupies.
struct Frame {
    pending: Pending,
    min_bp: u8,
    cost: usize,
}

impl Parser {
    fn new(mut tokens: Vec<Spanned>, source: &str) -> Parser {
        contextual_keywords(&mut tokens);
        Parser {
            tokens,
            source: String::from(source),
            raw: None,
            pos: 0,
            depth: alloc::rc::Rc::new(core::cell::Cell::new(STMT_BASE_DEPTH)),
            limits: ParseLimits::default(),
            last_h: 0,
            deep: None,
            max_param: 0,
            param_names: Vec::new(),
            in_trigger_body: false,
            pk_autoinc: false,
            defer_tail: false,
            pk_list_err: None,
            pk_expr_terms: None,
            key_colls: Vec::new(),
            has_with: false,
            soft_reduce: None,
            ct_action_err: None,
            col_partial: None,
            ct_partial: None,
            ct_col_ends: Vec::new(),
            ct_tcons_ends: Vec::new(),
            trigger_body_err: None,
            trigger_body_err_temp: None,
            trigger_body_rec: None,
            register_ref: None,
            nested: false,
            rename: None,
            hex_err: None,
            hex_neg_lit: None,
            hex_carry: false,
            schema_text: false,
        }
    }

    /// `sqlite3RenameTokenMap`: in rename mode, remember that the name `s`
    /// was created from token `idx`. A newer mapping of the same address
    /// replaces an older one (the older string was freed). Empty names have
    /// no address of their own and are not mapped.
    /// Drop the rename-map entries of the names in `e` (not inside its
    /// subqueries).
    fn rename_unmap(&mut self, e: &Expr) {
        let Some(list) = &mut self.rename else {
            return;
        };
        let mut keys = Vec::new();
        crate::sql::ast::walk_shallow(e, &mut |x| {
            if let Expr::Column {
                schema,
                table,
                column,
                ..
            } = x
            {
                keys.push(column.as_ptr() as usize);
                keys.extend(table.iter().map(|t| t.as_ptr() as usize));
                keys.extend(schema.iter().map(|t| t.as_ptr() as usize));
            }
        });
        list.retain(|r| !keys.contains(&r.key));
    }

    fn rename_map(&mut self, s: &str, idx: usize) {
        if let Some(list) = &mut self.rename
            && !s.is_empty()
            && let Some(t) = self.tokens.get(idx)
        {
            let key = s.as_ptr() as usize;
            let tok = RenameToken {
                key,
                start: t.start as u32,
                end: t.end as u32,
            };
            match list.iter_mut().find(|r| r.key == key) {
                Some(r) => *r = tok,
                None => list.push(tok),
            }
        }
    }

    /// Resolve a recorded `#N` register-reference error against the outcome of
    /// the statement parse, matching sqlite's observable behavior.
    /// `sqlite3RunParser` stops at the token that triggered the erroring
    /// `expr ::= VARIABLE` reduction, so:
    ///
    /// - a syntax error raised while processing that same trigger token
    ///   replaces the register error (`SELECT (#1;` → `near ";"`), while an
    ///   error graphite finds at a *later* token was never reached by sqlite —
    ///   the register error stands, with its byte offset (the statement never
    ///   completed, so the offset survives to drive the CLI caret);
    /// - a statement that parses to completion did so (in sqlite) only when
    ///   the trigger token was the statement's own terminator; that path
    ///   finalizes a prepared statement whose error transfer drops the byte
    ///   offset (`sqlite3VdbeTransferError`), so there is no caret. A trigger
    ///   token interior to the statement keeps the offset.
    fn apply_register_ref(&self, result: Result<Statement>) -> Result<Statement> {
        let Some(reg) = &self.register_ref else {
            return result;
        };
        match result {
            Err(e) => {
                let at_trigger = match (&e, self.tokens.get(reg.trigger_idx)) {
                    // An offset-carrying error at exactly the trigger token.
                    (Error::ParseAt(_, off), Some(s)) => *off == s.start,
                    // The trigger was the end of input; any later error is at
                    // the same place (`SELECT (#1` → `incomplete input`).
                    (_, None) => true,
                    _ => false,
                };
                if at_trigger { Err(e) } else { Err(reg.error()) }
            }
            // On completion `self.pos` sits at the statement's terminating `;`
            // (or at the end of input).
            Ok(_) if reg.trigger_idx >= self.pos && !self.limits.schema_read => {
                Err(if reg.semantic {
                    Error::Error(reg.msg.clone())
                } else {
                    Error::Parse(reg.msg.clone())
                })
            }
            Ok(_) => Err(reg.error()),
        }
    }

    /// Record an error raised by a parse.y reduce action (first-wins): the
    /// reduction runs when the token at `trigger_idx` is processed, so a
    /// syntax error at that token replaces it, while anything later is
    /// never reached (see [`Parser::apply_register_ref`]).
    ///
    /// The reductions one token triggers run innermost first and each
    /// `sqlite3ErrorMsg` replaces the message before the parser stops, so
    /// a later error recorded for the same token wins.
    fn defer_reduce_error(&mut self, msg: String, offset: Option<usize>, trigger_idx: usize) {
        if self
            .register_ref
            .as_ref()
            .is_none_or(|r| r.trigger_idx == trigger_idx && !r.null_expr)
        {
            self.register_ref = Some(RegisterRef {
                msg,
                offset,
                trigger_idx,
                null_expr: false,
                semantic: false,
            });
        }
    }

    /// [`defer_reduce_error`](Self::defer_reduce_error) for a check that
    /// does not look at the expression the `#N` action left null (the
    /// select's `parserDoubleLinkSelect`, `sqlite3CreateView`,
    /// `sqlite3BeginTrigger`, …): it runs, and replaces the message, even
    /// then.
    fn defer_reduce_error_always(
        &mut self,
        msg: String,
        offset: Option<usize>,
        trigger_idx: usize,
    ) {
        self.unnull_at(trigger_idx);
        self.defer_reduce_error(msg, offset, trigger_idx);
    }

    /// The `#N` action at `trigger_idx` left no expression, but a check of
    /// the reductions that token triggers does not depend on one: clear
    /// [`RegisterRef::null_expr`] so its error replaces the `#N` one.
    fn unnull_at(&mut self, trigger_idx: usize) {
        if let Some(r) = &mut self.register_ref
            && r.trigger_idx == trigger_idx
        {
            r.null_expr = false;
        }
    }

    /// An expression ending at the current token was built over the null
    /// `#N` placeholder (an operator wraps it): the enclosing reductions see
    /// an expression after all.
    fn unnull_wrapped(&mut self, e: &Expr) {
        if !matches!(e, Expr::Literal(Literal::Null, _)) {
            self.unnull_at(self.pos);
        }
    }

    /// [`defer_reduce_error`](Self::defer_reduce_error) for a check whose
    /// error is an [`Error::Error`] (no caret).
    fn defer_semantic_error(&mut self, msg: String, trigger_idx: usize) {
        self.defer_reduce_error(msg, None, trigger_idx);
        if let Some(r) = &mut self.register_ref
            && r.trigger_idx == trigger_idx
            && !r.null_expr
        {
            r.semantic = true;
        }
    }

    /// Push `cost` entries onto the emulated parser stack for the duration of
    /// a nested construct, failing with SQLite's `Recursion limit` once the
    /// stack would exceed [`ParseLimits::parser_depth`]. The returned guard
    /// restores the previous depth when dropped, so every exit path (including
    /// `?`) is balanced.
    fn enter(&self, cost: usize) -> Result<DepthGuard> {
        let d0 = self.depth.get();
        self.at_depth(d0, cost)
    }

    /// Set the emulated parser-stack depth to `d0 + extra` — a clause of a
    /// query whose expressions sit `extra` entries above the query's start
    /// depth `d0` — until the returned guard drops.
    fn at_depth(&self, d0: usize, extra: usize) -> Result<DepthGuard> {
        let prev = self.depth.get();
        self.set_depth(d0 + extra)?;
        Ok(DepthGuard {
            depth: alloc::rc::Rc::clone(&self.depth),
            prev,
        })
    }

    /// Set the emulated parser-stack depth, checking the limit.
    fn set_depth(&self, d: usize) -> Result<()> {
        if d > DEEP_PARSER_DEPTH
            && let Some(deep) = &self.deep
        {
            deep.set(true);
        }
        if d > self.limits.parser_depth.max(0) as usize {
            return Err(Error::Parse("Recursion limit".into()));
        }
        self.depth.set(d);
        Ok(())
    }

    /// Record `h` as the height of the expression just built (see
    /// [`Parser::last_h`]), failing with SQLite's `Expression tree is too large`
    /// once it exceeds [`ParseLimits::expr_depth`].
    fn set_h(&mut self, h: u32) -> Result<()> {
        let max = self.limits.expr_depth;
        if max > 0 && h > max as u32 {
            return Err(Error::Parse(format!(
                "Expression tree is too large (maximum depth {max})"
            )));
        }
        self.last_h = h;
        if h > DEEP_HEIGHT
            && let Some(d) = &self.deep
        {
            d.set(true);
        }
        Ok(())
    }

    fn at_end(&self) -> bool {
        self.pos >= self.tokens.len()
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos).map(|s| &s.token)
    }

    fn advance(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).map(|s| s.token.clone());
        if t.is_some() {
            self.pos += 1;
        }
        t
    }

    /// Whether the statement at `pos` (past an `EXPLAIN [QUERY PLAN]`) is a
    /// query, a DML statement, `ATTACH`, `DETACH` or `VACUUM`: see
    /// [`codes_hex_literals`].
    fn at_coded_statement(&self) -> bool {
        let word = |i: usize| match self.tokens.get(i).map(|s| &s.token) {
            Some(Token::Word(w)) => Some(w.to_ascii_lowercase()),
            _ => None,
        };
        let mut i = self.pos;
        if word(i).as_deref() == Some("explain") {
            i += 1;
            if word(i).as_deref() == Some("query") && word(i + 1).as_deref() == Some("plan") {
                i += 2;
            }
        }
        if word(i).as_deref() == Some("create") {
            i += 1;
            if matches!(word(i).as_deref(), Some("unique" | "temp" | "temporary")) {
                i += 1;
            }
            return matches!(word(i).as_deref(), Some("index" | "view" | "trigger"));
        }
        matches!(
            word(i).as_deref(),
            Some(
                "select"
                    | "values"
                    | "with"
                    | "insert"
                    | "replace"
                    | "update"
                    | "delete"
                    | "attach"
                    | "detach"
                    | "vacuum"
            )
        ) || matches!(self.tokens.get(i).map(|s| &s.token), Some(Token::LParen))
    }

    /// `codeInteger`'s "hex literal too big: [-]0x…" for the hex literal at
    /// token index `lit` (its offset is the literal's, like SQLite's `%#T`).
    fn hex_too_big(&self, neg: bool, lit: usize) -> Error {
        let s = &self.tokens[lit];
        let text = match &s.token {
            Token::HexTooBig(t) => t.clone(),
            _ => self.source[s.start..s.end].replace('_', ""),
        };
        let sign = if neg { "-" } else { "" };
        Error::ParseAt(alloc::format!("hex literal too big: {sign}{text}"), s.start)
    }

    /// At a prefix `-`: the token index of a hex literal it negates directly
    /// when that literal cannot be negated — one over 64 bits, or
    /// `0x8000000000000000` (`codeInteger` with `negFlag` and
    /// `value==SMALLEST_INT64`). Parentheses build no node in SQLite's tree,
    /// and a unary `-`/`+` over a `TK_UPLUS` node takes that node over
    /// (parse.y), so `-(+(0x8000000000000000))` negates the literal itself.
    /// The tokenizer yields `Integer(i64::MIN)` only for such a hex literal
    /// (decimal `2^63` is `Int2Pow63`).
    fn negated_hex_overflow(&self) -> Option<usize> {
        let tok = |i: usize| self.tokens.get(i).map(|s| &s.token);
        let mut i = self.pos + 1;
        let mut depth = 0;
        loop {
            match tok(i) {
                Some(Token::LParen) => depth += 1,
                Some(Token::Plus) => {}
                _ => break,
            }
            i += 1;
        }
        let lit = i;
        if !matches!(
            tok(lit),
            Some(Token::HexTooBig(_) | Token::Integer(i64::MIN))
        ) {
            return None;
        }
        (1..=depth)
            .all(|k| matches!(tok(lit + k), Some(Token::RParen)))
            .then_some(lit)
    }

    /// Byte span of the next token (`pos`), or none at the end.
    fn next_span(&self) -> Span {
        match self.tokens.get(self.pos) {
            Some(s) => Span::new(s.start as u32, s.end as u32),
            None => Span::none(),
        }
    }

    /// The span an ORDER BY / GROUP BY term reports an error at: its first
    /// token past any leading signs and parentheses, which build no node
    /// with an offset (`sqlite3RecordErrorOffsetOfExpr` descends to the
    /// operand).
    fn term_span(&self) -> Span {
        let mut i = self.pos;
        while matches!(
            self.tokens.get(i).map(|s| &s.token),
            Some(Token::Minus | Token::Plus | Token::LParen)
        ) {
            i += 1;
        }
        match self.tokens.get(i) {
            Some(s) => Span::new(s.start as u32, s.end as u32),
            None => self.next_span(),
        }
    }

    /// Byte span of the most recently consumed token (`pos-1`), for attaching a
    /// source position to a parsed [`Expr::Column`] (used by `RENAME COLUMN`).
    /// [`Parser::prev_span`] of a literal token, with its token form (see
    /// [`Span::form`]) when `keep(text)` says its text matters.
    fn literal_span(&self, keep: impl Fn(&str) -> bool) -> Span {
        let span = self.prev_span();
        let Some((start, end)) = span.0 else {
            return span;
        };
        let Some(text) = self.source.get(start as usize..end as usize) else {
            return span;
        };
        if !keep(text) {
            return span;
        }
        // FNV-1a; never 0 (0 is "no form").
        let mut h: u32 = 0x811c_9dc5;
        for b in text.bytes() {
            h = (h ^ u32::from(b)).wrapping_mul(0x0100_0193);
        }
        span.with_form(h | 1)
    }

    fn prev_span(&self) -> Span {
        match self.pos.checked_sub(1).and_then(|i| self.tokens.get(i)) {
            Some(s) => Span::new(s.start as u32, s.end as u32),
            None => Span::none(),
        }
    }

    fn check(&self, t: &Token) -> bool {
        self.peek() == Some(t)
    }

    /// Whether the most-recently-consumed token (at `pos - 1`) was written as a
    /// double-quoted identifier (`"x"`), as opposed to a bare word, a
    /// `[bracketed]`, or a `` `backtick` `` one. SQLite's "did you mean a string
    /// literal in single-quotes?" hint for an unresolved column fires only for
    /// the double-quote form (the one ambiguous with a string literal).
    fn prev_is_double_quoted(&self) -> bool {
        self.pos
            .checked_sub(1)
            .and_then(|i| self.tokens.get(i))
            .is_some_and(|s| self.source.as_bytes().get(s.start) == Some(&b'"'))
    }

    fn eat(&mut self, t: &Token) -> bool {
        if self.check(t) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect(&mut self, t: &Token) -> Result<()> {
        if self.eat(t) {
            Ok(())
        } else {
            Err(self.err(&format!("expected {t:?}")))
        }
    }

    /// SQLite renders a syntax error as `near "TOKEN": syntax error`, where
    /// `TOKEN` is the verbatim source text of the offending token. Past the last
    /// token it instead says `incomplete input` (the SQL is a valid prefix that
    /// ended prematurely). `idx` is the token index to point at: a failed
    /// `expect`/`peek` points at `self.pos`; a site that already `advance()`d
    /// past the bad token points at `self.pos - 1`.
    fn syntax_error(&self, idx: usize) -> Error {
        cov!();
        match self.tokens.get(idx) {
            // Carry the offending token's byte offset (like `sqlite3_error_offset`) so
            // the CLI can place the `^--- error here` caret exactly, even when the
            // token text repeats (`===`).
            Some(s) => Error::ParseAt(
                format!("near \"{}\": syntax error", &self.source[s.start..s.end]),
                s.start,
            ),
            None => Error::Parse("incomplete input".into()),
        }
    }

    /// A syntax error at the current token. The `_msg` describes the parser's
    /// internal expectation but is not surfaced — SQLite does not expose it, so
    /// for parity every such site renders as `near "TOKEN": syntax error`.
    fn err(&self, _msg: &str) -> Error {
        self.syntax_error(self.pos)
    }

    /// Parse the value of an *unparenthesized* column `DEFAULT`.
    ///
    /// SQLite restricts this to a single literal term — an optionally-signed
    /// number, a string, a blob, `NULL`, `TRUE`/`FALSE`, a
    /// `CURRENT_{DATE,TIME,TIMESTAMP}` keyword, or a bare identifier — and **not** a
    /// general expression. So `DEFAULT 1+1` and `DEFAULT abs(1)` are syntax errors
    /// (parentheses are required for anything compound), and a trailing
    /// `NOT NULL` / `COLLATE …` / `UNIQUE` / … is the *next column constraint*, never
    /// part of the default. graphite previously parsed a full `expr()` here, which
    /// greedily swallowed those constraints as postfix operators
    /// (`DEFAULT 'x' NOT NULL` became `DEFAULT ('x' IS NOT NULL)` with the `NOT NULL`
    /// constraint lost) and wrongly accepted an unparenthesized compound expression.
    fn default_literal(&mut self) -> Result<Expr> {
        // Optional leading sign (SQLite's grammar: `DEFAULT [PLUS|MINUS] term`).
        let sign = if self.eat(&Token::Minus) {
            Some(UnaryOp::Negate)
        } else if self.eat(&Token::Plus) {
            Some(UnaryOp::Identity)
        } else {
            None
        };
        // `-9223372036854775808` folds to `i64::MIN`, matching `prefix`.
        if matches!(sign, Some(UnaryOp::Negate)) && matches!(self.peek(), Some(Token::Int2Pow63)) {
            self.pos += 1;
            return Ok(Expr::literal(Literal::Integer(i64::MIN)));
        }
        let bad = self.pos;
        // After a sign only a `term` (a literal, NULL or a CURRENT_* keyword)
        // may follow; unsigned, an `id` (no reserved word, no JOIN_KW).
        match self.peek() {
            Some(Token::Word(w)) => {
                let lw = w.to_ascii_lowercase();
                let term_kw = matches!(
                    lw.as_str(),
                    "null" | "current_date" | "current_time" | "current_timestamp"
                );
                if (sign.is_some() && !term_kw)
                    || (lw != "null" && (is_reserved_name(&lw) || is_join_kw(&lw)))
                {
                    return Err(self.syntax_error(bad));
                }
            }
            Some(Token::Ident(_)) if sign.is_some() => return Err(self.syntax_error(bad)),
            _ => {}
        }
        let term = match self.advance() {
            Some(Token::Integer(i)) => Expr::literal(Literal::Integer(i)),
            Some(Token::Int2Pow63) => Expr::literal(Literal::Real(9223372036854775808.0)),
            // A DEFAULT is not coded at CREATE: SQLite reports "hex literal
            // too big" when an INSERT codes it (the VM re-reads the verbatim
            // text). The placeholder is never coded.
            Some(Token::HexTooBig(_)) => Expr::literal(Literal::Integer(0)),
            Some(Token::Float(f)) => Expr::literal(Literal::Real(f)),
            Some(Token::Str(s)) => Expr::literal(Literal::Str(s)),
            Some(Token::RawStr(b)) => raw_text_literal(b),
            Some(Token::Blob(b)) => Expr::literal(Literal::Blob(b)),
            Some(Token::Word(w)) => match w.to_ascii_lowercase().as_str() {
                "null" => Expr::literal(Literal::Null),
                "true" => Expr::literal(Literal::Boolean(true)),
                "false" => Expr::literal(Literal::Boolean(false)),
                "current_date" | "current_time" | "current_timestamp" => {
                    now_datetime_fn(&w, self.prev_span())
                }
                // An UNPARENTHESIZED bare word (`DEFAULT abc`) is a valid default
                // in SQLite — the identifier is taken as a STRING literal (its
                // text), e.g. `DEFAULT abc` stores `'abc'`. (A parenthesized
                // `DEFAULT (abc)` is a real expression and, being a column
                // reference, is rejected as non-constant — that path uses `expr()`,
                // not this one.) The verbatim source text is captured separately
                // for the schema reprint.
                _ => Expr::literal(Literal::Str(w)),
            },
            // A quoted identifier (`DEFAULT "x"`, `DEFAULT [x]`) is a string
            // too: SQLite's grammar (`DEFAULT scantok id`) makes any `id` a
            // TK_STRING, independent of the double-quoted-string setting.
            Some(Token::Ident(name)) => Expr::literal(Literal::Str(name)),
            _ => return Err(self.syntax_error(bad)),
        };
        Ok(match sign {
            Some(op) => Expr::Unary {
                op,
                expr: Box::new(term),
            },
            None => term,
        })
    }

    /// Is the current token the keyword `kw` (case-insensitive bare word)?
    fn check_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Word(w)) if w.eq_ignore_ascii_case(kw))
    }

    /// Consume the keyword `kw` if present.
    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.check_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err(&format!("expected keyword {kw}")))
        }
    }

    /// Parse a name — parse.y's `nm` (`idj | STRING`): a bare word that is
    /// not a reserved keyword (the `JOIN_KW` words `LEFT`, `NATURAL`, … are
    /// names here), a quoted identifier, or a string literal.
    fn ident(&mut self) -> Result<String> {
        self.name_token(true, true)
    }

    /// parse.y's `ids` (`ID | STRING`): like [`ident`](Self::ident) but a
    /// `JOIN_KW` word is not a name (an implicit alias, a `COLLATE` name, a
    /// type name).
    fn ids(&mut self) -> Result<String> {
        self.name_token(true, false)
    }

    /// One name token; `allow_str` admits a string literal, `allow_join_kw`
    /// the `JOIN_KW` words.
    fn name_token(&mut self, allow_str: bool, allow_join_kw: bool) -> Result<String> {
        match self.advance() {
            Some(Token::Word(w)) => {
                // A bare word that is one of SQLite's reserved keywords cannot be
                // used as a name (`CREATE TABLE t(select)` → `near "select":
                // syntax error`); a quoted identifier (`"select"`) still can.
                let lw = w.to_ascii_lowercase();
                // WINDOW / OVER / FILTER still words here are the keywords
                // (see `contextual_keywords`), never names.
                if is_reserved_name(&lw)
                    || (!allow_join_kw && (is_join_kw(&lw) || lw == "indexed"))
                    || matches!(lw.as_str(), "window" | "over" | "filter")
                {
                    return Err(self.syntax_error(self.pos - 1));
                }
                self.rename_map(&w, self.pos - 1);
                Ok(w)
            }
            Some(Token::Ident(i)) => {
                self.rename_map(&i, self.pos - 1);
                Ok(i)
            }
            Some(Token::Str(i)) if allow_str => {
                self.rename_map(&i, self.pos - 1);
                Ok(i)
            }
            Some(Token::RawStr(b)) if allow_str => Ok(String::from_utf8_lossy(&b).into_owned()),
            None => Err(Error::Parse("incomplete input".into())),
            _ => Err(self.syntax_error(self.pos - 1)),
        }
    }

    /// Whether the next token is an `ids` (`ID | STRING`).
    fn at_ids(&self) -> bool {
        match self.peek() {
            Some(Token::Word(w)) => {
                let lw = w.to_ascii_lowercase();
                !is_reserved_name(&lw)
                    && !is_join_kw(&lw)
                    && !matches!(lw.as_str(), "indexed" | "window" | "over" | "filter")
            }
            Some(Token::Ident(_) | Token::Str(_) | Token::RawStr(_)) => true,
            _ => false,
        }
    }

    /// Whether the next token is a `number` (`INTEGER | FLOAT`): a numeric
    /// literal written without `_` digit separators (that is a `QNUMBER`).
    fn at_number(&self) -> bool {
        match self.tokens.get(self.pos) {
            Some(s) => {
                matches!(
                    s.token,
                    Token::Integer(_) | Token::Float(_) | Token::Int2Pow63 | Token::HexTooBig(_)
                ) && !self.source[s.start..s.end].contains('_')
            }
            None => false,
        }
    }

    /// The `LP signed [COMMA signed] RP` of a `typetoken`, after the `(`:
    /// `signed ::= [PLUS|MINUS] (INTEGER|FLOAT)`.
    fn type_size(&mut self) -> Result<()> {
        for k in 0..2 {
            if !self.eat(&Token::Plus) {
                let _ = self.eat(&Token::Minus);
            }
            if self.at_number() {
                self.pos += 1;
            } else {
                return Err(self.syntax_error(self.pos));
            }
            if k == 1 || !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)
    }

    /// If the current token is a *name* — a bare word, a quoted identifier, or a
    /// string literal (the `nm` of SQLite's grammar) — consume it and return its
    /// verbatim source text (including any quotes); otherwise leave the cursor
    /// put and return `None`. Used for table-option parsing, where an
    /// unrecognized name is reported as `unknown table option: NAME`.
    ///
    /// A *reserved* keyword (the non-fallback set) is **not** a name here: SQLite
    /// reports it as a `near "KW"` syntax error, not an unknown table option, so
    /// `CREATE TABLE t(a) AS SELECT …` errors at `AS` (the CTAS form is illegal
    /// once a column list is present). Such a word is left unconsumed for the
    /// caller's trailing-token check. A quoted identifier or string is always a
    /// name, even when it spells a keyword.
    fn option_name(&mut self) -> Option<String> {
        let (start, end) = match self.tokens.get(self.pos) {
            Some(s) if matches!(s.token, Token::Ident(_) | Token::Str(_)) => (s.start, s.end),
            Some(s) => match &s.token {
                // (A WINDOW / OVER / FILTER still a word here is the keyword:
                // see `contextual_keywords`.)
                Token::Word(w)
                    if !is_reserved_name(&w.to_ascii_lowercase())
                        && !["window", "over", "filter"]
                            .iter()
                            .any(|k| w.eq_ignore_ascii_case(k)) =>
                {
                    (s.start, s.end)
                }
                _ => return None,
            },
            None => return None,
        };
        self.pos += 1;
        Some(String::from(&self.source[start..end]))
    }

    // ---- statements ---------------------------------------------------------

    fn statement(&mut self) -> Result<Statement> {
        cov!();
        // Inside a CREATE TRIGGER body, only SELECT/VALUES/INSERT/REPLACE/UPDATE/
        // DELETE/WITH (and a parenthesised SELECT) are valid trigger steps; any
        // other leading keyword (PRAGMA, VACUUM, CREATE, EXPLAIN, …) is a
        // `near "KW": syntax error`. Record it (deferred, first-wins) rather than
        // throw — graphite otherwise parses these and would silently accept the
        // trigger — so a missing-table/system-table/timing error still outranks
        // it. The recursive EXPLAIN parse below re-enters with the flag still set,
        // but first-wins keeps this outer keyword.
        if self.in_trigger_body && !self.at_trigger_step_start() {
            let msg = self.near_msg(self.pos);
            self.record_trigger_body_err(msg);
        }
        if self.eat_kw("explain") {
            let query_plan = if self.eat_kw("query") {
                if !self.eat_kw("plan") {
                    return Err(self.err("expected PLAN after EXPLAIN QUERY"));
                }
                true
            } else {
                false
            };
            let stmt = self.statement()?;
            return Ok(Statement::Explain {
                query_plan,
                stmt: alloc::boxed::Box::new(stmt),
            });
        }
        // A leading `WITH …` clause may prefix a SELECT or an INSERT … SELECT.
        // For the SELECT case the CTEs are parsed inside `select()`; for
        // `WITH … INSERT … SELECT` they are attached to the inserted SELECT
        // (which is where the executor materializes them). `WITH`-prefixed
        // UPDATE/DELETE and INSERT … VALUES need executor-visible CTE scoping
        // that does not exist yet, so they are left to error (see ROADMAP).
        if self.check_kw("with") {
            return self.with_prefixed();
        }
        if self.check_kw("select") || self.check_kw("values") {
            return Ok(Statement::Select(self.select()?));
        }
        if self.check_kw("insert") || self.check_kw("replace") {
            return Ok(Statement::Insert(self.insert()?));
        }
        if self.check_kw("update") {
            return Ok(Statement::Update(self.update()?));
        }
        if self.check_kw("delete") {
            return Ok(Statement::Delete(self.delete()?));
        }
        if self.check_kw("create") {
            return self.create();
        }
        if self.check_kw("drop") {
            return Ok(Statement::Drop(self.drop_stmt()?));
        }
        if self.check_kw("alter") {
            return Ok(Statement::Alter(self.alter()?));
        }
        if self.eat_kw("begin") {
            let ty = if self.eat_kw("immediate") {
                crate::sql::ast::TransactionType::Immediate
            } else if self.eat_kw("exclusive") {
                crate::sql::ast::TransactionType::Exclusive
            } else {
                let _ = self.eat_kw("deferred");
                crate::sql::ast::TransactionType::Deferred
            };
            if self.eat_kw("transaction") {
                self.opt_transaction_name()?;
            }
            return Ok(Statement::Begin(ty));
        }
        if self.eat_kw("commit") || self.eat_kw("end") {
            if self.eat_kw("transaction") {
                self.opt_transaction_name()?;
            }
            return Ok(Statement::Commit);
        }
        if self.eat_kw("rollback") {
            if self.eat_kw("transaction") {
                self.opt_transaction_name()?;
            }
            if self.eat_kw("to") {
                let _ = self.eat_kw("savepoint");
                return Ok(Statement::RollbackTo(self.ident()?));
            }
            return Ok(Statement::Rollback);
        }
        if self.eat_kw("savepoint") {
            return Ok(Statement::Savepoint(self.ident()?));
        }
        if self.eat_kw("release") {
            let _ = self.eat_kw("savepoint");
            return Ok(Statement::Release(self.ident()?));
        }
        if self.eat_kw("pragma") {
            return Ok(Statement::Pragma(self.pragma()?));
        }
        if self.eat_kw("vacuum") {
            // `VACUUM [schema] [INTO <file>]`. The optional database name before
            // INTO is captured so the executor can validate it. INTO captures the
            // target-file expression.
            let schema =
                if !self.check(&Token::Semicolon) && !self.at_end() && !self.check_kw("into") {
                    Some(self.ident()?)
                } else {
                    None
                };
            let into = if self.eat_kw("into") {
                Some(Box::new(self.expr()?))
            } else {
                None
            };
            return Ok(Statement::Vacuum { schema, into });
        }
        if self.eat_kw("reindex") {
            // `REINDEX` / `REINDEX name` / `REINDEX schema.name` (a no-op here, but
            // the executor validates the name). For a `schema.name` target keep the
            // object name.
            let mut schema = None;
            let mut name = None;
            if !self.check(&Token::Semicolon) && !self.at_end() {
                let mut nm = self.ident()?;
                if self.eat(&Token::Dot) {
                    schema = Some(nm);
                    nm = self.ident()?;
                }
                name = Some(nm);
            }
            return Ok(Statement::Reindex { schema, name });
        }
        if self.eat_kw("analyze") {
            // `ANALYZE` / `ANALYZE name` / `ANALYZE schema.name`.
            let target = if self.check(&Token::Semicolon) || self.at_end() {
                None
            } else {
                let mut name = self.ident()?;
                if self.eat(&Token::Dot) {
                    name = self.ident()?; // schema-qualified: keep the object name
                }
                Some(name)
            };
            return Ok(Statement::Analyze(target));
        }
        if self.eat_kw("attach") {
            // `ATTACH [DATABASE] <expr> AS <name>`.
            let _ = self.eat_kw("database");
            let file = self.expr()?;
            self.expect_kw("as")?;
            // `AS expr [KEY expr]`: the schema name is any expression.
            let (name, name_expr) = match self.expr()? {
                Expr::Column {
                    schema: None,
                    table: None,
                    column,
                    ..
                } => (column, None),
                Expr::Literal(Literal::Str(s), _) => (s, None),
                e => (String::new(), Some(e)),
            };
            let key = if self.eat_kw("key") {
                Some(self.expr()?)
            } else {
                None
            };
            return Ok(Statement::Attach {
                file,
                name,
                name_expr,
                key,
            });
        }
        if self.eat_kw("detach") {
            // `DETACH [DATABASE] expr`.
            let _ = self.eat_kw("database");
            return Ok(match self.expr()? {
                Expr::Column {
                    schema: None,
                    table: None,
                    column,
                    ..
                } => Statement::Detach(column),
                Expr::Literal(Literal::Str(s), _) => Statement::Detach(s),
                e => Statement::DetachExpr(e),
            });
        }
        Err(self.err("unrecognized statement"))
    }

    /// Parse a statement that begins with a `WITH …` common-table-expression
    /// clause. The clause may prefix either a `SELECT` or an `INSERT … SELECT`.
    fn with_prefixed(&mut self) -> Result<Statement> {
        cov!();
        // Consume the CTE list once, then route by the keyword that follows it:
        // a `SELECT`/`VALUES` body, or an `INSERT … SELECT` the CTEs attach to.
        self.expect_kw("with")?;
        let ctes = self.parse_cte_list()?;
        // The statement body sits above `WITH wqlist` on the parser stack.
        let _guard = self.enter(2)?;
        // In a trigger body, `WITH` may only prefix a SELECT/VALUES; a
        // WITH-prefixed INSERT/REPLACE/UPDATE/DELETE is a `near "<kw>": syntax
        // error` echoing the DML keyword (not `WITH`). Recorded, first-wins.
        if self.in_trigger_body
            && (self.check_kw("insert")
                || self.check_kw("replace")
                || self.check_kw("update")
                || self.check_kw("delete"))
        {
            let msg = self.near_msg(self.pos);
            self.record_trigger_body_err(msg);
        }
        if self.check_kw("insert") || self.check_kw("replace") {
            // The CTEs ride on the statement and are visible to the source — the
            // inserted SELECT or a subquery inside a VALUES expression (SQLite
            // extends WITH to every DML form, not just INSERT … SELECT).
            let mut ins = self.insert()?;
            ins.ctes = ctes;
            return Ok(Statement::Insert(ins));
        }
        // `WITH … DELETE` / `WITH … UPDATE`: the CTEs ride on the statement and are
        // visible to its WHERE/SET subqueries (SQLite extends WITH to all DML).
        if self.check_kw("delete") {
            let mut del = self.delete()?;
            del.ctes = ctes;
            return Ok(Statement::Delete(del));
        }
        if self.check_kw("update") {
            let mut upd = self.update()?;
            upd.ctes = ctes;
            return Ok(Statement::Update(upd));
        }
        // Otherwise it must be a SELECT / VALUES query: parse the body and
        // attach the CTEs to the resulting (possibly compound) select.
        let mut sel = self.select_body()?;
        sel.ctes = ctes;
        Ok(Statement::Select(sel))
    }

    fn pragma(&mut self) -> Result<Pragma> {
        cov!();
        // `PRAGMA [schema.]name` — a `schema.` qualifier selects the database the
        // pragma applies to (the introspection pragmas honour it; the
        // connection-scoped setting pragmas accept but ignore it, as for
        // ANALYZE/REINDEX).
        let mut schema = None;
        let mut name = self.ident()?;
        if self.eat(&Token::Dot) {
            schema = Some(name);
            name = self.ident()?;
        }
        let value = if self.eat(&Token::Eq) {
            Some(self.pragma_value()?)
        } else if self.eat(&Token::LParen) {
            let v = self.pragma_value()?;
            self.expect(&Token::RParen)?;
            Some(v)
        } else {
            None
        };
        Ok(Pragma {
            schema,
            name,
            value,
        })
    }

    /// A PRAGMA argument: a single name / string / number, or a bare keyword like
    /// `ON`/`OFF`/`FULL`/`wal` that SQLite accepts as a literal here. SQLite's
    /// grammar (`nmnum`) admits only ONE such token — never a dotted or compound
    /// expression — so `PRAGMA table_info(main.t)` is rejected at the `.` with
    /// `near ".": syntax error`.
    fn pragma_value(&mut self) -> Result<Expr> {
        // `nmnum ::= plus_num | nm | ON | DELETE | DEFAULT`, or `minus_num`.
        let hex_err = self.hex_err.take();
        let number = self.at_number();
        let next_number = {
            self.pos += 1;
            let n = self.at_number();
            self.pos -= 1;
            n
        };
        let r = match self.peek() {
            Some(Token::Word(w)) => {
                let lw = w.to_ascii_lowercase();
                if is_reserved_name(&lw) && !matches!(lw.as_str(), "on" | "delete" | "default") {
                    return Err(self.syntax_error(self.pos));
                }
                let w = w.clone();
                self.pos += 1;
                Ok(Expr::Column {
                    schema: None,
                    table: None,
                    column: w,
                    quoted: false,
                    span: Span::none(),
                })
            }
            Some(Token::Ident(i)) => {
                let i = i.clone();
                self.pos += 1;
                Ok(Expr::Column {
                    schema: None,
                    table: None,
                    column: i,
                    quoted: self.prev_is_double_quoted(),
                    span: Span::none(),
                })
            }
            Some(Token::Str(v)) => {
                let v = v.clone();
                self.pos += 1;
                Ok(Expr::literal(Literal::Str(v)))
            }
            Some(Token::Minus)
                if matches!(
                    self.tokens.get(self.pos + 1).map(|s| &s.token),
                    Some(Token::Int2Pow63)
                ) =>
            {
                self.primary()
            }
            Some(Token::Minus) => {
                self.pos += 1;
                if !next_number {
                    return Err(self.syntax_error(self.pos));
                }
                let e = self.primary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Negate,
                    expr: Box::new(e),
                })
            }
            Some(Token::Plus) => {
                self.pos += 1;
                if !next_number {
                    return Err(self.syntax_error(self.pos));
                }
                self.primary()
            }
            _ if number => self.primary(),
            _ => Err(self.syntax_error(self.pos)),
        };
        // A PRAGMA value is a token, never coded: no "hex literal too big".
        self.hex_err = hex_err;
        r
    }

    /// Parse the body of a `WITH [RECURSIVE] cte, …` clause, assuming the `WITH`
    /// keyword has already been consumed. Returns the parsed CTE definitions.
    /// Shared by `SELECT` and the `WITH …`-prefixed DML statements.
    fn parse_cte_list(&mut self) -> Result<Vec<Cte>> {
        cov!();
        // `RECURSIVE` is accepted as a keyword but recursion is not yet run.
        let _ = self.eat_kw("recursive");
        let mut ctes = Vec::new();
        loop {
            let name = self.ident()?;
            // `withnm ::= nm`: `pParse->bHasWith`.
            self.has_with = true;
            let columns = if self.check(&Token::LParen) {
                self.paren_columns()?
            } else {
                Vec::new()
            };
            self.expect_kw("as")?;
            // An optional `MATERIALIZED` / `NOT MATERIALIZED` hint follows
            // `AS` (an optimizer directive). A lone `NOT` here must be part of
            // `NOT MATERIALIZED`. It does not change graphite's execution, but is
            // recorded so `EXPLAIN QUERY PLAN` can honor a `MATERIALIZED` hint.
            let materialized = if self.eat_kw("materialized") {
                Some(true)
            } else if self.eat_kw("not") {
                self.expect_kw("materialized")?;
                Some(false)
            } else {
                None
            };
            self.expect(&Token::LParen)?;
            // `WITH [wqlist COMMA] withnm eidlist_opt wqas LP select`.
            let guard = self.enter(if ctes.is_empty() { 5 } else { 7 })?;
            let select = self.select_boxed()?;
            drop(guard);
            self.expect(&Token::RParen)?;
            // `sqlite3WithAdd`, from the reduction the next token triggers.
            if ctes
                .iter()
                .any(|c: &Cte| c.name.eq_ignore_ascii_case(&name))
            {
                let msg = alloc::format!("duplicate WITH table name: {name}");
                self.defer_reduce_error(msg, None, self.pos);
            }
            ctes.push(Cte {
                name,
                columns,
                select,
                materialized,
            });
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(ctes)
    }

    /// [`Parser::select`], boxed straight away: a `Select` is large, and the
    /// callers that nest (subqueries) sit on the recursion path, so keeping it
    /// out of their frames keeps deep nesting cheap.
    #[inline(never)]
    fn select_boxed(&mut self) -> Result<Box<Select>> {
        if !self.check_kw("with") {
            return self.select_body_boxed();
        }
        self.select_with_boxed()
    }

    /// The `WITH wqlist selectnowith` form of [`Parser::select_boxed`].
    #[inline(never)]
    fn select_with_boxed(&mut self) -> Result<Box<Select>> {
        self.expect_kw("with")?;
        let ctes = self.parse_cte_list()?;
        // `WITH wqlist selectnowith`.
        let _guard = self.enter(2)?;
        let mut sel = self.select_body_boxed()?;
        sel.ctes = ctes;
        Ok(sel)
    }

    /// Parse a (possibly `WITH`-prefixed) query, leaving its SQLite
    /// `heightOfSelect` in [`Parser::last_h`].
    #[inline(never)]
    fn select(&mut self) -> Result<Select> {
        Ok(*self.select_boxed()?)
    }

    /// Parse a SELECT/VALUES query body — the query core(s), any compound
    /// continuations, and the trailing `ORDER BY`/`LIMIT`/`OFFSET` — without a
    /// leading `WITH` clause (the caller attaches CTEs to the returned select).
    fn select_body(&mut self) -> Result<Select> {
        Ok(*self.select_body_boxed()?)
    }

    /// [`Parser::select_body`], boxed. It sits on the recursion path of
    /// nested subqueries, so its frame is kept small: the compound arms and
    /// the trailing clauses are parsed by [`Parser::select_tail`].
    #[inline(never)]
    fn select_body_boxed(&mut self) -> Result<Box<Select>> {
        crate::util::stack::check()?;
        // First query core, then any compound continuations (left-associative).
        // Track whether the *last* core parsed is a `VALUES` clause: SQLite's
        // grammar attaches `ORDER BY`/`LIMIT` only to the `SELECT` form of a query
        // core, never the `VALUES` form, so a trailing `VALUES` core leaves no slot
        // for them (`VALUES (1),(2) ORDER BY 1` is `near "ORDER": syntax error`).
        let d0 = self.depth.get();
        let last_is_values = self.check_kw("values");
        let mut outer = self.select_core_boxed()?;
        self.select_tail(&mut outer, d0, last_is_values)?;
        Ok(outer)
    }

    /// The compound continuations and trailing `ORDER BY` / `LIMIT` of
    /// [`Parser::select_body_boxed`], after its first core.
    #[inline(never)]
    fn select_tail(&mut self, outer: &mut Select, d0: usize, last_is_values: bool) -> Result<()> {
        cov!();
        let mut last_is_values = last_is_values;
        // SQLite's `heightOfSelect`: the tallest expression of any arm.
        let mut h = self.last_h;
        let mut terms = 1usize;
        // `parserDoubleLinkSelect`'s "X clause should come after OP not
        // before", raised when the whole select reduces.
        let mut misplaced: Option<String> = None;
        loop {
            while let Some(op) = self.compound_op() {
                last_is_values = self.check_kw("values");
                // `selectnowith multiselect_op oneselect`.
                let g = self.at_depth(d0, 2)?;
                let right = *self.select_core_boxed()?;
                drop(g);
                h = h.max(self.last_h);
                terms += 1;
                outer.compound.push((op, right));
            }

            // A trailing `ORDER BY`/`LIMIT` after a `VALUES` core is a syntax error,
            // matching SQLite (and graphite's own `INSERT … VALUES … ORDER BY` path).
            if last_is_values && (self.check_kw("order") || self.check_kw("limit")) {
                return Err(self.err("ORDER BY / LIMIT not allowed after VALUES"));
            }

            // Trailing ORDER BY / LIMIT / OFFSET apply to the whole (compound) query.
            // On the parser stack these sit above `SELECT distinct selcollist from
            // where_opt groupby_opt having_opt` (+ `ORDER BY` / `orderby_opt LIMIT`).
            if self.eat_kw("order") {
                self.expect_kw("by")?;
                // "hex literal too big" is a coding error. The ORDER BY of a
                // query with no FROM clause is satisfied by the empty WHERE loop
                // (never coded), and a compound's terms must name a result
                // column (a term that does not is a resolve error, which comes
                // first): neither codes a literal of its own.
                let hex_err = self.hex_err.take();
                let codes_terms = outer.compound.is_empty() && outer.from.is_some();
                let g = self.at_depth(d0, 9)?;
                outer.order_by_spans.push(self.term_span());
                outer.order_by.push(self.order_term()?);
                h = h.max(self.last_h);
                drop(g);
                while self.eat(&Token::Comma) {
                    let _g = self.at_depth(d0, 11)?;
                    outer.order_by_spans.push(self.term_span());
                    outer.order_by.push(self.order_term()?);
                    h = h.max(self.last_h);
                }
                if !codes_terms || self.hex_err.is_none() {
                    self.hex_err = hex_err;
                }
            }
            if self.eat_kw("limit") {
                let g = self.at_depth(d0, 9)?;
                outer.limit = Some(self.expr()?);
                h = h.max(self.last_h);
                drop(g);
                let _g = self.at_depth(d0, 11)?;
                if self.eat_kw("offset") {
                    outer.offset = Some(self.expr()?);
                    h = h.max(self.last_h);
                } else if self.eat(&Token::Comma) {
                    // `LIMIT offset, count` form.
                    outer.offset = outer.limit.take();
                    outer.limit_comma = true;
                    outer.limit = Some(self.expr()?);
                    h = h.max(self.last_h);
                }
            }

            // An `ORDER BY` / `LIMIT` binds to the *whole* compound, never an inner
            // arm. If one trails this arm and a compound operator still follows
            // (`SELECT … ORDER BY … UNION SELECT …`), SQLite names the misplaced
            // clause — `ORDER BY` taking precedence over `LIMIT` — and the operator it
            // should have come after. graphite otherwise left the operator unconsumed
            // and reported a bare `near "UNION": syntax error`.
            if (!outer.order_by.is_empty() || outer.limit.is_some())
                && let Some(op) = self.compound_op()
            {
                let clause = if outer.order_by.is_empty() {
                    "LIMIT"
                } else {
                    "ORDER BY"
                };
                let op_name = match op {
                    CompoundOp::Union => "UNION",
                    CompoundOp::UnionAll => "UNION ALL",
                    CompoundOp::Intersect => "INTERSECT",
                    CompoundOp::Except => "EXCEPT",
                };
                // The rightmost misplaced clause is the one reported; parsing
                // goes on to the end of the select.
                misplaced = Some(alloc::format!(
                    "{clause} clause should come after {op_name} not before"
                ));
                outer.order_by.clear();
                outer.order_by_spans.clear();
                outer.limit = None;
                outer.offset = None;
                outer.limit_comma = false;
                last_is_values = self.check_kw("values");
                let g = self.at_depth(d0, 2)?;
                let right = *self.select_core_boxed()?;
                drop(g);
                h = h.max(self.last_h);
                terms += 1;
                outer.compound.push((op, right));
                continue;
            }
            break;
        }
        if let Some(msg) = misplaced {
            self.defer_reduce_error_always(msg, None, self.pos);
        }
        // `SQLITE_LIMIT_COMPOUND_SELECT`, which SQLite does not apply to a
        // compound ending in a (multi-row) `VALUES` clause.
        let max_terms = self.limits.compound_select;
        if max_terms > 0 && terms > max_terms as usize && !last_is_values {
            return Err(Error::Parse("too many terms in compound SELECT".into()));
        }
        self.last_h = h;
        Ok(())
    }

    /// Record a deferred `CREATE TRIGGER` body grammar violation, first-wins.
    /// SQLite parses a trigger's body steps only after resolving its target, so a
    /// missing-table / system-table / timing-mismatch error must outrank any body
    /// syntax error; recording the violation here (instead of throwing it at parse
    /// time) lets [`exec`](crate::connection) surface it at the right precedence. The
    /// first violation in body source order wins. Outside a body this is a no-op.
    fn record_trigger_body_err(&mut self, msg: String) {
        self.record_trigger_body_err_at(msg, self.pos, true);
    }

    /// [`record_trigger_body_err`](Self::record_trigger_body_err) for an
    /// error at (`syntax`: a syntax error at) or raised by the reduction
    /// the token at index `at` triggers.
    fn record_trigger_body_err_at(&mut self, msg: String, at: usize, syntax: bool) {
        if self.in_trigger_body {
            let off = self.tokens.get(at).map_or(self.source.len(), |t| t.start);
            // A syntax error at the token whose reduction raised an error
            // replaces it.
            if syntax
                && self
                    .trigger_body_rec
                    .as_ref()
                    .is_none_or(|r| r.2.is_none() && r.1 == off)
            {
                self.trigger_body_rec = Some((msg.clone(), off, Some(off)));
            }
            if self.trigger_body_err_temp.is_none() {
                self.trigger_body_err_temp = Some(msg.clone());
            }
            if self.trigger_body_err.is_none() {
                self.trigger_body_err = Some(msg);
            }
        }
    }

    /// The `near "TOKEN": syntax error` message for the token at `idx`, echoing
    /// the source text verbatim (or `incomplete input` past the end).
    fn near_msg(&self, idx: usize) -> String {
        match self.syntax_error(idx) {
            Error::Parse(m) | Error::ParseAt(m, _) => m,
            _ => String::new(),
        }
    }

    /// True when the cursor is at a token that can begin a trigger step: a
    /// `SELECT`/`VALUES`/`INSERT`/`REPLACE`/`UPDATE`/`DELETE`/`WITH` statement, or
    /// a parenthesised `SELECT`. Any other leading token in a body is rejected.
    fn at_trigger_step_start(&self) -> bool {
        self.check(&Token::LParen)
            || self.check_kw("with")
            || self.check_kw("select")
            || self.check_kw("values")
            || self.check_kw("insert")
            || self.check_kw("replace")
            || self.check_kw("update")
            || self.check_kw("delete")
    }

    /// The `UPDATE`/`DELETE … ORDER BY … LIMIT` row-limit extension exists only
    /// in builds with `SQLITE_ENABLE_UPDATE_DELETE_LIMIT`; stock sqlite3 (the
    /// oracle) is built without it, so a leading `ORDER BY`/`LIMIT` after the
    /// statement is a `near "ORDER"`/`near "LIMIT": syntax error` (keyword echoed
    /// verbatim, offset at that token). Inside a `CREATE TRIGGER` body the error
    /// is recorded — not thrown — so target-resolution errors still win (the
    /// body is then parsed on as before).
    fn note_trigger_body_row_limit(&mut self) -> Result<()> {
        if self.check_kw("order") || self.check_kw("limit") {
            if !self.in_trigger_body {
                return Err(self.syntax_error(self.pos));
            }
            let msg = self.near_msg(self.pos);
            self.record_trigger_body_err(msg);
        }
        Ok(())
    }

    /// A non-TEMP trigger body's `INSERT`/`UPDATE`/`DELETE` may not
    /// schema-qualify its target (the body runs in the trigger's own database).
    /// SQLite (`triggerStepAllocate`) rejects it with a fixed message when the
    /// whole step has been parsed — so a syntax error inside the step (`near
    /// "ORDER"`) outranks it; callers invoke this at the end of the step. A TEMP
    /// trigger may qualify its targets, so this is recorded only in the non-temp
    /// slot. A qualified table in a *subquery* inside the body stays legal.
    /// parse.y's `tridxby`: an index hint on a trigger step's UPDATE /
    /// DELETE target is an error raised by its reduction (the compiler
    /// reports it from the step; noted here for a step that then fails).
    fn note_trigger_body_index_hint(&mut self, hint: &Option<IndexHint>) {
        if let Some(h) = hint
            && self.in_trigger_body
            && self.trigger_body_rec.is_none()
        {
            let what = match h {
                IndexHint::NotIndexed => "NOT INDEXED",
                IndexHint::IndexedBy(_) => "INDEXED BY",
            };
            let msg = alloc::format!(
                "the {what} clause is not allowed on UPDATE or DELETE statements within triggers"
            );
            let off = self
                .tokens
                .get(self.pos)
                .map_or(self.source.len(), |t| t.start);
            self.trigger_body_rec = Some((msg, off, None));
        }
    }

    fn note_trigger_body_qualified_target(&mut self, schema: &Option<String>) {
        if schema.is_some()
            && self.in_trigger_body
            && self.trigger_body_err.is_none()
            && self.register_ref.is_none()
        {
            // Raised by the step's reduction (triggerStepAllocate), unless
            // an error came first (`pParse->nErr==0`).
            let msg = String::from(
                "qualified table names are not allowed on INSERT, UPDATE, and \
                 DELETE statements within triggers",
            );
            self.trigger_body_err = Some(msg);
        }
    }

    /// Parse a trailing `[ORDER BY …] [LIMIT … [OFFSET …| , …]]`, returning the
    /// terms, limit, and offset. Shared by `SELECT` and the `UPDATE`/`DELETE`
    /// row-limit extension.
    fn order_limit_offset(&mut self) -> Result<(Vec<OrderTerm>, Option<Expr>, Option<Expr>)> {
        let mut order_by = Vec::new();
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            order_by.push(self.order_term()?);
            while self.eat(&Token::Comma) {
                order_by.push(self.order_term()?);
            }
        }
        let mut limit = None;
        let mut offset = None;
        if self.eat_kw("limit") {
            limit = Some(self.expr()?);
            if self.eat_kw("offset") {
                offset = Some(self.expr()?);
            } else if self.eat(&Token::Comma) {
                offset = limit.take();
                limit = Some(self.expr()?);
            }
        }
        Ok((order_by, limit, offset))
    }

    /// A `UNION [ALL]` / `INTERSECT` / `EXCEPT` operator, if present.
    fn compound_op(&mut self) -> Option<CompoundOp> {
        cov!();
        if self.eat_kw("union") {
            if self.eat_kw("all") {
                Some(CompoundOp::UnionAll)
            } else {
                Some(CompoundOp::Union)
            }
        } else if self.eat_kw("intersect") {
            Some(CompoundOp::Intersect)
        } else if self.eat_kw("except") {
            Some(CompoundOp::Except)
        } else {
            None
        }
    }

    /// Parse a single query core: `SELECT … FROM … WHERE … GROUP BY … HAVING …`
    /// (no `WITH`, compound, `ORDER BY`, or `LIMIT` — those are handled by the
    /// enclosing [`select`](Self::select)).
    ///
    /// On the recursion path of nested subqueries (through a result column),
    /// so the clauses after the result columns are parsed by
    /// [`Parser::select_core_rest`], keeping this frame small.
    #[inline(never)]
    fn select_core_boxed(&mut self) -> Result<Box<Select>> {
        if self.check_kw("values") {
            return self.values_core().map(Box::new);
        }
        let d0 = self.depth.get();
        self.expect_kw("select")?;
        let distinct = if self.eat_kw("distinct") {
            true
        } else {
            let _ = self.eat_kw("all");
            false
        };

        // Each clause's expressions sit above `SELECT distinct …` on SQLite's
        // parser stack; the query's height (`heightOfSelect`) is that of its
        // tallest result / WHERE / GROUP BY / HAVING expression.
        let mut h = 0;
        let mut columns = Vec::new();
        let mut wildcard_spans = Vec::new();
        {
            // `SELECT distinct sclp scanpt expr`.
            let _g = self.at_depth(d0, 4)?;
            loop {
                self.last_h = 0;
                let c = self.result_column()?;
                if matches!(c, ResultColumn::Wildcard | ResultColumn::TableWildcard(_)) {
                    // The `*` is the token just consumed.
                    wildcard_spans.push(self.prev_span());
                }
                columns.push(c);
                h = h.max(self.last_h);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        self.select_core_rest(d0, h, distinct, columns, wildcard_spans)
    }

    /// The `FROM` … `WINDOW` clauses of [`Parser::select_core_boxed`].
    #[inline(never)]
    fn select_core_rest(
        &mut self,
        d0: usize,
        h: u32,
        distinct: bool,
        columns: Vec<ResultColumn>,
        wildcard_spans: Vec<Span>,
    ) -> Result<Box<Select>> {
        cov!();
        let mut h = h;
        let from = if self.eat_kw("from") {
            // `SELECT distinct selcollist FROM`.
            let _g = self.at_depth(d0, 4)?;
            Some(self.tables_clause()?)
        } else {
            None
        };
        let where_clause = if self.eat_kw("where") {
            let _g = self.at_depth(d0, 5)?;
            let e = self.expr()?;
            h = h.max(self.last_h);
            Some(e)
        } else {
            None
        };
        let mut group_by = Vec::new();
        let mut group_by_spans = Vec::new();
        let mut having = None;
        if self.eat_kw("group") {
            self.expect_kw("by")?;
            let g = self.at_depth(d0, 7)?;
            group_by_spans.push(self.term_span());
            group_by.push(self.expr()?);
            h = h.max(self.last_h);
            drop(g);
            while self.eat(&Token::Comma) {
                let _g = self.at_depth(d0, 9)?;
                group_by_spans.push(self.term_span());
                group_by.push(self.expr()?);
                h = h.max(self.last_h);
            }
        }
        // HAVING may appear without GROUP BY (the whole result is one group),
        // matching SQLite.
        if self.eat_kw("having") {
            let _g = self.at_depth(d0, 7)?;
            having = Some(self.expr()?);
            h = h.max(self.last_h);
        }

        // `WINDOW name AS (spec), …` named-window definitions.
        let mut window_defs = Vec::new();
        if self.eat_kw("window") {
            loop {
                let name = self.window_nm()?;
                self.expect_kw("as")?;
                let spec = self.window_paren_spec()?;
                // `sqlite3WindowChain` (`windowFind`): a later definition's
                // base must name an earlier one, checked by the list's
                // reduction.
                if let Some(base) = &spec.base_name
                    && !window_defs.is_empty()
                    && !window_defs
                        .iter()
                        .any(|(n, _): &(String, WindowSpec)| n.eq_ignore_ascii_case(base))
                {
                    let msg = alloc::format!("no such window: {base}");
                    self.defer_reduce_error(msg, None, self.pos);
                }
                window_defs.push((name, spec));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            resolve_window_def_chains(&mut window_defs)?;
        }

        self.last_h = h;
        Ok(Box::new(Select {
            ctes: Vec::new(),
            compound: Vec::new(),
            distinct,
            columns,
            from,
            where_clause,
            group_by,
            having,
            window_defs,
            order_by: Vec::new(),
            limit: None,
            offset: None,
            values_rows: 0,
            wildcard_spans,
            order_by_spans: Vec::new(),
            group_by_spans,
            ..Default::default()
        }))
    }

    /// Parse a `VALUES (…), (…), …` query, desugared to a `SELECT` of the first
    /// row `UNION ALL`-ed with the rest. Columns are named `column1`, `column2`,
    /// … as SQLite does.
    #[inline(never)]
    fn values_core(&mut self) -> Result<Select> {
        cov!();
        self.expect_kw("values")?;
        let mut rows = Vec::new();
        rows.push(self.value_row()?);
        let mut h = self.last_h;
        // sqlite3MultiValues codes the rows into a co-routine while it can
        // (the statement's parse, constant rows without COLLATE, a first row
        // without affinity); each row it adds there must have the first
        // row's width, checked by the reduction at the token after it. The
        // rows it cannot are a UNION ALL compound, checked later.
        let allowed = !self.has_with && !self.schema_text && self.rename.is_none();
        // The width of the co-routine's rows, once one is started (by a row
        // after one without affinity); a row it cannot take falls back to
        // UNION ALL, and the next row may start a co-routine again.
        let mut started: Option<usize> = None;
        let no_affinity = |r: &[Expr]| {
            values_row_is_constant(r)
                && !r
                    .iter()
                    .any(|e| matches!(strip_parens(e), Expr::Cast { .. }))
        };
        while self.eat(&Token::Comma) {
            // `values COMMA LP nexprlist`.
            let _g = self.enter(2)?;
            let row = self.value_row()?;
            h = h.max(self.last_h);
            let prev = rows.last().expect("a VALUES row");
            let coroutine =
                allowed && values_row_is_constant(&row) && (started.is_some() || no_affinity(prev));
            if coroutine {
                // Starting the co-routine codes the first row.
                let vector = |r: &[Expr]| {
                    r.iter()
                        .any(|e| matches!(strip_parens(e), Expr::RowValue(_)))
                };
                let starting = started.is_none() && vector(prev);
                let width = *started.get_or_insert(prev.len());
                if self.register_ref.is_none() {
                    // (sqlite3ExprCodeTarget's TK_VECTOR: "row value misused".)
                    if starting {
                        self.defer_semantic_error(String::from("row value misused"), self.pos);
                    } else if row.len() != width {
                        let msg = String::from("all VALUES must have the same number of terms");
                        self.defer_semantic_error(msg, self.pos);
                    } else if vector(&row) {
                        self.defer_semantic_error(String::from("row value misused"), self.pos);
                    }
                }
            } else {
                started = None;
            }
            rows.push(row);
        }
        self.last_h = h;
        let make = |exprs: Vec<Expr>| -> Select {
            let columns = exprs
                .into_iter()
                .enumerate()
                .map(|(i, e)| ResultColumn::Expr {
                    expr: e,
                    alias: Some(alloc::format!("column{}", i + 1)),
                    source: None,
                })
                .collect();
            Select {
                ctes: Vec::new(),
                compound: Vec::new(),
                distinct: false,
                columns,
                from: None,
                where_clause: None,
                group_by: Vec::new(),
                having: None,
                window_defs: Vec::new(),
                order_by: Vec::new(),
                limit: None,
                offset: None,
                values_rows: 0,
                wildcard_spans: Vec::new(),
                order_by_spans: Vec::new(),
                group_by_spans: Vec::new(),
                ..Default::default()
            }
        };
        let row_count = rows.len();
        let mut it = rows.into_iter();
        let mut core = make(it.next().expect("VALUES has at least one row"));
        for r in it {
            core.compound.push((CompoundOp::UnionAll, make(r)));
        }
        // Record the clause's row count on the head select. Its first
        // `row_count - 1` compound arms are the remaining `VALUES` rows (not true
        // compound continuations); `EXPLAIN QUERY PLAN` folds them into one node.
        core.values_rows = row_count;
        Ok(core)
    }

    #[inline(never)]
    fn result_column(&mut self) -> Result<ResultColumn> {
        cov!();
        if self.eat(&Token::Star) {
            return Ok(ResultColumn::Wildcard);
        }
        // `table.*` ?  This is a speculative lookahead: a leading reserved word
        // (e.g. `CASE`) makes `ident()` fail, in which case it is not a `table.*`
        // and we fall through to parse the expression normally.
        // The keywords that begin an expression (`CAST`, `RAISE`, the
        // `CURRENT_*` terms) are never a table name here.
        let expr_kw = matches!(self.peek(), Some(Token::Word(w)) if matches!(
            w.to_ascii_lowercase().as_str(),
            "cast" | "raise" | "current_date" | "current_time" | "current_timestamp"
        ));
        if !expr_kw
            && matches!(
                self.peek(),
                Some(Token::Word(_) | Token::Ident(_) | Token::Str(_))
            )
        {
            let save = self.pos;
            if let Ok(name) = self.ident()
                && self.eat(&Token::Dot)
                && self.eat(&Token::Star)
            {
                return Ok(ResultColumn::TableWildcard(name));
            }
            self.pos = save; // not a table.* ; reparse as expression
        }
        // Record the byte span of the expression so an unaliased result column
        // can be named after its verbatim source text, as SQLite does.
        let start = self.tokens.get(self.pos).map(|s| s.start);
        let expr = self.expr()?;
        let source = match (
            start,
            self.pos.checked_sub(1).and_then(|i| self.tokens.get(i)),
        ) {
            (Some(start), Some(last)) if last.end <= self.source.len() && start <= last.end => {
                Some(match &self.raw {
                    None => String::from(&self.source[start..last.end]),
                    Some(raw) => String::from_utf8_lossy(&raw[start..last.end]).into_owned(),
                })
            }
            _ => None,
        };
        let alias = self.opt_alias()?;
        Ok(ResultColumn::Expr {
            expr,
            alias,
            source,
        })
    }

    fn opt_alias(&mut self) -> Result<Option<String>> {
        if self.eat_kw("as") {
            // After AS the alias may be an identifier or a string literal.
            if let Some(Token::Str(_)) = self.peek()
                && let Some(Token::Str(s)) = self.advance()
            {
                return Ok(Some(s));
            }
            return Ok(Some(self.ident()?));
        }
        // A bare word that isn't a clause keyword can be an implicit alias.
        if let Some(Token::Word(w)) = self.peek() {
            if !is_reserved_after_expr(w) {
                return Ok(Some(self.ident()?));
            }
        } else if let Some(Token::Ident(_)) = self.peek() {
            return Ok(Some(self.ident()?));
        } else if let Some(Token::Str(_)) = self.peek() {
            // SQLite accepts a string literal as an implicit alias, for a result
            // column (`SELECT x 'name'`) or a table (`FROM t 'm'`).
            if let Some(Token::Str(s)) = self.advance() {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    /// A FROM clause's `seltablist` (parse.y): terms separated by join
    /// operators, each term followed by an optional alias and `ON` / `USING`.
    #[inline(never)]
    fn tables_clause(&mut self) -> Result<FromClause> {
        cov!();
        let mut first: Option<TableRef> = None;
        let mut joins: Vec<Join> = Vec::new();
        // The join operator before the next term (`stl_prefix ::= seltablist
        // joinop`): kind, NATURAL, CROSS.
        let mut op = (JoinKind::Inner, false, false);
        loop {
            let (term, on, using) = self.seltab_term(first.is_none())?;
            match term {
                FromTerm::Flatten(f) => {
                    // `LP seltablist RP` first, without alias or ON / USING:
                    // the inner terms are the list itself.
                    first = Some(f.first);
                    joins = f.joins;
                }
                FromTerm::One(table) => {
                    if first.is_none() {
                        first = Some(table);
                    } else {
                        joins.push(Join {
                            kind: op.0,
                            table,
                            on,
                            natural: op.1,
                            using,
                            cross: op.2,
                        });
                    }
                }
            }
            op = match self.joinop()? {
                Some(op) => op,
                None => break,
            };
        }
        Ok(FromClause {
            first: first.expect("a FROM term"),
            joins,
        })
    }

    /// parse.y's `joinop`, if one is next: `COMMA | JOIN | JOIN_KW [nm [nm]]
    /// JOIN`. The `JOIN_KW` form's words are checked by `sqlite3JoinType`
    /// (`unknown join type: …`), raised from the reduction on the `JOIN`.
    fn joinop(&mut self) -> Result<Option<(JoinKind, bool, bool)>> {
        cov!();
        if self.eat(&Token::Comma) || self.eat_kw("join") {
            return Ok(Some((JoinKind::Inner, false, false)));
        }
        let at_join_kw =
            matches!(self.peek(), Some(Token::Word(w)) if is_join_kw(&w.to_ascii_lowercase()));
        if !at_join_kw {
            return Ok(None);
        }
        let first = self.pos;
        self.pos += 1;
        let mut words = alloc::vec![first];
        while !self.eat_kw("join") {
            if words.len() == 3 {
                return Err(self.syntax_error(self.pos));
            }
            let idx = self.pos;
            self.ident()?;
            words.push(idx);
        }
        // sqlite3JoinType.
        const NATURAL: u8 = 0x01;
        const LEFT: u8 = 0x02;
        const OUTER: u8 = 0x04;
        const RIGHT: u8 = 0x08;
        const INNER: u8 = 0x10;
        const CROSS: u8 = 0x20;
        const ERROR: u8 = 0x40;
        let text = |i: usize| &self.source[self.tokens[i].start..self.tokens[i].end];
        let mut jt = 0u8;
        for &i in &words {
            let code = match text(i).to_ascii_lowercase().as_str() {
                "natural" => NATURAL,
                "left" => LEFT | OUTER,
                "outer" => OUTER,
                "right" => RIGHT | OUTER,
                "full" => LEFT | RIGHT | OUTER,
                "inner" => INNER,
                "cross" => INNER | CROSS,
                _ => ERROR,
            };
            jt |= code;
            if code == ERROR {
                break;
            }
        }
        if jt & (INNER | OUTER) == INNER | OUTER
            || jt & ERROR != 0
            || jt & (OUTER | LEFT | RIGHT) == OUTER
        {
            let names: Vec<&str> = words.iter().map(|&i| text(i)).collect();
            let msg = alloc::format!("unknown join type: {}", names.join(" "));
            let offset = self.tokens[first].start;
            self.defer_reduce_error(msg, Some(offset), self.pos);
            return Ok(Some((JoinKind::Inner, false, false)));
        }
        let kind = if jt & LEFT != 0 && jt & RIGHT != 0 {
            JoinKind::Full
        } else if jt & LEFT != 0 {
            JoinKind::Left
        } else if jt & RIGHT != 0 {
            JoinKind::Right
        } else {
            JoinKind::Inner
        };
        Ok(Some((kind, jt & NATURAL != 0, jt & CROSS != 0)))
    }

    /// One `seltablist` term with its `as` and `on_using`. `first` is
    /// whether the `stl_prefix` before it is empty.
    #[inline(never)]
    fn seltab_term(&mut self, first: bool) -> Result<(FromTerm, Option<Expr>, Vec<String>)> {
        cov!();
        let term = if self.eat(&Token::LParen) {
            // `stl_prefix LP` on the parser stack.
            let guard = self.enter(2)?;
            if self.check_kw("select") || self.check_kw("with") || self.check_kw("values") {
                // `LP select RP as on_using`.
                let select = self.select_boxed()?;
                drop(guard);
                self.expect(&Token::RParen)?;
                let alias = self.opt_alias()?;
                FromTerm::One(TableRef {
                    name: String::new(),
                    schema: None,
                    alias,
                    subquery: Some(select),
                    index_hint: None,
                    tvf_args: None,
                })
            } else {
                // `LP seltablist RP as on_using`.
                let inner = self.tables_clause()?;
                drop(guard);
                self.expect(&Token::RParen)?;
                let alias = self.opt_alias()?;
                let (on, using) = self.on_using()?;
                if first && alias.is_none() && on.is_none() && using.is_empty() {
                    return Ok((FromTerm::Flatten(inner), None, Vec::new()));
                }
                let table = if inner.joins.is_empty() {
                    // A single term moves out of the parentheses, taking
                    // the outer alias (its own is dropped).
                    let mut t = inner.first;
                    t.alias = alias;
                    t
                } else {
                    // `SELECT * FROM <join>`, an SF_NestedFrom subquery.
                    TableRef {
                        name: String::new(),
                        schema: None,
                        alias,
                        subquery: Some(Box::new(Select {
                            columns: alloc::vec![ResultColumn::Wildcard],
                            from: Some(inner),
                            nested_from: true,
                            ..Default::default()
                        })),
                        index_hint: None,
                        tvf_args: None,
                    }
                };
                return self.finish_from_term(first, table, on, using);
            }
        } else {
            // `nm dbnm` — a `.` qualifier names the database to resolve in.
            let mut name = self.ident()?;
            let mut schema = None;
            if self.eat(&Token::Dot) {
                schema = Some(name);
                name = self.ident()?;
            }
            if self.eat(&Token::LParen) {
                // A table-valued function: `nm dbnm LP exprlist RP as`.
                let _g = self.enter(4)?;
                let mut args = Vec::new();
                if !self.check(&Token::RParen) {
                    args.push(self.expr()?);
                    while self.eat(&Token::Comma) {
                        args.push(self.expr()?);
                    }
                }
                self.expect(&Token::RParen)?;
                drop(_g);
                let alias = self.opt_alias()?;
                FromTerm::One(TableRef {
                    name,
                    schema,
                    alias,
                    subquery: None,
                    index_hint: None,
                    tvf_args: Some(args),
                })
            } else {
                // `nm dbnm as [indexed_by]`.
                let alias = self.opt_alias()?;
                let index_hint = self.index_hint()?;
                FromTerm::One(TableRef {
                    name,
                    schema,
                    alias,
                    subquery: None,
                    index_hint,
                    tvf_args: None,
                })
            }
        };
        let FromTerm::One(table) = term else {
            unreachable!("only a parenthesized list flattens")
        };
        let (on, using) = self.on_using()?;
        self.finish_from_term(first, table, on, using)
    }

    /// `sqlite3SrcListAppendFromTerm`'s check: `ON` / `USING` on the first
    /// term is `a JOIN clause is required before ON|USING`, raised from the
    /// reduction the following token triggers.
    fn finish_from_term(
        &mut self,
        first: bool,
        table: TableRef,
        on: Option<Expr>,
        using: Vec<String>,
    ) -> Result<(FromTerm, Option<Expr>, Vec<String>)> {
        // `ON #N`: the erroring `expr ::= VARIABLE` action built no
        // expression (no ON clause, then), but an operator over it did.
        let reg_here = self
            .register_ref
            .as_ref()
            .is_some_and(|r| r.trigger_idx == self.pos && r.null_expr);
        let no_on = reg_here && matches!(on, Some(Expr::Literal(Literal::Null, _)));
        if first && ((on.is_some() && !no_on) || !using.is_empty()) {
            if reg_here && let Some(r) = &mut self.register_ref {
                r.null_expr = false;
            }
            let kw = if on.is_some() { "ON" } else { "USING" };
            let msg = alloc::format!("a JOIN clause is required before {kw}");
            self.defer_reduce_error(msg, None, self.pos);
        }
        Ok((FromTerm::One(table), on, using))
    }

    /// parse.y's `on_using`: `ON expr`, `USING LP idlist RP`, or nothing.
    fn on_using(&mut self) -> Result<(Option<Expr>, Vec<String>)> {
        cov!();
        if self.eat_kw("on") {
            // `stl_prefix nm dbnm as ON expr`.
            let _g = self.enter(5)?;
            return Ok((Some(self.expr()?), Vec::new()));
        }
        let mut using = Vec::new();
        if self.eat_kw("using") {
            self.expect(&Token::LParen)?;
            using.push(self.ident()?);
            while self.eat(&Token::Comma) {
                using.push(self.ident()?);
            }
            self.expect(&Token::RParen)?;
        }
        Ok((None, using))
    }

    /// Parse an optional `INDEXED BY name` / `NOT INDEXED` hint after a table.
    fn index_hint(&mut self) -> Result<Option<IndexHint>> {
        cov!();
        if self.eat_kw("indexed") {
            self.expect_kw("by")?;
            return Ok(Some(IndexHint::IndexedBy(self.ident()?)));
        }
        if self.eat_kw("not") {
            self.expect_kw("indexed")?;
            return Ok(Some(IndexHint::NotIndexed));
        }
        Ok(None)
    }

    fn order_term(&mut self) -> Result<OrderTerm> {
        cov!();
        let expr = self.expr()?;
        let descending = if self.eat_kw("desc") {
            true
        } else {
            let _ = self.eat_kw("asc");
            false
        };
        let nulls_first = if self.eat_kw("nulls") {
            if self.eat_kw("first") {
                Some(true)
            } else {
                self.expect_kw("last")?;
                Some(false)
            }
        } else {
            None
        };
        Ok(OrderTerm {
            expr,
            descending,
            nulls_first,
        })
    }

    /// Parse `[schema .] name`, returning the optional schema qualifier and name.
    fn qualified_name(&mut self) -> Result<(Option<String>, String)> {
        let first = self.object_name()?;
        if self.eat(&Token::Dot) {
            Ok((Some(first), self.object_name()?))
        } else {
            Ok((None, first))
        }
    }

    /// A schema-object name. Besides a bare/`"quoted"` identifier, SQLite accepts
    /// a string literal in a name position — its FTS5 shadow tables are stored as
    /// `CREATE TABLE 'fts_data'(…)` — so a `Str` token is taken as the name too.
    fn object_name(&mut self) -> Result<String> {
        let name = self.object_name_token()?;
        self.rename_map(&name, self.pos - 1);
        Ok(name)
    }

    /// [`object_name`](Self::object_name) without the rename-mode mapping.
    fn object_name_token(&mut self) -> Result<String> {
        match self.advance() {
            Some(Token::Word(w)) => {
                // A reserved keyword cannot name a schema object (`CREATE TABLE
                // select(…)` → `near "select": syntax error`); a quoted or string
                // form still can.
                if is_reserved_name(&w.to_ascii_lowercase()) {
                    return Err(self.syntax_error(self.pos - 1));
                }
                Ok(w)
            }
            Some(Token::Ident(i)) => Ok(i),
            Some(Token::Str(s)) => Ok(s),
            Some(Token::RawStr(b)) => Ok(String::from_utf8_lossy(&b).into_owned()),
            None => Err(Error::Parse("incomplete input".into())),
            _ => Err(self.syntax_error(self.pos - 1)),
        }
    }

    /// Consume the optional transaction name that may follow `TRANSACTION` in
    /// `BEGIN`/`COMMIT`/`END` (SQLite parses it and ignores it). It is an ordinary
    /// name, so a reserved keyword there is a syntax error; a `;`/end-of-input
    /// simply means no name was given.
    fn opt_transaction_name(&mut self) -> Result<()> {
        if is_id_like(self.peek()) {
            let _ = self.ident()?;
        }
        Ok(())
    }

    fn insert(&mut self) -> Result<Insert> {
        cov!();
        // INSERT [OR <action>] INTO  /  REPLACE INTO
        let mut on_conflict = OnConflict::Abort;
        let mut on_conflict_explicit = false;
        if self.eat_kw("insert") {
            if self.eat_kw("or") {
                on_conflict_explicit = true;
                on_conflict = if self.eat_kw("replace") {
                    OnConflict::Replace
                } else if self.eat_kw("ignore") {
                    OnConflict::Ignore
                } else if self.eat_kw("fail") {
                    OnConflict::Fail
                } else if self.eat_kw("rollback") {
                    OnConflict::Rollback
                } else {
                    self.expect_kw("abort")?;
                    OnConflict::Abort
                };
            }
        } else {
            self.expect_kw("replace")?;
            on_conflict_explicit = true;
            on_conflict = OnConflict::Replace;
        }
        self.expect_kw("into")?;
        let (schema, table) = self.qualified_name()?;
        // `xfullname ::= nm [DOT nm] AS nm`.
        let alias = if self.eat_kw("as") {
            Some(self.ident()?)
        } else {
            None
        };
        let mut columns = Vec::new();
        if self.eat(&Token::LParen) {
            columns.push(self.ident()?);
            while self.eat(&Token::Comma) {
                columns.push(self.ident()?);
            }
            self.expect(&Token::RParen)?;
        }

        let source = if self.eat_kw("default") {
            self.expect_kw("values")?;
            InsertSource::DefaultValues
        } else if self.check_kw("select") || self.check_kw("with") {
            InsertSource::Select(self.select_boxed()?)
        } else if self.check_kw("values") {
            // parse.y's INSERT takes any `select`: a VALUES list may continue
            // as a compound (`VALUES(1),(2) UNION SELECT 3`). A plain list
            // stays a VALUES source.
            let sel = self.select()?;
            if sel.values_rows > 0
                && sel.values_rows == sel.compound.len() + 1
                && sel.compound.iter().all(|(_, a)| a.compound.is_empty())
            {
                let row = |s: Select| -> Vec<Expr> {
                    s.columns
                        .into_iter()
                        .filter_map(|c| match c {
                            ResultColumn::Expr { expr, .. } => Some(expr),
                            _ => None,
                        })
                        .collect()
                };
                let mut sel = sel;
                let arms = core::mem::take(&mut sel.compound);
                let mut rows = alloc::vec![row(sel)];
                rows.extend(arms.into_iter().map(|(_, a)| row(a)));
                InsertSource::Values(rows)
            } else {
                InsertSource::Select(Box::new(sel))
            }
        } else {
            return Err(self.syntax_error(self.pos));
        };
        // `DEFAULT VALUES returning`: no upsert.
        let upsert = if matches!(source, InsertSource::DefaultValues) {
            Vec::new()
        } else {
            self.upsert_clause()?
        };
        // A trigger body's INSERT may not use RETURNING — `cannot use RETURNING in
        // a trigger` (a fixed message, unlike the `near "RETURNING"` that a body
        // UPDATE/DELETE RETURNING gives), from sqlite3AddReturning once the
        // list has parsed. Recorded for deferred surfacing.
        let returning = self.returning_clause()?;
        if !returning.is_empty() {
            let msg = String::from("cannot use RETURNING in a trigger");
            self.record_trigger_body_err_at(msg, self.pos, false);
        }
        self.note_trigger_body_qualified_target(&schema);
        // sqlite3TriggerInsertStep: sqlite3HasExplicitNulls on the first
        // clause's target, after triggerStepAllocate.
        if let Some(first) = upsert.first().and_then(|u| u.target_nulls_first) {
            let msg = alloc::format!(
                "unsupported use of NULLS {}",
                if first { "FIRST" } else { "LAST" }
            );
            self.record_trigger_body_err_at(msg, self.pos, false);
        }
        Ok(Insert {
            ctes: Vec::new(),
            table,
            schema,
            columns,
            source,
            on_conflict,
            on_conflict_explicit,
            upsert,
            returning,
            alias,
        })
    }

    /// Parse an optional `ON CONFLICT [(target) [WHERE …]] DO {NOTHING | UPDATE …}`.
    fn upsert_clause(&mut self) -> Result<Vec<Upsert>> {
        cov!();
        let mut clauses = Vec::new();
        // SQLite permits a chain of `ON CONFLICT … DO …` clauses with distinct
        // targets; only the last may be target-less (parse.y: a target-less
        // clause is followed by `returning` only).
        while self.eat_kw("on") {
            self.expect_kw("conflict")?;
            let mut target = Vec::new();
            let mut target_spans = Vec::new();
            let mut target_exprs = Vec::new();
            let mut all_columns = true;
            let mut target_where = None;
            let mut target_nulls_first = None;
            let mut row_assignments = Vec::new();
            let mut row_assignment_at = Vec::new();
            let has_target = self.eat(&Token::LParen);
            if has_target {
                // `LP sortlist RP where_opt`.
                loop {
                    let span = self.next_span();
                    let e = self.expr()?;
                    let _ = self.eat_kw("asc") || self.eat_kw("desc");
                    if self.eat_kw("nulls") {
                        let first = self.eat_kw("first");
                        if !first {
                            self.expect_kw("last")?;
                        }
                        target_nulls_first.get_or_insert(first);
                    }
                    match e {
                        Expr::Column {
                            schema: None,
                            table: None,
                            column,
                            quoted,
                            span: cspan,
                        } => {
                            target_exprs.push(Expr::Column {
                                schema: None,
                                table: None,
                                column: column.clone(),
                                quoted,
                                span: cspan,
                            });
                            target_spans.push(span);
                            // Moved: the name keeps its rename-map identity.
                            target.push(column);
                        }
                        e => {
                            all_columns = false;
                            target_exprs.push(e);
                        }
                    }
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
                if self.eat_kw("where") {
                    target_where = Some(self.expr()?);
                }
            }
            self.expect_kw("do")?;
            let action = if self.eat_kw("nothing") {
                UpsertAction::Nothing
            } else {
                self.expect_kw("update")?;
                self.expect_kw("set")?;
                let assignments =
                    self.upsert_setlist(&mut row_assignments, &mut row_assignment_at)?;
                let where_clause = if self.eat_kw("where") {
                    Some(self.expr()?)
                } else {
                    None
                };
                UpsertAction::Update {
                    assignments,
                    where_clause,
                }
            };
            if !all_columns {
                // An expression target: only `target_exprs` describes it.
                target.clear();
                target_spans.clear();
            }
            clauses.push(Upsert {
                target,
                target_where,
                action,
                target_spans,
                target_exprs,
                target_nulls_first,
                row_assignments,
                row_assignment_at,
            });
            if !has_target {
                break;
            }
        }
        Ok(clauses)
    }

    /// The `setlist` of an upsert's `DO UPDATE SET`: `nm = expr` and
    /// `(idlist) = expr` items, a row value split into one assignment per
    /// column; a subquery is a row assignment (as in `UPDATE`).
    fn upsert_setlist(
        &mut self,
        row_assignments: &mut Vec<(Vec<String>, Box<Select>)>,
        row_assignment_at: &mut Vec<usize>,
    ) -> Result<Vec<(String, Expr)>> {
        let mut assignments = Vec::new();
        loop {
            if self.eat(&Token::LParen) {
                let mut cols = alloc::vec![self.ident()?];
                while self.eat(&Token::Comma) {
                    cols.push(self.ident()?);
                }
                self.expect(&Token::RParen)?;
                self.expect(&Token::Eq)?;
                let exprs = match self.expr()? {
                    Expr::RowValue(v) => v,
                    Expr::Subquery(select) => {
                        row_assignment_at.push(assignments.len());
                        row_assignments.push((cols, select));
                        if !self.eat(&Token::Comma) {
                            break;
                        }
                        continue;
                    }
                    e => {
                        self.unnull_wrapped(&e);
                        alloc::vec![e]
                    }
                };
                if cols.len() != exprs.len() {
                    // sqlite3ExprListAppendVector, from the reduction.
                    let msg =
                        alloc::format!("{} columns assigned {} values", cols.len(), exprs.len());
                    self.defer_reduce_error(msg, None, self.pos);
                }
                assignments.extend(cols.into_iter().zip(exprs));
            } else {
                let col = self.ident()?;
                self.expect(&Token::Eq)?;
                let value = self.expr()?;
                assignments.push((col, value));
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(assignments)
    }

    /// Parse an optional `RETURNING <result columns>`; empty when absent.
    fn returning_clause(&mut self) -> Result<Vec<ResultColumn>> {
        cov!();
        if !self.eat_kw("returning") {
            return Ok(Vec::new());
        }
        let mut cols = Vec::new();
        cols.push(self.result_column()?);
        while self.eat(&Token::Comma) {
            cols.push(self.result_column()?);
        }
        Ok(cols)
    }

    /// A parenthesized `VALUES` row, leaving the maximum height of its
    /// expressions in [`Parser::last_h`].
    fn value_row(&mut self) -> Result<Vec<Expr>> {
        self.expect(&Token::LParen)?;
        let d0 = self.depth.get();
        let mut row = Vec::new();
        let mut h = 0;
        {
            // `VALUES LP expr`, then `VALUES LP nexprlist COMMA expr`.
            let _g = self.at_depth(d0, 2)?;
            row.push(self.expr()?);
            h = h.max(self.last_h);
        }
        while self.eat(&Token::Comma) {
            let _g = self.at_depth(d0, 4)?;
            row.push(self.expr()?);
            h = h.max(self.last_h);
        }
        self.expect(&Token::RParen)?;
        self.last_h = h;
        Ok(row)
    }

    fn update(&mut self) -> Result<Update> {
        cov!();
        self.expect_kw("update")?;
        // `UPDATE OR <action>` conflict clause. REPLACE/IGNORE keep their own
        // resolution; ABORT (the default) rolls the statement back, FAIL keeps
        // partial changes, ROLLBACK unwinds the surrounding transaction.
        let on_conflict_explicit = self.eat_kw("or");
        let on_conflict = if on_conflict_explicit {
            if self.eat_kw("replace") {
                OnConflict::Replace
            } else if self.eat_kw("ignore") {
                OnConflict::Ignore
            } else if self.eat_kw("fail") {
                OnConflict::Fail
            } else if self.eat_kw("rollback") {
                OnConflict::Rollback
            } else if self.eat_kw("abort") {
                OnConflict::Abort
            } else {
                return Err(self.err("expected REPLACE/IGNORE/ROLLBACK/ABORT/FAIL after UPDATE OR"));
            }
        } else {
            OnConflict::Abort
        };
        let (schema, table) = self.qualified_name()?;
        // Target-table alias `UPDATE t AS x SET …`. SQLite requires the explicit
        // `AS` keyword (a bare `UPDATE t x …` is a syntax error), so only consume
        // an alias when `AS` is present.
        let alias = if self.eat_kw("as") {
            Some(self.ident()?)
        } else {
            None
        };
        // `INDEXED BY name` / `NOT INDEXED` planner hint on the target table.
        let index_hint = self.index_hint()?;
        self.note_trigger_body_index_hint(&index_hint);
        self.expect_kw("set")?;
        let mut assignments = Vec::new();
        let mut row_assignments: Vec<(Vec<String>, Box<Select>)> = Vec::new();
        let mut row_assignment_at: Vec<usize> = Vec::new();
        loop {
            if self.eat(&Token::LParen) {
                // Column-list assignment `(c1, c2, …) = …`. Two forms: a parallel
                // expression tuple `(e1, e2, …)` (the i-th column gets the i-th
                // expression, desugared to individual assignments), or a row-value
                // subquery `(SELECT …)` whose first row's columns are assigned.
                let mut cols = alloc::vec![self.ident()?];
                while self.eat(&Token::Comma) {
                    cols.push(self.ident()?);
                }
                self.expect(&Token::RParen)?;
                self.expect(&Token::Eq)?;
                // `LP idlist RP EQ expr`: any expression, a row value of
                // the same width or a subquery in practice.
                let value = self.expr()?;
                if let Expr::Subquery(select) = value {
                    row_assignment_at.push(assignments.len());
                    row_assignments.push((cols, select));
                } else {
                    let exprs = match value {
                        Expr::RowValue(v) => v,
                        e => {
                            self.unnull_wrapped(&e);
                            alloc::vec![e]
                        }
                    };
                    if cols.len() != exprs.len() {
                        // sqlite3ExprListAppendVector, from the `setlist`
                        // reduction the next token triggers.
                        let msg = alloc::format!(
                            "{} columns assigned {} values",
                            cols.len(),
                            exprs.len()
                        );
                        self.defer_reduce_error(msg, None, self.pos);
                    }
                    for (c, e) in cols.into_iter().zip(exprs) {
                        assignments.push((c, e));
                    }
                }
            } else {
                let col = self.ident()?;
                self.expect(&Token::Eq)?;
                let value = self.expr()?;
                assignments.push((col, value));
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        // `FROM <sources>` (SQLite's UPDATE-FROM extension) sits between SET and
        // WHERE.
        let from = if self.eat_kw("from") {
            Some(self.tables_clause()?)
        } else {
            None
        };
        let where_clause = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        // RETURNING comes before any ORDER BY/LIMIT extension. In a trigger body
        // a `UPDATE … RETURNING` is a `near "RETURNING": syntax error` (recorded,
        // first-wins), preceding the row-limit check.
        if self.check_kw("returning") {
            let msg = self.near_msg(self.pos);
            self.record_trigger_body_err(msg);
        }
        let returning = self.returning_clause()?;
        self.note_trigger_body_row_limit()?;
        let (order_by, limit, offset) = self.order_limit_offset()?;
        self.note_trigger_body_qualified_target(&schema);
        Ok(Update {
            ctes: Vec::new(),
            table,
            schema,
            alias,
            index_hint,
            on_conflict,
            on_conflict_explicit,
            assignments,
            row_assignments,
            from,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
            row_assignment_at,
        })
    }

    fn delete(&mut self) -> Result<Delete> {
        cov!();
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        let (schema, table) = self.qualified_name()?;
        // Target-table alias `DELETE FROM t AS x WHERE …`. SQLite requires the
        // explicit `AS` keyword (a bare `DELETE FROM t x …` is a syntax error).
        let alias = if self.eat_kw("as") {
            Some(self.ident()?)
        } else {
            None
        };
        // `INDEXED BY name` / `NOT INDEXED` planner hint on the target table.
        let index_hint = self.index_hint()?;
        self.note_trigger_body_index_hint(&index_hint);
        let where_clause = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        // A trigger body's `DELETE … RETURNING` is `near "RETURNING": syntax
        // error` (recorded, first-wins), preceding the row-limit check.
        if self.check_kw("returning") {
            let msg = self.near_msg(self.pos);
            self.record_trigger_body_err(msg);
        }
        let returning = self.returning_clause()?;
        self.note_trigger_body_row_limit()?;
        let (order_by, limit, offset) = self.order_limit_offset()?;
        self.note_trigger_body_qualified_target(&schema);
        Ok(Delete {
            ctes: Vec::new(),
            table,
            schema,
            alias,
            index_hint,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        })
    }

    fn create(&mut self) -> Result<Statement> {
        cov!();
        self.expect_kw("create")?;
        let unique = self.eat_kw("unique");
        // `createkw uniqueflag INDEX`: only INDEX may follow UNIQUE.
        if unique && !self.check_kw("index") {
            return Err(self.syntax_error(self.pos));
        }
        // `TEMP`/`TEMPORARY` before TABLE/VIEW/TRIGGER routes the object to the
        // `temp` database (modeled as a `schema = "temp"` qualifier).
        let temp = self.eat_kw("temp") || self.eat_kw("temporary");
        if self.eat_kw("table") {
            if unique {
                return Err(self.err("UNIQUE is not valid for CREATE TABLE"));
            }
            let mut ct = self.create_table()?;
            // Only the SELECT of CREATE TABLE … AS is coded (and not after
            // a syntax error): no other literal raises "hex literal too big".
            if ct.as_select.is_none() || ct.deferred_error.is_some() {
                self.hex_err = None;
            }
            if temp {
                ct.schema = temp_object_schema(
                    ct.schema.take(),
                    "temporary table name must be unqualified",
                )?;
            }
            return Ok(Statement::CreateTable(ct));
        }
        // `TEMP`/`TEMPORARY` is only valid before TABLE / VIEW / TRIGGER — never
        // an INDEX or VIRTUAL TABLE. SQLite rejects `CREATE TEMP INDEX` /
        // `CREATE TEMP VIRTUAL TABLE` with `near "<next>": syntax error`, so a
        // `temp` prefix makes these branches fall through to that syntax error
        // (raised at the current token below) rather than being accepted.
        if !temp && self.eat_kw("index") {
            let ci = self.create_index(unique)?;
            return Ok(Statement::CreateIndex(ci));
        }
        if unique {
            return Err(self.err("expected INDEX after CREATE UNIQUE"));
        }
        if self.eat_kw("view") {
            let mut cv = self.create_view()?;
            if temp {
                // sqlite3CreateView's sqlite3StartTable, from the reduction at
                // the end of the statement: a reduce error of an earlier
                // token stopped the parse first; one at that token is
                // replaced.
                match temp_object_schema(
                    cv.schema.take(),
                    "temporary table name must be unqualified",
                ) {
                    Ok(schema) => cv.schema = schema,
                    // (A syntax error after the SELECT stops it first.)
                    Err(_)
                        if !(self.at_end() || self.check(&Token::Semicolon))
                            || self
                                .register_ref
                                .as_ref()
                                .is_some_and(|r| r.trigger_idx < self.pos) =>
                    {
                        return Ok(Statement::CreateView(cv));
                    }
                    Err(e) => {
                        // (sqlite3CreateView refuses parameters before it.)
                        if self
                            .register_ref
                            .as_ref()
                            .is_none_or(|r| r.msg != "parameters are not allowed in views")
                        {
                            self.register_ref = None;
                        }
                        return Err(e);
                    }
                }
            }
            return Ok(Statement::CreateView(cv));
        }
        if self.eat_kw("trigger") {
            let mut ct = self.create_trigger(temp)?;
            if temp {
                ct.schema = temp_object_schema(
                    ct.schema.take(),
                    "temporary trigger may not have qualified name",
                )?;
            }
            return Ok(Statement::CreateTrigger(ct));
        }
        if !temp && self.eat_kw("virtual") {
            self.expect_kw("table")?;
            let cvt = self.create_virtual_table()?;
            return Ok(Statement::CreateVirtualTable(cvt));
        }
        Err(self.err("expected TABLE, INDEX, VIEW, TRIGGER, or VIRTUAL TABLE after CREATE"))
    }

    fn create_trigger(&mut self, temp: bool) -> Result<CreateTrigger> {
        cov!();
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        let timing = if self.eat_kw("before") {
            TriggerTiming::Before
        } else if self.eat_kw("after") {
            TriggerTiming::After
        } else if self.eat_kw("instead") {
            self.expect_kw("of")?;
            TriggerTiming::InsteadOf
        } else {
            TriggerTiming::Before // SQLite's default
        };
        let event = if self.eat_kw("insert") {
            TriggerEvent::Insert
        } else if self.eat_kw("delete") {
            TriggerEvent::Delete
        } else if self.eat_kw("update") {
            let mut cols = Vec::new();
            if self.eat_kw("of") {
                cols.push(self.ident()?);
                while self.eat(&Token::Comma) {
                    cols.push(self.ident()?);
                }
            }
            TriggerEvent::Update(cols)
        } else {
            return Err(self.err("expected INSERT, UPDATE, or DELETE in CREATE TRIGGER"));
        };
        self.expect_kw("on")?;
        // SQLite accepts a schema-qualified target table (`ON db.t`); the
        // compiler checks the qualifier (sqlite3FixSrcList) from the text.
        let (_, table) = self.qualified_name()?;
        if self.eat_kw("for") {
            self.expect_kw("each")?;
            self.expect_kw("row")?;
        }
        let when = if self.eat_kw("when") {
            Some(self.expr()?)
        } else {
            None
        };
        let begin_idx = self.pos;
        self.expect_kw("begin")?;
        // sqlite3BeginTrigger, from the reduction at BEGIN: a TEMP trigger's
        // name may not be qualified at all (`temp.x` included). Its other
        // checks (`unknown database`, then `cannot reference objects in
        // database`, then the table lookup) need the catalog: the compiler
        // runs them, ahead of the body errors deferred below.
        if temp && schema.is_some() {
            // (It replaces a reduce error raised at this same token.)
            if self
                .register_ref
                .as_ref()
                .is_some_and(|r| r.trigger_idx == begin_idx)
            {
                self.register_ref = None;
            }
            return Err(Error::Parse(
                "temporary trigger may not have qualified name".into(),
            ));
        }
        // A reduce action of the WHEN clause run by the BEGIN token (a
        // DISTINCT window function's sqlite3WindowAttach) errs ahead of
        // sqlite3BeginTrigger's reduction at that same token: its checks
        // replace the message, and the parser stops before the body.
        // (A reduce error of an earlier token stopped the parse there.)
        if let Some(r) = self
            .register_ref
            .as_ref()
            .filter(|r| r.trigger_idx < begin_idx)
        {
            let e = r.error();
            self.pos = self.tokens.len();
            return Err(e);
        }
        if self
            .register_ref
            .as_ref()
            .is_some_and(|r| r.trigger_idx == begin_idx)
        {
            let r = self.register_ref.take().expect("checked");
            self.pos = self.tokens.len();
            return Ok(CreateTrigger {
                if_not_exists,
                schema,
                name,
                timing,
                event,
                table,
                when,
                body: Vec::new(),
                body_error: None,
                body_error_temp: None,
                deferred_error: Some((r.msg, r.offset)),
            });
        }
        let mut body = Vec::new();
        let mut deferred_error = None;
        let reg_before = self.register_ref.is_some();
        // The body is coded when the trigger fires, not by CREATE TRIGGER:
        // its "hex literal too big" is raised then (the compiler re-reads
        // each step's text); only the WHEN clause's is kept here.
        let hex_before = self.hex_err.take();
        // The trigger-step grammar forbids the UPDATE/DELETE row-limit extension.
        // Flag the body so those record (not throw) a deferred ORDER BY/LIMIT
        // syntax error: SQLite resolves the trigger target before parsing the
        // body steps, so a missing-table/system-table/timing error must outrank
        // the body syntax error. Triggers do not nest, so set/clear suffices.
        let prev_in_body = self.in_trigger_body;
        let prev_body_err = self.trigger_body_err.take();
        let prev_body_err_temp = self.trigger_body_err_temp.take();
        self.in_trigger_body = true;
        while !self.check_kw("end") && !self.at_end() {
            // `trigger_cmd_list ::= trigger_cmd_list trigger_cmd SEMI`.
            let saved = (
                self.trigger_body_err.clone(),
                self.trigger_body_err_temp.clone(),
            );
            self.trigger_body_rec = None;
            let step = self.statement().and_then(|stmt| {
                if self.check(&Token::Semicolon) {
                    Ok(stmt)
                } else {
                    Err(self.syntax_error(self.pos))
                }
            });
            match step {
                Ok(stmt) => {
                    body.push(stmt);
                    // An error SQLite stops parsing at (a step grammar
                    // violation, `tridxby`'s): nothing after it is parsed,
                    // unless a `#N` / `?0` reduce error came first.
                    if let Some((m, off, caret)) = self.trigger_body_rec.take()
                        && self.register_ref.as_ref().is_none_or(|r| {
                            reg_before
                                || self.tokens.get(r.trigger_idx).is_none_or(|t| t.start > off)
                        })
                    {
                        if !reg_before {
                            self.register_ref = None;
                        }
                        self.in_trigger_body = prev_in_body;
                        let e = match caret {
                            Some(c) => Error::ParseAt(m, c),
                            None if self.defer_tail => {
                                self.pos = self.tokens.len();
                                deferred_error = Some((m, None));
                                break;
                            }
                            None => Error::Parse(m),
                        };
                        match self.defer_tail_error(e, 0, reg_before) {
                            Ok(d) => {
                                deferred_error = Some(d);
                                break;
                            }
                            Err(e) => {
                                self.trigger_body_err = prev_body_err;
                                self.trigger_body_err_temp = prev_body_err_temp;
                                return Err(e);
                            }
                        }
                    }
                }
                Err(e) => {
                    // The failed step is not in the body for the compiler
                    // to locate what it recorded: a syntax error recorded
                    // ahead of `e` is where SQLite stopped; the errors its
                    // reductions raise (at the step's end) never happen.
                    let e_off = match &e {
                        Error::ParseAt(_, o) => *o,
                        _ => self.source.len(),
                    };
                    (self.trigger_body_err, self.trigger_body_err_temp) = saved;
                    let e = match self.trigger_body_rec.take() {
                        Some((m, off, caret))
                            if off < e_off || (off == e_off && caret.is_some()) =>
                        {
                            match caret {
                                Some(c) => Error::ParseAt(m, c),
                                None if self.defer_tail => {
                                    self.in_trigger_body = prev_in_body;
                                    self.register_ref = None;
                                    self.pos = self.tokens.len();
                                    deferred_error = Some((m, None));
                                    break;
                                }
                                None => Error::Parse(m),
                            }
                        }
                        _ => e,
                    };
                    // An error in the body comes after sqlite3BeginTrigger's
                    // checks: deferred past them.
                    self.in_trigger_body = prev_in_body;
                    let trigger = 0; // never the error's token (nor the end)
                    match self.defer_tail_error(e, trigger, reg_before) {
                        Ok(d) => {
                            deferred_error = Some(d);
                            break;
                        }
                        Err(e) => {
                            self.trigger_body_err = prev_body_err;
                            self.trigger_body_err_temp = prev_body_err_temp;
                            return Err(e);
                        }
                    }
                }
            }
            // Each body statement is terminated by a semicolon.
            let _ = self.eat(&Token::Semicolon);
        }
        self.in_trigger_body = prev_in_body;
        let mut body_error = self.trigger_body_err.take();
        let mut body_error_temp = self.trigger_body_err_temp.take();
        self.trigger_body_err = prev_body_err;
        self.trigger_body_err_temp = prev_body_err_temp;
        // A trigger must have at least one step: an empty `BEGIN END` body is a
        // `near "END": syntax error` in SQLite. Like the other body-grammar errors
        // it is deferred (recorded, not thrown) so a missing-table / system-table /
        // timing error on the target still outranks it. `self.pos` is at `END` here.
        if deferred_error.is_none() && self.at_end() {
            // The input ends inside the body: "incomplete input", after
            // sqlite3BeginTrigger's checks like any body error.
            let trigger = 0; // never the error's token (nor the end)
            let e = Error::Parse("incomplete input".into());
            deferred_error = Some(self.defer_tail_error(e, trigger, reg_before)?);
        }
        if deferred_error.is_none() {
            deferred_error = self.take_tail_reduce_error(reg_before);
        } else {
            // The input is consumed: the body ends at the error.
            self.hex_err = hex_before;
            return Ok(CreateTrigger {
                if_not_exists,
                schema,
                name,
                timing,
                event,
                table,
                when,
                body,
                body_error,
                body_error_temp,
                deferred_error,
            });
        }
        if body.is_empty() && body_error.is_none() {
            body_error = Some(self.near_msg(self.pos));
        }
        if body.is_empty() && body_error_temp.is_none() {
            body_error_temp = Some(self.near_msg(self.pos));
        }
        self.expect_kw("end")?;
        self.hex_err = hex_before;
        Ok(CreateTrigger {
            if_not_exists,
            schema,
            name,
            timing,
            event,
            table,
            when,
            body,
            body_error,
            body_error_temp,
            deferred_error,
        })
    }

    fn create_view(&mut self) -> Result<CreateView> {
        cov!();
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        let columns = if self.check(&Token::LParen) {
            self.paren_columns()?
        } else {
            Vec::new()
        };
        self.expect_kw("as")?;
        let select = self.select_boxed()?;
        // sqlite3CreateView, from the reduction at the end of the
        // statement, starts with `pParse->nVar`.
        if self.max_param > 0 {
            let msg = String::from("parameters are not allowed in views");
            self.unnull_at(self.pos);
            self.defer_semantic_error(msg, self.pos);
        }
        // An error of a reduction this last token triggers (a JOIN clause
        // without a JOIN, a misplaced ORDER BY, …) comes before
        // sqlite3CreateView's checks, which replace it.
        let mut deferred_error = None;
        if self.defer_tail
            && self
                .register_ref
                .as_ref()
                .is_some_and(|r| r.trigger_idx == self.pos && !r.semantic)
        {
            let r = self.register_ref.take().expect("checked");
            deferred_error = Some((r.msg, r.offset));
        }
        Ok(CreateView {
            if_not_exists,
            schema,
            name,
            columns,
            select,
            deferred_error,
        })
    }

    fn create_virtual_table(&mut self) -> Result<CreateVirtualTable> {
        cov!();
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        self.expect_kw("using")?;
        let module = self.ident()?;
        // sqlite3VtabBeginParse runs from the reduction the next token
        // triggers: an error in the rest of the statement is deferred past
        // its checks.
        let trigger = self.pos;
        let reg_before = self.register_ref.is_some();
        let rest = self.vtab_arg_list().and_then(|args| {
            if self.at_end() || self.check(&Token::Semicolon) {
                Ok(args)
            } else {
                Err(self.err("expected ';' or end of input after statement"))
            }
        });
        let (args, deferred_error) = match rest {
            Ok(args) => (args, self.take_tail_reduce_error(reg_before)),
            Err(e) => (
                Vec::new(),
                Some(self.defer_tail_error(e, trigger, reg_before)?),
            ),
        };
        Ok(CreateVirtualTable {
            if_not_exists,
            schema,
            name,
            module,
            args,
            deferred_error,
        })
    }

    /// The `( vtabarglist )` of [`Parser::create_virtual_table`], if any.
    fn vtab_arg_list(&mut self) -> Result<Vec<String>> {
        let mut args = Vec::new();
        if self.eat(&Token::LParen) {
            // SQLite passes the module arguments to the module verbatim; we don't
            // evaluate them as expressions. Capture each comma-separated argument
            // as a string, reassembling the raw token text. A bare comma at depth
            // zero separates arguments; nested parentheses are kept within an arg.
            // An empty argument is dropped (`addArgumentToVtab` adds only
            // one that has a token).
            loop {
                let arg = self.vtab_arg()?;
                if !arg.is_empty() {
                    args.push(arg);
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
        }
        Ok(args)
    }

    /// Capture one module argument of a `CREATE VIRTUAL TABLE … USING m(…)` list
    /// **verbatim from the source**, stopping at a top-level comma or the closing
    /// paren. SQLite passes each argument to the module's `xConnect` exactly as
    /// written (quotes, punctuation, and interior spacing intact); reassembling it
    /// from tokens would lose the quoting that distinguishes a quoted identifier
    /// containing spaces (`"min x"`, a single column name) from a name-plus-type
    /// (`minx REAL`). Slicing the original source between the argument's first and
    /// last token preserves it, so the module (e.g. `rtree_col_name`) can strip
    /// the quotes itself, matching sqlite's `rtreeInit`/fts5 config parsing.
    fn vtab_arg(&mut self) -> Result<String> {
        let start = self
            .tokens
            .get(self.pos)
            .map(|s| s.start)
            .ok_or_else(|| self.err("unterminated virtual-table argument list"))?;
        let mut end = start;
        let mut depth = 0usize;
        loop {
            match self.peek() {
                None => return Err(self.err("unterminated virtual-table argument list")),
                Some(Token::RParen) if depth == 0 => break,
                Some(Token::Comma) if depth == 0 => break,
                Some(_) => {}
            }
            // Extend the span to just past this token before consuming it.
            if let Some(s) = self.tokens.get(self.pos) {
                end = s.end;
            }
            match self.advance().expect("peeked") {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        Ok(String::from(
            self.source.get(start..end).unwrap_or("").trim(),
        ))
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        if self.eat_kw("if") {
            self.expect_kw("not")?;
            self.expect_kw("exists")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn create_table(&mut self) -> Result<CreateTable> {
        cov!();
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        // sqlite3StartTable runs from the reduction the next token (`(` or
        // `AS`) triggers: an error in the rest of the statement is deferred
        // past its checks.
        let trigger = self.pos;
        let reg_before = self.register_ref.is_some();
        self.soft_reduce = None;
        self.ct_action_err = None;
        self.ct_partial = None;
        self.ct_col_ends.clear();
        self.ct_tcons_ends.clear();
        // The originals move into the statement (the rename map knows them
        // by address); the copies only name a statement that failed.
        let (schema_copy, name_copy) = (schema.clone(), name.clone());
        // Trailing tokens after a complete definition are a syntax error
        // of the statement's tail too.
        let rest = self
            .create_table_rest(if_not_exists, schema, name)
            .and_then(|ct| {
                if self.at_end() || self.check(&Token::Semicolon) {
                    Ok(ct)
                } else {
                    Err(self.err("expected ';' or end of input after statement"))
                }
            });
        // A table action's error stops the parse unless a reduce error
        // came first.
        let action = self.ct_action_err.take().filter(|(_, at)| {
            !reg_before
                && self
                    .register_ref
                    .as_ref()
                    .is_none_or(|r| *at <= r.trigger_idx)
        });
        match rest {
            Ok(mut ct) => {
                if let Some((m, at)) = action {
                    if !self.defer_tail {
                        self.register_ref = Some(RegisterRef {
                            msg: m,
                            offset: None,
                            trigger_idx: at,
                            null_expr: false,
                            semantic: false,
                        });
                        return Ok(ct);
                    }
                    // What an existing table's IF NOT EXISTS reports.
                    ct.deferred_error = self.take_tail_reduce_error(reg_before);
                    ct.table_action_error = Some((m, None));
                    self.ct_truncate(
                        &mut ct.columns,
                        &mut ct.constraints,
                        &mut ct.key_collations,
                        at,
                    );
                    return Ok(ct);
                }
                let limit = self.register_ref.as_ref().map(|r| r.trigger_idx);
                ct.deferred_error = self.take_tail_reduce_error(reg_before);
                if ct.deferred_error.is_some() {
                    // Only the parse actions before the erroring one ran.
                    self.ct_truncate(
                        &mut ct.columns,
                        &mut ct.constraints,
                        &mut ct.key_collations,
                        limit.unwrap_or(0),
                    );
                }
                Ok(ct)
            }
            Err(e) => {
                // A parse-action error ahead of the syntax error stopped
                // SQLite there (unless an earlier one did).
                let e_off = match &e {
                    Error::ParseAt(_, o) => Some(*o),
                    Error::Parse(m) if m == "incomplete input" => Some(self.source.len()),
                    _ => None,
                };
                // A DEFAULT's error, unless a constraint's came first.
                let soft = self
                    .soft_reduce
                    .take()
                    .filter(|(_, at)| action.as_ref().is_none_or(|(_, b)| at <= b));
                let soft = soft.filter(|(_, at)| {
                    e_off.is_some_and(|o| self.tokens.get(*at).is_some_and(|t| t.start < o))
                        && self
                            .register_ref
                            .as_ref()
                            .is_none_or(|r| reg_before || r.trigger_idx > *at)
                });
                if let Some((m, _)) = soft
                    && self.defer_tail
                {
                    // An existing table's IF NOT EXISTS: the actions do
                    // nothing, and the parse goes on to the error.
                    let exists = self.defer_tail_error(e, trigger, reg_before)?;
                    self.register_ref = None;
                    self.pos = self.tokens.len();
                    return Ok(CreateTable {
                        if_not_exists,
                        name: name_copy,
                        schema: schema_copy,
                        deferred_error: Some(exists),
                        table_action_error: Some((m, None)),
                        ..Default::default()
                    });
                }
                // The token that stopped the parse: a reduce-time error's
                // lookahead, or the erroneous token.
                let e_idx = e_off.and_then(|o| self.tokens.iter().position(|t| t.start >= o));
                let limit = match self.register_ref.as_ref().filter(|_| !reg_before) {
                    Some(r) => Some(r.trigger_idx),
                    None => e_idx,
                };
                // A constraint's error ahead of the syntax error.
                let action = action.filter(|(_, at)| {
                    e_off.is_some_and(|o| self.tokens.get(*at).is_some_and(|t| t.start < o))
                });
                let limit = match &action {
                    Some((_, at)) => Some(limit.map_or(*at, |l| l.min(*at))),
                    None => limit,
                };
                let d = match action {
                    Some((m, _)) if !self.defer_tail => {
                        self.register_ref = None;
                        return Err(Error::Parse(m));
                    }
                    _ => self.defer_tail_error(e, trigger, reg_before)?,
                };
                // The columns and constraints parsed before the error: the
                // compiler raises their parse actions' errors first (those
                // the token that stopped the parse would have reduced never
                // ran).
                let (mut columns, mut constraints, mut key_collations) =
                    self.ct_partial.take().unwrap_or_default();
                self.ct_truncate(
                    &mut columns,
                    &mut constraints,
                    &mut key_collations,
                    limit.unwrap_or(usize::MAX),
                );
                Ok(CreateTable {
                    if_not_exists,
                    name: name_copy,
                    schema: schema_copy,
                    columns,
                    constraints,
                    key_collations,
                    deferred_error: Some(d),
                    table_action_error: action.map(|(m, _)| (m, None)),
                    ..Default::default()
                })
            }
        }
    }

    /// Drop the CREATE TABLE columns, column constraints and table
    /// constraints whose reduction comes at or after the token at index
    /// `limit` (see [`ct_col_ends`](Self::ct_col_ends)).
    fn ct_truncate(
        &self,
        columns: &mut Vec<ColumnDef>,
        constraints: &mut Vec<TableConstraint>,
        key_collations: &mut Vec<Vec<Option<String>>>,
        limit: usize,
    ) {
        let mut keep = 0;
        for (i, c) in columns.iter_mut().enumerate() {
            let ends = self.ct_col_ends.get(i).map_or(&[][..], Vec::as_slice);
            if ends.first().is_none_or(|&e| e >= limit) {
                break;
            }
            let n = ends[1..].iter().take_while(|&&e| e < limit).count();
            // (A `PRIMARY KEY(x AUTOINCREMENT)` table constraint lands on its
            // column, past the column's own ends.)
            if n < ends.len() - 1 {
                c.constraints.truncate(n);
            }
            keep = i + 1;
        }
        columns.truncate(keep);
        let n = self
            .ct_tcons_ends
            .iter()
            .take_while(|&&e| e < limit)
            .count();
        constraints.truncate(n);
        key_collations.truncate(n);
    }

    /// A reduce-time error recorded since `reg_before` (whether one was
    /// recorded before the tail of the statement began), moved out of the
    /// statement-level slot.
    fn take_tail_reduce_error(&mut self, reg_before: bool) -> Option<(String, Option<usize>)> {
        if reg_before || !self.defer_tail {
            return None;
        }
        self.register_ref.take().map(|r| (r.msg, r.offset))
    }

    /// The error `e` of a statement's tail that SQLite reports only after a
    /// schema check run by the reduction the token at `trigger` triggers:
    /// as `(message, offset)`, with the rest of the input consumed — unless
    /// the error is at that very token (then the syntax error wins) or is
    /// not a parse error.
    fn defer_tail_error(
        &mut self,
        e: Error,
        trigger: usize,
        reg_before: bool,
    ) -> Result<(String, Option<usize>)> {
        let mut reduced = false;
        let e = if !reg_before && self.register_ref.is_some() {
            let r = self.apply_register_ref(Err(e)).expect_err("an error");
            self.register_ref = None;
            reduced = true;
            r
        } else {
            e
        };
        let at_trigger = match (&e, self.tokens.get(trigger)) {
            (Error::ParseAt(_, o), Some(t)) => *o == t.start,
            (Error::Parse(_), None) => true,
            _ => false,
        };
        if at_trigger || self.in_trigger_body || !self.defer_tail {
            return Err(e);
        }
        // A located error, or the end of an unterminated statement
        // ("incomplete input": sqlite3RunParser feeds a final `;`, which
        // triggers the same reduction first).
        let d = match e {
            Error::ParseAt(m, o) => (m, Some(o)),
            // (Or a reduction's error, raised without a position.)
            Error::Parse(m) if m == "incomplete input" || reduced => (m, None),
            e => return Err(e),
        };
        self.pos = self.tokens.len();
        Ok(d)
    }

    /// [`create_table`](Self::create_table) past the table name.
    fn create_table_rest(
        &mut self,
        if_not_exists: bool,
        schema: Option<String>,
        name: String,
    ) -> Result<CreateTable> {
        cov!();
        // `CREATE TABLE name AS SELECT …`.
        if self.eat_kw("as") {
            let select = self.select_boxed()?;
            return Ok(CreateTable {
                if_not_exists,
                name,
                schema,
                as_select: Some(select),
                ..Default::default()
            });
        }
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut key_collations: Vec<Vec<Option<String>>> = Vec::new();
        let mut seen_constraint = false;
        loop {
            // SQLite requires the list to begin with a column definition: a table
            // constraint may only follow at least one column, so a leading
            // constraint keyword (`CREATE TABLE t(check(…))`) is a `near "KW"`
            // syntax error rather than a constraint-only table.
            if self.starts_table_constraint() && !columns.is_empty() {
                seen_constraint = true;
                self.pk_autoinc = false;
                self.pk_list_err = None;
                self.key_colls.clear();
                let tc = match self.table_constraint() {
                    Ok(tc) => tc,
                    Err(e) => {
                        self.ct_partial = Some((columns, constraints, key_collations));
                        return Err(e);
                    }
                };
                // One entry per term of a PRIMARY KEY / UNIQUE sortlist.
                let colls = core::mem::take(&mut self.key_colls);
                let mut list_err = self.pk_list_err.take();
                let is_unique = matches!(tc, Some(TableConstraint::Unique(..)));
                match tc {
                    Some(TableConstraint::PrimaryKey(cols, oc)) if self.pk_autoinc => {
                        // `PRIMARY KEY(x AUTOINCREMENT)` (sqlite3AddPrimaryKey):
                        // only a single INTEGER column (its sort order does
                        // not matter here), which is then the rowid alias.
                        let col = match cols.as_slice() {
                            [(name, _)] if colls.len() == 1 => {
                                columns.iter_mut().find(|c: &&mut ColumnDef| {
                                    c.name.eq_ignore_ascii_case(name)
                                        && c.type_name
                                            .as_deref()
                                            .is_some_and(|t| t.eq_ignore_ascii_case("integer"))
                                })
                            }
                            _ => None,
                        };
                        match col {
                            Some(c) => c.constraints.push(ColumnConstraint::PrimaryKey {
                                descending: false,
                                autoincrement: true,
                                on_conflict: oc,
                            }),
                            None => {
                                // Raised instead of sqlite3CreateIndex's
                                // errors (it is not called).
                                list_err = Some(String::from(
                                    "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY",
                                ));
                            }
                        }
                    }
                    Some(tc) => {
                        if matches!(
                            tc,
                            TableConstraint::PrimaryKey(..) | TableConstraint::Unique(..)
                        ) && colls.iter().any(Option::is_some)
                        {
                            key_collations.resize(constraints.len(), Vec::new());
                            key_collations.push(colls);
                        }
                        constraints.push(tc);
                        self.ct_tcons_ends.push(self.pos);
                    }
                    None => {}
                }
                if let Some(msg) = list_err {
                    // UNIQUE's sqlite3HasExplicitNulls runs before
                    // sqlite3CreateIndex looks for the new table.
                    if is_unique && msg.starts_with("unsupported use of NULLS") {
                        self.defer_reduce_error(msg, None, self.pos);
                    } else if self.ct_action_err.is_none() {
                        self.ct_action_err = Some((msg, self.pos));
                    }
                }
                // `conslist ::= conslist tconscomma tcons`: the comma between
                // table constraints is optional.
                if self.starts_table_constraint() {
                    continue;
                }
            } else if seen_constraint {
                // Once a table constraint appears every following item must also be
                // one: a column definition after a constraint (`CREATE TABLE t(a,
                // CHECK(a>0), b)`) is a `near "<col>": syntax error` in SQLite.
                let e = self.err("column definition after a table constraint");
                self.ct_partial = Some((columns, constraints, key_collations));
                return Err(e);
            } else {
                self.col_partial = None;
                self.ct_col_ends.push(Vec::new());
                match self.column_def() {
                    Ok(c) => columns.push(c),
                    Err(e) => {
                        columns.extend(self.col_partial.take());
                        self.ct_partial = Some((columns, constraints, key_collations));
                        return Err(e);
                    }
                }
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        if let Err(e) = self.expect(&Token::RParen) {
            self.ct_partial = Some((columns, constraints, key_collations));
            return Err(e);
        }
        // Table options after the column list: a possibly-empty, comma-separated
        // list of `WITHOUT ROWID` and/or `STRICT`, in any order. SQLite reports
        // any *other* name in option position (a bare word, a quoted identifier,
        // or a string literal) as `unknown table option: NAME` — rendered
        // verbatim, including quotes — while a non-name token there is a plain
        // `near "TOKEN"` syntax error left to the caller. The unknown name is
        // recorded rather than rejected here so the executor can apply SQLite's
        // check order (the STRICT datatype check wins; see `exec_create_table`).
        // (A syntax error in the options, or after them, comes after the
        // parse actions of every column and constraint.)
        self.ct_partial = Some((columns.clone(), constraints.clone(), key_collations.clone()));
        let mut without_rowid = false;
        let mut strict = false;
        let mut bad_table_option = None;
        // `table_option_set ::= table_option_set COMMA table_option` with an
        // empty set: a leading comma is allowed, and every comma must be
        // followed by an option.
        let mut need_option = self.eat(&Token::Comma);
        loop {
            // The first unrecognized option wins: once recorded, the rest of the
            // list is still consumed (so the statement parses to a clean end) but
            // sets no further flags — matching SQLite, where `FOO, STRICT`
            // reports the bad `FOO` and never enters STRICT mode.
            let ok = bad_table_option.is_none();
            if self.eat_kw("without") {
                // The partner name must be ROWID; anything else is unknown.
                if self.eat_kw("rowid") {
                    without_rowid |= ok;
                } else if let Some(name) = self.option_name() {
                    if ok {
                        bad_table_option = Some(name);
                    }
                } else {
                    return Err(self.err("expected ROWID"));
                }
            } else if self.eat_kw("strict") {
                strict |= ok;
            } else if let Some(name) = self.option_name() {
                if ok {
                    bad_table_option = Some(name);
                }
            } else if need_option {
                return Err(self.syntax_error(self.pos));
            } else {
                break;
            }
            if bad_table_option.is_some() {
                // A token that cannot follow an option is a syntax error at
                // that token, which replaces the reduction's error.
                if !self.at_end() && !self.check(&Token::Semicolon) && !self.check(&Token::Comma) {
                    return Err(self.syntax_error(self.pos));
                }
                // The `table_option` reduction raised "unknown table
                // option": SQLite parses no further.
                while !self.at_end() && !self.check(&Token::Semicolon) {
                    self.pos += 1;
                }
                break;
            }
            need_option = self.eat(&Token::Comma);
            if !need_option {
                break;
            }
            // A comma must be followed by another option; at end-of-input the
            // statement is an incomplete prefix (matches SQLite).
            if self.at_end() {
                return Err(Error::Parse("incomplete input".into()));
            }
        }
        Ok(CreateTable {
            if_not_exists,
            name,
            schema,
            columns,
            constraints,
            without_rowid,
            strict,
            bad_table_option,
            as_select: None,
            deferred_error: None,
            key_collations,
            table_action_error: None,
        })
    }

    fn column_def(&mut self) -> Result<ColumnDef> {
        cov!();
        // `columnname ::= nm typetoken` and `nm` includes a STRING: FTS3
        // declares its `%_content` columns as `'c0a'`.
        let name = if let Some(Token::Str(s)) = self.peek() {
            let s = s.clone();
            self.advance();
            self.rename_map(&s, self.pos - 1);
            s
        } else {
            self.ident()?
        };
        // Optional type name: one or more bare words, optionally with (n[,m]).
        let mut type_name = None;
        let mut custom_type = false;
        // GENERATED / ALWAYS fall back to type words here (the column
        // constraint they would start comes after the type).
        if self.at_ids() {
            // Capture the type's verbatim source span — including any
            // `(length[, scale])` — so `VARCHAR(10)` / `DECIMAL(4,2)` keep
            // their parameters, as SQLite reports them in table_info. A quoted
            // type name (`"weird type"`) is accepted too.
            let start = self.tokens.get(self.pos).map(|s| s.start);
            // `typename ::= ids+`, then `[LP signed [COMMA signed] RP]`.
            self.advance(); // first type word
            while self.at_ids() {
                self.advance();
            }
            let had_paren = self.eat(&Token::LParen);
            if had_paren {
                self.type_size()?;
            }
            // The verbatim span; a quoted type is dequoted below.
            type_name = match (start, self.tokens.get(self.pos - 1)) {
                (Some(s), Some(last)) if s <= last.end && last.end <= self.source.len() => {
                    Some(String::from(self.source[s..last.end].trim()))
                }
                _ => None,
            };
            // sqlite3AddColumn: a type ending in "GENERATED ALWAYS" (16 or
            // more bytes) loses those words, the start of `GENERATED ALWAYS
            // AS (…)`.
            type_name = type_name.and_then(|t| {
                let mut t = t.as_str();
                let ends = |t: &str, w: &str| {
                    t.len() >= w.len() && t[t.len() - w.len()..].eq_ignore_ascii_case(w)
                };
                if t.len() >= 16 && ends(t, "always") {
                    t = t[..t.len() - 6].trim_end();
                    if t.len() >= 9 && ends(t, "generated") {
                        t = t[..t.len() - 9].trim_end();
                    }
                }
                // sqlite3Dequote(zType): a type that starts with a quote is
                // the quoted text only (`'x' (5)` is `x`).
                custom_type = !t.is_empty() && !is_std_type_token(t);
                (!t.is_empty()).then(|| dequote_type(t))
            });
        }
        let mut constraints = Vec::new();
        // A `CONSTRAINT <name>` prefix names the constraint that follows; SQLite
        // uses it in a CHECK violation message. Carried to the next kind.
        let mut pending_name: Option<String> = None;
        loop {
            // The parse actions so far (sqlite3AddColumn and each
            // constraint's), for a syntax error further on.
            let n_before = self.col_partial.as_ref().map(|c| c.constraints.len());
            if n_before != Some(constraints.len())
                && let Some(ends) = self.ct_col_ends.last_mut()
            {
                ends.push(self.pos);
            }
            self.col_partial = Some(ColumnDef {
                name: name.clone(),
                type_name: type_name.clone(),
                constraints: constraints.clone(),
                custom_type,
            });
            if self.eat_kw("constraint") {
                pending_name = Some(self.ident()?);
                continue;
            }
            let cname = pending_name.take();
            if self.eat_kw("primary") {
                self.expect_kw("key")?;
                let descending = if self.eat_kw("desc") {
                    true
                } else {
                    let _ = self.eat_kw("asc");
                    false
                };
                let on_conflict = self.eat_conflict_clause()?;
                let autoincrement = self.eat_kw("autoincrement");
                constraints.push(ColumnConstraint::PrimaryKey {
                    descending,
                    autoincrement,
                    on_conflict,
                });
            } else if self.check_kw("not")
                && matches!(self.tokens.get(self.pos + 1).map(|s| &s.token),
                    Some(Token::Word(w)) if w.eq_ignore_ascii_case("deferrable"))
                || self.check_kw("deferrable")
            {
                // `defer_subclause` as a column constraint: it applies to the
                // column's last REFERENCES (`sqlite3DeferForeignKey`).
                let not = self.eat_kw("not");
                self.expect_kw("deferrable")?;
                let mut deferred = false;
                if self.eat_kw("initially") {
                    deferred = self.eat_kw("deferred");
                    if !deferred {
                        self.expect_kw("immediate")?;
                    }
                }
                if let Some(ColumnConstraint::References(fk)) = constraints
                    .iter_mut()
                    .rev()
                    .find(|c| matches!(c, ColumnConstraint::References(_)))
                {
                    fk.initially_deferred = deferred && !not;
                }
            } else if self.eat_kw("not") {
                self.expect_kw("null")?;
                let on_conflict = self.eat_conflict_clause()?;
                constraints.push(ColumnConstraint::NotNull(on_conflict));
            } else if self.eat_kw("null") {
                // A bare NULL (explicitly nullable): no constraint to record
                // (`NULL onconf`).
                self.eat_conflict_clause()?;
            } else if self.eat_kw("unique") {
                let on_conflict = self.eat_conflict_clause()?;
                constraints.push(ColumnConstraint::Unique(on_conflict));
            } else if self.eat_kw("default") {
                // Capture the value's verbatim source text (what SQLite reproduces in
                // `table_info.dflt_value`): the inner text for a parenthesized
                // `DEFAULT ( expr )` (outer parens stripped), else the literal as
                // written (`0x1F`, `-1.5e3`, `CURRENT_TIMESTAMP`, …).
                let (e, text) = if self.check(&Token::LParen) {
                    self.expect(&Token::LParen)?;
                    let inner_start = self.tokens.get(self.pos).map(|s| s.start);
                    // Not coded at CREATE: drop a "hex literal too big" the
                    // expression records (raised when an INSERT codes it).
                    let hex_err = self.hex_err.take();
                    let e = self.expr()?;
                    self.hex_err = hex_err;
                    let text = self.span_text(inner_start);
                    self.expect(&Token::RParen)?;
                    (e, text)
                } else {
                    let start = self.tokens.get(self.pos).map(|s| s.start);
                    let e = self.default_literal()?;
                    (e, self.span_text(start))
                };
                // sqlite3AddDefaultValue, from the reduction at the next
                // token: the compiler raises it for a statement that parses
                // (once the table is known to be new); it also outranks a
                // later syntax error.
                if self.soft_reduce.is_none() && !crate::vm::schema::default_is_constant(&e) {
                    let msg = alloc::format!("default value of column [{name}] is not constant");
                    self.soft_reduce = Some((msg, self.pos));
                }
                constraints.push(ColumnConstraint::Default(e, text));
            } else if self.eat_kw("collate") {
                constraints.push(ColumnConstraint::Collate(self.ids()?));
            } else if self.eat_kw("check") {
                self.expect(&Token::LParen)?;
                let start = self.tokens.get(self.pos).map(|s| s.start);
                let e = self.expr()?;
                let label = cname.or_else(|| self.span_text(start));
                self.expect(&Token::RParen)?;
                constraints.push(ColumnConstraint::Check(e, label));
            } else if self.eat_kw("references") {
                let fk = self.parse_fk_clause(alloc::vec![name.clone()])?;
                constraints.push(ColumnConstraint::References(fk));
            } else if self.eat_kw("generated") {
                // `ccons ::= GENERATED ALWAYS AS generated`.
                self.expect_kw("always")?;
                self.expect_kw("as")?;
                constraints.push(self.generated_column()?);
            } else if self.eat_kw("as") {
                constraints.push(self.generated_column()?);
            } else {
                break;
            }
        }
        self.col_partial = None;
        Ok(ColumnDef {
            name,
            type_name,
            constraints,
            custom_type,
        })
    }

    /// Parse the tail of a generated-column clause, after `AS`:
    /// `(expr) [STORED|VIRTUAL]`.
    fn generated_column(&mut self) -> Result<ColumnConstraint> {
        cov!();
        self.expect(&Token::LParen)?;
        let expr = self.expr()?;
        self.expect(&Token::RParen)?;
        let stored = if self.eat_kw("stored") {
            true
        } else {
            let _ = self.eat_kw("virtual");
            false
        };
        Ok(ColumnConstraint::Generated { expr, stored })
    }

    /// Whether the next item in a `CREATE TABLE` body is a table constraint
    /// (rather than a column definition).
    fn starts_table_constraint(&self) -> bool {
        self.check_kw("constraint")
            || self.check_kw("primary")
            || self.check_kw("unique")
            || self.check_kw("check")
            || self.check_kw("foreign")
    }

    /// The source text from the token at index `first` through the last
    /// token consumed.
    fn span_from(&self, first: usize) -> String {
        match (
            self.tokens.get(first),
            self.pos.checked_sub(1).and_then(|i| self.tokens.get(i)),
        ) {
            (Some(a), Some(b)) if a.start <= b.end => String::from(&self.source[a.start..b.end]),
            _ => String::new(),
        }
    }

    /// The verbatim source text from byte offset `start` up to the end of the
    /// most recently consumed token — used to capture a CHECK expression's text
    /// exactly as written (SQLite reports it in the violation message).
    fn span_text(&self, start: Option<usize>) -> Option<String> {
        match (
            start,
            self.pos.checked_sub(1).and_then(|i| self.tokens.get(i)),
        ) {
            (Some(s), Some(last)) if last.end <= self.source.len() && s <= last.end => {
                Some(String::from(&self.source[s..last.end]))
            }
            _ => None,
        }
    }

    /// Parse one table constraint, returning `None` for kinds we accept but do
    /// not yet model (`CHECK`, `FOREIGN KEY`).
    fn table_constraint(&mut self) -> Result<Option<TableConstraint>> {
        cov!();
        // `CONSTRAINT <name>` names the constraint; SQLite uses the name in a
        // CHECK violation message (`CHECK constraint failed: <name>`).
        let name = if self.eat_kw("constraint") {
            Some(self.ident()?)
        } else {
            None
        };
        // `tcons ::= CONSTRAINT nm` stands alone too.
        if name.is_some()
            && !(self.check_kw("primary")
                || self.check_kw("unique")
                || self.check_kw("check")
                || self.check_kw("foreign"))
        {
            return Ok(None);
        }
        if self.eat_kw("primary") {
            self.expect_kw("key")?;
            let cols = self.paren_columns_dir()?;
            let oc = self.eat_conflict_clause()?;
            Ok(Some(TableConstraint::PrimaryKey(cols, oc)))
        } else if self.eat_kw("unique") {
            let at = self.pos;
            let cols = self.paren_columns_dir()?;
            if self.pk_autoinc {
                // `UNIQUE ( sortlist )` takes no AUTOINCREMENT.
                self.pk_autoinc = false;
                let i = (at..self.pos)
                    .rfind(|&i| matches!(&self.tokens[i].token, Token::Word(w) if w.eq_ignore_ascii_case("autoincrement")))
                    .unwrap_or(self.pos);
                return Err(self.syntax_error(i));
            }
            let oc = self.eat_conflict_clause()?;
            Ok(Some(TableConstraint::Unique(cols, oc)))
        } else if self.eat_kw("check") {
            self.expect(&Token::LParen)?;
            let start = self.tokens.get(self.pos).map(|s| s.start);
            let e = self.expr()?;
            // The label is the constraint name if given, else the verbatim expr.
            let label = name.or_else(|| self.span_text(start));
            self.expect(&Token::RParen)?;
            // `tcons ::= CHECK LP expr RP onconf` (the conflict clause is
            // parsed and ignored).
            self.eat_conflict_clause()?;
            Ok(Some(TableConstraint::Check(e, label)))
        } else if self.eat_kw("foreign") {
            self.expect_kw("key")?;
            let columns = self.paren_columns()?;
            self.expect_kw("references")?;
            let fk = self.parse_fk_clause(columns)?;
            Ok(Some(TableConstraint::ForeignKey(fk)))
        } else {
            Err(self.err("expected a table constraint"))
        }
    }

    /// Parse an optional `ON CONFLICT <action>` clause, returning the action (or
    /// `Abort`, the default, when absent).
    fn eat_conflict_clause(&mut self) -> Result<OnConflict> {
        cov!();
        // `onconf ::= ON CONFLICT resolvetype`.
        if self.eat_kw("on") {
            self.expect_kw("conflict")?;
            let action = if self.eat_kw("replace") {
                OnConflict::Replace
            } else if self.eat_kw("ignore") {
                OnConflict::Ignore
            } else if self.eat_kw("fail") {
                OnConflict::Fail
            } else if self.eat_kw("rollback") {
                OnConflict::Rollback
            } else {
                self.expect_kw("abort")?;
                OnConflict::Abort
            };
            return Ok(action);
        }
        Ok(OnConflict::Abort)
    }

    /// Parse the tail of a `REFERENCES` clause (target table, optional parent
    /// columns, and `ON DELETE/UPDATE …` / `MATCH …` / `DEFERRABLE …` actions)
    /// into a [`ForeignKey`], given the child `columns`.
    fn parse_fk_clause(&mut self, columns: Vec<String>) -> Result<ForeignKey> {
        cov!();
        let ref_table = self.ident()?;
        let ref_columns = if self.check(&Token::LParen) {
            self.paren_columns()?
        } else {
            Vec::new()
        };
        let mut on_delete = FkAction::default();
        let mut on_update = FkAction::default();
        let mut initially_deferred = false;
        // `refargs`: `MATCH nm` and `ON INSERT|DELETE|UPDATE refact`.
        loop {
            if self.eat_kw("on") {
                let which = if self.eat_kw("insert") {
                    0
                } else if self.eat_kw("delete") {
                    1
                } else {
                    self.expect_kw("update")?;
                    2
                };
                // `refact ::= SET NULL | SET DEFAULT | CASCADE | RESTRICT |
                // NO ACTION`.
                let action = if self.eat_kw("set") {
                    if self.eat_kw("null") {
                        FkAction::SetNull
                    } else {
                        self.expect_kw("default")?;
                        FkAction::SetDefault
                    }
                } else if self.eat_kw("cascade") {
                    FkAction::Cascade
                } else if self.eat_kw("restrict") {
                    FkAction::Restrict
                } else {
                    self.expect_kw("no")?;
                    self.expect_kw("action")?;
                    FkAction::NoAction
                };
                match which {
                    1 => on_delete = action,
                    2 => on_update = action,
                    // `ON INSERT` is parsed and ignored (parse.y).
                    _ => {}
                }
            } else if self.eat_kw("match") {
                let _ = self.ident()?;
            } else {
                break;
            }
        }
        // `defer_subclause`: `[NOT] DEFERRABLE [INITIALLY DEFERRED|IMMEDIATE]`.
        if self.check_kw("deferrable")
            || (self.check_kw("not")
                && matches!(self.tokens.get(self.pos + 1).map(|s| &s.token),
                    Some(Token::Word(w)) if w.eq_ignore_ascii_case("deferrable")))
        {
            let not = self.eat_kw("not");
            self.expect_kw("deferrable")?;
            if self.eat_kw("initially") {
                let deferred = self.eat_kw("deferred");
                if !deferred {
                    self.expect_kw("immediate")?;
                }
                // Only `DEFERRABLE INITIALLY DEFERRED` defers the check.
                initially_deferred = deferred && !not;
            }
        }
        Ok(ForeignKey {
            columns,
            ref_table,
            ref_columns,
            on_delete,
            on_update,
            initially_deferred,
        })
    }

    /// A parenthesized column list, tolerating per-column `COLLATE`/`ASC`/`DESC`.
    /// parse.y's `LP eidlist RP`: names, each with an optional `COLLATE`
    /// and sort order — which `parserAddExprIdListTerm` rejects (outside
    /// schema text) with `syntax error after column name "X"`, raised from
    /// the term's reduction.
    fn paren_columns(&mut self) -> Result<Vec<String>> {
        self.expect(&Token::LParen)?;
        let mut names = Vec::new();
        loop {
            let at = self.pos;
            names.push(self.ident()?);
            let mut decorated = false;
            if self.eat_kw("collate") {
                let _ = self.ids()?;
                decorated = true;
            }
            decorated |= self.eat_kw("asc") || self.eat_kw("desc");
            if decorated && !self.schema_text {
                let s = &self.tokens[at];
                let msg = alloc::format!(
                    "syntax error after column name \"{}\"",
                    &self.source[s.start..s.end]
                );
                self.defer_reduce_error(msg, None, self.pos);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(names)
    }

    /// Like [`paren_columns`](Self::paren_columns) but keeps each column's
    /// `ASC`/`DESC` direction as `(name, descending)`. Used for a table-level
    /// `PRIMARY KEY`, whose per-column direction orders a `WITHOUT ROWID`
    /// table's clustered b-tree.
    ///
    /// parse.y gives these a `sortlist`: a term that is not a column name
    /// (`expressions prohibited in PRIMARY KEY and UNIQUE constraints`) or
    /// that has `NULLS FIRST|LAST` (`unsupported use of NULLS …`) is an
    /// error of the constraint's reduction.
    fn paren_columns_dir(&mut self) -> Result<Vec<(String, bool)>> {
        self.expect(&Token::LParen)?;
        let mut cols = Vec::new();
        // sqlite3CreateIndex checks the NULLS first, then the expressions.
        let mut nulls_err: Option<String> = None;
        let mut expr_err: Option<String> = None;
        let recording = self
            .pk_expr_terms
            .as_ref()
            .is_some_and(|(t, _)| t.is_empty());
        let start = self.tokens.get(self.pos).map_or(0, |t| t.start);
        let mut terms: Vec<Expr> = Vec::new();
        // (SQLite's parser keeps no node for a parenthesized expression:
        // `((c))` and `('c' COLLATE x)` name column `c`.)
        fn unparen(mut e: Expr) -> Expr {
            while let Expr::Paren(x) = e {
                e = *x;
            }
            e
        }
        loop {
            let e = match unparen(self.expr()?) {
                Expr::Collate { expr, collation } => Expr::Collate {
                    expr: alloc::boxed::Box::new(unparen(*expr)),
                    collation,
                },
                e => e,
            };
            if recording && expr_err.is_none() {
                terms.push(match &e {
                    Expr::Collate { expr, .. } => (**expr).clone(),
                    e => e.clone(),
                });
            }
            let descending = if self.eat_kw("desc") {
                true
            } else {
                let _ = self.eat_kw("asc");
                false
            };
            if self.eat_kw("nulls") {
                let first = self.eat_kw("first");
                if !first {
                    self.expect_kw("last")?;
                }
                nulls_err.get_or_insert_with(|| {
                    alloc::format!(
                        "unsupported use of NULLS {}",
                        if first { "FIRST" } else { "LAST" }
                    )
                });
            }
            // Moved, not cloned: the name keeps its rename-map identity.
            let (base, coll) = match e {
                Expr::Collate { expr, collation } => (*expr, Some(collation)),
                e => (e, None),
            };
            self.key_colls.push(coll);
            match base {
                Expr::Column {
                    schema: None,
                    table: None,
                    column,
                    ..
                } => cols.push((column, descending)),
                Expr::Literal(Literal::Str(z), _) => cols.push((z, descending)),
                _ => {
                    expr_err.get_or_insert_with(|| {
                        String::from("expressions prohibited in PRIMARY KEY and UNIQUE constraints")
                    });
                }
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        // `PRIMARY KEY ( sortlist autoinc )` (the caller checks it).
        self.pk_autoinc = self.eat_kw("autoincrement");
        self.expect(&Token::RParen)?;
        if recording && nulls_err.is_none() && expr_err.is_some() {
            self.pk_expr_terms = Some((terms, start));
        }
        // Raised by the caller once it knows about AUTOINCREMENT (whose
        // error comes first).
        self.pk_list_err = nulls_err.or(expr_err);
        Ok(cols)
    }

    fn create_index(&mut self, unique: bool) -> Result<CreateIndex> {
        cov!();
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        self.expect_kw("on")?;
        let table = self.ident()?;
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        columns.push(self.order_term()?);
        while self.eat(&Token::Comma) {
            columns.push(self.order_term()?);
        }
        self.expect(&Token::RParen)?;
        let where_clause = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        // sqlite3CreateIndex, from the reduction at the end of the
        // statement: sqlite3HasExplicitNulls comes before its schema checks.
        if let Some(nf) = columns.iter().find_map(|t: &OrderTerm| t.nulls_first) {
            let msg = alloc::format!(
                "unsupported use of NULLS {}",
                if nf { "FIRST" } else { "LAST" }
            );
            // (It returns early once an error is recorded.)
            if self.register_ref.is_none() {
                self.defer_reduce_error(msg, None, self.pos);
            }
        }
        Ok(CreateIndex {
            unique,
            if_not_exists,
            schema,
            name,
            table,
            columns,
            where_clause,
        })
    }

    fn drop_stmt(&mut self) -> Result<Drop> {
        cov!();
        self.expect_kw("drop")?;
        let kind = if self.eat_kw("table") {
            DropKind::Table
        } else if self.eat_kw("index") {
            DropKind::Index
        } else if self.eat_kw("view") {
            DropKind::View
        } else if self.eat_kw("trigger") {
            DropKind::Trigger
        } else {
            return Err(self.err("expected TABLE/INDEX/VIEW/TRIGGER after DROP"));
        };
        let if_exists = if self.eat_kw("if") {
            self.expect_kw("exists")?;
            true
        } else {
            false
        };
        let (schema, name) = self.qualified_name()?;
        Ok(Drop {
            kind,
            if_exists,
            name,
            schema,
        })
    }

    fn alter(&mut self) -> Result<Alter> {
        cov!();
        self.expect_kw("alter")?;
        self.expect_kw("table")?;
        let (schema, table) = self.qualified_name()?;
        let mut deferred_error = None;
        let action = if self.eat_kw("rename") {
            if self.eat_kw("to") {
                AlterAction::RenameTable(self.ident()?)
            } else {
                let _ = self.eat_kw("column");
                let old = self.ident()?;
                self.expect_kw("to")?;
                // SQLite reproduces the new name in the stored schema text exactly
                // as written: a quoted identifier stays double-quoted, a bare word
                // stays bare.
                let new_quoted = matches!(self.peek(), Some(Token::Ident(_)));
                let new = self.ident()?;
                let new_text = if new_quoted {
                    crate::sql::print::ident(&new)
                } else {
                    new.clone()
                };
                AlterAction::RenameColumn { old, new, new_text }
            }
        } else if self.eat_kw("add") {
            if self.check_kw("constraint") || self.check_kw("check") {
                // `ADD [CONSTRAINT nm] CHECK LP expr RP onconf`.
                let first = self.pos;
                let name = if self.eat_kw("constraint") {
                    Some(self.ident()?)
                } else {
                    None
                };
                self.expect_kw("check")?;
                self.expect(&Token::LParen)?;
                let start = self.tokens.get(self.pos).map(|s| s.start);
                let expr = self.expr()?;
                let expr_text = self.span_text(start).unwrap_or_default();
                self.expect(&Token::RParen)?;
                self.eat_conflict_clause()?;
                let constraint_text = self.span_from(first);
                AlterAction::AddCheck {
                    name,
                    expr,
                    expr_text,
                    constraint_text,
                }
            } else {
                let _ = self.eat_kw("column");
                let start = self.tokens.get(self.pos).map(|s| s.start);
                // `alter_add ::= … ADD kwcolumn_opt nm typetoken` is reduced
                // (sqlite3AlterBeginAddColumn) at the token after the type:
                // an error of the rest is deferred past its checks.
                let (name, trigger) = self.alter_add_head();
                let reg_before = self.register_ref.is_some();
                let rest = self.column_def().and_then(|cd| {
                    if self.at_end() || self.check(&Token::Semicolon) {
                        Ok(cd)
                    } else {
                        Err(self.err("expected ';' or end of input after statement"))
                    }
                });
                match rest {
                    Ok(cd) => {
                        deferred_error = self.take_tail_reduce_error(reg_before);
                        AlterAction::AddColumn(cd, self.span_text(start))
                    }
                    Err(e) => {
                        let before = match (&e, self.tokens.get(trigger)) {
                            (Error::ParseAt(_, o), Some(t)) => *o < t.start,
                            _ => false,
                        };
                        let Some(name) = name.filter(|_| !before) else {
                            return Err(e);
                        };
                        deferred_error = Some(self.defer_tail_error(e, trigger, reg_before)?);
                        let cd = ColumnDef {
                            name,
                            type_name: None,
                            constraints: Vec::new(),
                            custom_type: false,
                        };
                        AlterAction::AddColumn(cd, None)
                    }
                }
            }
        } else if self.eat_kw("drop") {
            if self.eat_kw("constraint") {
                AlterAction::DropConstraint(self.ident()?)
            } else {
                let _ = self.eat_kw("column");
                AlterAction::DropColumn(self.ident()?)
            }
        } else if self.eat_kw("alter") {
            // `ALTER [COLUMN] nm (DROP NOT NULL | SET NOT NULL onconf)`.
            let _ = self.eat_kw("column");
            let column = self.ident()?;
            if self.eat_kw("drop") {
                self.expect_kw("not")?;
                self.expect_kw("null")?;
                AlterAction::DropNotNull(column)
            } else {
                self.expect_kw("set")?;
                let first = self.pos;
                self.expect_kw("not")?;
                self.expect_kw("null")?;
                self.eat_conflict_clause()?;
                AlterAction::SetNotNull {
                    column,
                    constraint_text: self.span_from(first),
                }
            }
        } else {
            return Err(self.err("expected RENAME, ADD, or DROP after ALTER TABLE"));
        };
        Ok(Alter {
            schema,
            table,
            action,
            deferred_error,
        })
    }

    /// The column name of `ALTER TABLE … ADD [COLUMN] nm typetoken` and the
    /// index of the token after the type (whose reduction runs
    /// sqlite3AlterBeginAddColumn), read ahead without consuming anything;
    /// no name when they do not parse.
    fn alter_add_head(&mut self) -> (Option<String>, usize) {
        let save = self.pos;
        // (Nothing read ahead goes into the rename map.)
        let rename = self.rename.take();
        let name = if let Some(Token::Str(s)) = self.peek() {
            let s = s.clone();
            self.advance();
            Some(s)
        } else {
            self.ident().ok()
        };
        let mut ok = name.is_some();
        if ok && self.at_ids() {
            self.advance();
            while self.at_ids() {
                self.advance();
            }
            if self.eat(&Token::LParen) {
                ok = self.type_size().is_ok();
            }
        }
        let trigger = self.pos;
        self.pos = save;
        self.rename = rename;
        (name.filter(|_| ok), trigger)
    }

    // ---- expressions (Pratt) ------------------------------------------------

    fn expr(&mut self) -> Result<Expr> {
        self.expr_bp(0)
    }

    /// Parse an expression onto the end of `list` — keeping the (large)
    /// expression value out of the caller's frame, which matters for the
    /// callers on the nesting path (function arguments, `IN` lists).
    #[inline(never)]
    fn push_expr(&mut self, list: &mut Vec<Expr>) -> Result<()> {
        let e = self.expr()?;
        list.push(e);
        Ok(())
    }

    /// Parse an expression whose operators all bind at least as tightly as
    /// `min_bp`, leaving its SQLite height in [`Parser::last_h`].
    ///
    /// Prefix operators, parentheses and binary-operator chains — the
    /// constructs that can nest thousands deep within SQLite's limits — are
    /// handled iteratively with an explicit stack of suspended [`Frame`]s, so
    /// they cost no native stack. Only the other constructs (function calls,
    /// `CASE`, `CAST`, `IN`, `BETWEEN`, `LIKE`, subqueries) recurse, and their
    /// nesting is bounded by the emulated parser-stack limit.
    fn expr_bp(&mut self, min_bp: u8) -> Result<Expr> {
        crate::util::stack::check()?;
        let base = self.depth.get();
        // Restores the emulated parser-stack depth on every exit path.
        let _restore = DepthGuard {
            depth: alloc::rc::Rc::clone(&self.depth),
            prev: base,
        };
        let mut stack: Vec<Frame> = Vec::new();
        let mut cur_min = min_bp;
        loop {
            if self.push_prefix(&mut stack, &mut cur_min)? {
                continue;
            }
            if let Some(e) = self.operand_primary(&mut stack, &mut cur_min)? {
                return Ok(e);
            }
        }
    }

    /// An operand position of [`Parser::expr_bp`] holding a primary
    /// expression: parse it and run [`Parser::expr_reduce`]. Returns the
    /// finished expression once the whole one is complete.
    #[inline(never)]
    fn operand_primary(
        &mut self,
        stack: &mut Vec<Frame>,
        cur_min: &mut u8,
    ) -> Result<Option<Expr>> {
        let left = self.primary()?;
        self.expr_reduce(stack, cur_min, left)
    }

    /// At an operand position of [`Parser::expr_bp`], push a prefix operator
    /// or open parenthesis as a suspended frame. Returns whether one was
    /// pushed. Out of line (and off the native recursion path, which runs
    /// through [`Parser::operand_primary`]) so the frames on that path stay
    /// small.
    #[inline(never)]
    fn push_prefix(&mut self, stack: &mut Vec<Frame>, cur_min: &mut u8) -> Result<bool> {
        cov!();
        {
            let (pending, cost, bp) = match self.peek() {
                // `-9223372036854775808` (possibly after whitespace) is exactly
                // i64::MIN — `primary` folds it into an integer literal.
                Some(Token::Minus)
                    if matches!(
                        self.tokens.get(self.pos + 1).map(|s| &s.token),
                        Some(Token::Int2Pow63)
                    ) =>
                {
                    return Ok(false);
                }
                Some(Token::Minus) => {
                    if let Some(lit) = self.negated_hex_overflow() {
                        self.hex_err = Some(self.hex_too_big(true, lit));
                        self.hex_neg_lit = Some(lit);
                    }
                    self.pos += 1;
                    (Pending::Unary(UnaryOp::Negate), 1, BP_UNARY)
                }
                Some(Token::Plus) => {
                    self.pos += 1;
                    (Pending::Unary(UnaryOp::Identity), 1, BP_UNARY)
                }
                Some(Token::BitNot) => {
                    self.pos += 1;
                    (Pending::Unary(UnaryOp::BitNot), 1, BP_UNARY)
                }
                Some(Token::Word(w)) if w.eq_ignore_ascii_case("not") => {
                    self.pos += 1;
                    (Pending::Unary(UnaryOp::Not), 1, BP_NOT_PREFIX)
                }
                Some(Token::LParen)
                    if !matches!(
                        self.tokens.get(self.pos + 1).map(|s| &s.token),
                        Some(Token::Word(w)) if w.eq_ignore_ascii_case("select")
                            || w.eq_ignore_ascii_case("with")
                            || w.eq_ignore_ascii_case("values")
                    ) =>
                {
                    self.pos += 1;
                    (Pending::Paren(Vec::new(), 0), 1, 0)
                }
                _ => return Ok(false),
            };
            self.set_depth(self.depth.get() + cost)?;
            stack.push(Frame {
                pending,
                min_bp: *cur_min,
                cost,
            });
            *cur_min = bp;
            Ok(true)
        }
    }

    /// The infix half of [`Parser::expr_bp`]: extend the complete operand
    /// `left` (height in [`Parser::last_h`]) with postfix and infix operators,
    /// reducing suspended frames as their operands complete. Returns the
    /// finished expression once the stack is empty, or `None` after pushing a
    /// frame that awaits a new operand.
    #[inline(never)]
    fn expr_reduce(
        &mut self,
        stack: &mut Vec<Frame>,
        cur_min: &mut u8,
        mut left: Expr,
    ) -> Result<Option<Expr>> {
        cov!();
        let mut lh = self.last_h;
        loop {
            // A postfix COLLATE binds tighter than any binary operator, so it
            // applies to the operand just completed (`x COLLATE NOCASE = y`,
            // `(…) COLLATE C`, `x IN (…) COLLATE C`).
            if BP_COLLATE >= *cur_min && self.check_kw("collate") {
                self.pos += 1;
                let collation = self.ids()?;
                left = Expr::Collate {
                    expr: Box::new(left),
                    collation,
                };
                lh += 1;
                self.set_h(lh)?;
                continue;
            }
            if let Some((op, bp)) = self.peek_infix()
                && bp >= *cur_min
            {
                // Operators whose right operand is a plain sub-expression are
                // suspended on the explicit stack; the rest parse their own
                // operands (bounded recursion).
                let (pending, cost) = match op {
                    InfixOp::Binary(BinaryOp::Glob) => {
                        let span = self.next_span();
                        let Some(Token::Word(w)) = self.advance() else {
                            unreachable!("the GLOB keyword");
                        };
                        (Pending::Glob(left, lh, w, span), 2)
                    }
                    InfixOp::Binary(b) => {
                        let span = self.next_span();
                        self.pos += 1;
                        (Pending::Binary(left, lh, b, span), 2)
                    }
                    InfixOp::Is => {
                        let span = self.next_span();
                        self.pos += 1; // IS
                        let negated = self.eat_kw("not");
                        if self.eat_kw("null") {
                            left = fold_is_null(left, negated);
                            lh = if is_folded_int(&left).is_some() {
                                1
                            } else {
                                lh + 1
                            };
                            self.set_h(lh)?;
                            continue;
                        }
                        // `IS [NOT] DISTINCT FROM` is null-aware (in)equality:
                        // `IS DISTINCT FROM` == `IS NOT`, `IS NOT DISTINCT
                        // FROM` == `IS`.
                        let distinct = self.eat_kw("distinct");
                        if distinct {
                            self.expect_kw("from")?;
                        }
                        let equality = if distinct { negated } else { !negated };
                        let b = if equality {
                            BinaryOp::Is
                        } else {
                            BinaryOp::IsNot
                        };
                        let cost = 2 + usize::from(negated) + 2 * usize::from(distinct);
                        (Pending::Binary(left, lh, b, span), cost)
                    }
                    InfixOp::Func { negated } => {
                        // The call is named by the operator as written.
                        let span = self.next_span();
                        let Some(Token::Word(w)) = self.advance() else {
                            unreachable!("an operator keyword");
                        };
                        (Pending::FuncOp(left, lh, w, negated, span), 2)
                    }
                    InfixOp::NotPrefixed
                        if matches!(
                            self.tokens.get(self.pos + 1).map(|s| &s.token),
                            Some(Token::Word(w)) if w.eq_ignore_ascii_case("glob")
                                || w.eq_ignore_ascii_case("match")
                                || w.eq_ignore_ascii_case("regexp")
                        ) =>
                    {
                        self.pos += 1; // NOT
                        let span = self.next_span();
                        let Some(Token::Word(w)) = self.advance() else {
                            unreachable!("checked above");
                        };
                        let pending = if w.eq_ignore_ascii_case("glob") {
                            Pending::NotGlob(left, lh, w, span)
                        } else {
                            Pending::FuncOp(left, lh, w, true, span)
                        };
                        (pending, 3)
                    }
                    _ => {
                        self.last_h = lh;
                        left = self.infix(left, op, bp)?;
                        lh = self.last_h;
                        continue;
                    }
                };
                self.set_depth(self.depth.get() + cost)?;
                stack.push(Frame {
                    pending,
                    min_bp: *cur_min,
                    cost,
                });
                *cur_min = bp + 1;
                return Ok(None);
            }
            // No operator extends `left`: it completes the innermost frame.
            let Some(frame) = stack.pop() else {
                self.last_h = lh;
                return Ok(Some(left));
            };
            self.depth.set(self.depth.get() - frame.cost);
            *cur_min = frame.min_bp;
            match frame.pending {
                Pending::Unary(op) => {
                    left = Expr::Unary {
                        op,
                        expr: Box::new(left),
                    };
                    lh += 1;
                }
                Pending::Glob(l, h, name, span) if self.check_kw("escape") => {
                    left = self.likeop_escape(&name, l, left, false, span)?;
                    lh = lh.max(h).max(self.last_h) + 1;
                }
                Pending::Glob(l, h, _, span) => {
                    left = Expr::Binary {
                        op: BinaryOp::Glob,
                        left: Box::new(l),
                        right: Box::new(left),
                        span,
                    };
                    lh = lh.max(h) + 1;
                }
                Pending::Binary(l, h, b, span) => {
                    // `sqlite3ExprAnd`: an AND with a literal `0` operand and no
                    // function call on either side folds to `0` at parse time
                    // (not while parsing for ALTER TABLE: `!IN_RENAME_OBJECT`).
                    if b == BinaryOp::And
                        && self.rename.is_none()
                        && (is_false_literal(&l) || is_false_literal(&left))
                        && !has_func(&l)
                        && !has_func(&left)
                    {
                        left = if parse_side_effects(&l) || parse_side_effects(&left) {
                            Expr::FalseAnd {
                                left: Box::new(l),
                                right: Box::new(left),
                            }
                        } else {
                            fold_is_null(Expr::literal(Literal::Integer(0)), false)
                        };
                        lh = 1;
                    } else {
                        left = Expr::Binary {
                            op: b,
                            left: Box::new(l),
                            right: Box::new(left),
                            span,
                        };
                        lh = lh.max(h) + 1;
                    }
                }
                Pending::FuncOp(l, h, name, negated, span) if self.check_kw("escape") => {
                    left = self.likeop_escape(&name, l, left, negated, span)?;
                    lh = lh.max(h).max(self.last_h) + 1 + u32::from(negated);
                }
                Pending::FuncOp(l, h, name, negated, span) => {
                    left = self.func_operator(&name, l, left, negated, span)?;
                    lh = lh.max(h) + 1 + u32::from(negated);
                }
                Pending::NotGlob(l, h, name, span) if self.check_kw("escape") => {
                    left = self.likeop_escape(&name, l, left, true, span)?;
                    lh = lh.max(h).max(self.last_h) + 2;
                }
                Pending::NotGlob(l, h, _, span) => {
                    left = Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(Expr::Binary {
                            op: BinaryOp::Glob,
                            left: Box::new(l),
                            right: Box::new(left),
                            span,
                        }),
                    };
                    lh = lh.max(h) + 2;
                }
                Pending::Paren(mut items, h) => {
                    if self.eat(&Token::Comma) {
                        // Another row-value item: `LP nexprlist COMMA expr`.
                        items.push(left);
                        let cost = 3;
                        self.set_depth(self.depth.get() + cost)?;
                        stack.push(Frame {
                            pending: Pending::Paren(items, h.max(lh)),
                            min_bp: *cur_min,
                            cost,
                        });
                        *cur_min = 0;
                        return Ok(None);
                    }
                    self.expect(&Token::RParen)?;
                    if items.is_empty() {
                        // Parentheses build no node in SQLite (no height), and
                        // redundant ones collapse: `((x))` is `(x)`.
                        if !matches!(left, Expr::Paren(_)) {
                            left = Expr::Paren(Box::new(left));
                        }
                    } else {
                        // A row value `(a, b, …)` (a `TK_VECTOR` node).
                        items.push(left);
                        left = Expr::RowValue(items);
                        lh = lh.max(h) + 1;
                    }
                }
            }
            self.set_h(lh)?;
        }
    }

    /// A primary (operand) expression other than a prefix operator or a
    /// parenthesized expression, which [`Parser::expr_bp`] handles itself.
    /// Leaves the expression's height in [`Parser::last_h`].
    ///
    /// This sits on the native recursion path of every nested function call,
    /// `CASE`, `CAST` and subquery, so it is kept a thin dispatcher (a small
    /// stack frame even in debug builds); the bulkier arms live out of line.
    #[inline(never)]
    fn primary(&mut self) -> Result<Expr> {
        cov!();
        self.last_h = 1;
        let Some(tok) = self.advance() else {
            return Err(Error::Parse("incomplete input".into()));
        };
        match tok {
            Token::Integer(i) => {
                // `-0x8000000000000000`: its negation is recorded at the
                // minus (see `negated_hex_overflow`).
                if self.hex_carry
                    && self.hex_neg_lit == Some(self.pos - 1)
                    && let Some(Error::ParseAt(m, o)) = &self.hex_err
                {
                    return Ok(hex_carrier_expr(m, *o));
                }
                // Outside the int32 range, SQLite keeps the token text
                // (`sqlite3GetInt32` fails), which sqlite3ExprCompare compares.
                let span = if (0..=i32::MAX as i64).contains(&i) {
                    self.prev_span()
                } else {
                    self.literal_span(|t| t != alloc::format!("{i}"))
                };
                Ok(Expr::Literal(Literal::Integer(i), span))
            }
            // `-9223372036854775808` (possibly after whitespace) is exactly
            // i64::MIN — fold it into an integer literal like SQLite, rather
            // than negating the real that `2^63` would otherwise produce.
            // (SQLite's tree still holds the minus: height 2.) `expr_bp` only
            // leaves a minus to this point when `2^63` follows.
            Token::Minus => {
                self.expect(&Token::Int2Pow63)?;
                self.last_h = 2;
                Ok(Expr::Literal(Literal::Integer(i64::MIN), self.prev_span()))
            }
            // `2^63` used positively is a real, like any i64-overflowing integer.
            Token::Int2Pow63 => Ok(Expr::Literal(
                Literal::Real(9223372036854775808.0),
                self.prev_span(),
            )),
            Token::HexTooBig(_) => {
                // Recorded (unless its unary minus already did), not raised:
                // see `Parser::hex_err`. The placeholder (a non-integer constant,
                // so it never names an ORDER BY column) is never coded.
                if self.hex_neg_lit != Some(self.pos - 1) {
                    self.hex_err = Some(self.hex_too_big(false, self.pos - 1));
                }
                if self.hex_carry
                    && let Some(Error::ParseAt(m, o)) = &self.hex_err
                {
                    return Ok(hex_carrier_expr(m, *o));
                }
                Ok(Expr::Literal(
                    Literal::Real(18446744073709551616.0),
                    self.prev_span(),
                ))
            }
            Token::Float(f) => Ok(Expr::Literal(Literal::Real(f), self.literal_span(|_| true))),
            // `expr ::= nm DOT nm`: a string names a table before a `.`.
            Token::Str(s) if self.check(&Token::Dot) => self.after_name(s, true, false),
            Token::Str(s) => {
                // tokenExpr maps every term token while parsing for ALTER
                // TABLE (a string can name a column: sqlite3StringToId).
                self.rename_map(&s, self.pos - 1);
                Ok(Expr::Literal(Literal::Str(s), self.prev_span()))
            }
            Token::RawStr(b) => {
                self.last_h = 2;
                Ok(raw_text_literal(b))
            }
            Token::Blob(b) => Ok(Expr::Literal(Literal::Blob(b), self.literal_span(|_| true))),
            Token::Param(p) => Ok(self.param_expr(p)),
            // `expr_bp` only leaves a parenthesized *query* to this point.
            Token::LParen => self.paren_subquery(),
            Token::Ident(name) => {
                let dq = self.prev_is_double_quoted();
                self.after_name(name, true, dq)
            }
            Token::Word(w) => self.word_primary(w),
            _ => Err(self.syntax_error(self.pos - 1)),
        }
    }

    /// A bound parameter (`?`, `?N`, `:name`, …) just consumed by [`primary`].
    #[inline(never)]
    fn param_expr(&mut self, p: crate::sql::token::Param) -> Expr {
        // A `#N` variable (`#` followed by a digit) is a register reference
        // (parse.y `expr ::= VARIABLE`), valid only in a nested parse — which
        // user SQL never is. sqlite raises `near "#N": syntax error` from the
        // reduce action but keeps processing the triggering token; emulate by
        // recording the error and continuing with a placeholder expression,
        // resolved by `apply_register_ref` once the statement parse settles.
        if let crate::sql::token::Param::Named(name) = &p
            && name.as_bytes().first() == Some(&b'#')
            && name.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
        {
            if self.nested {
                // A nested parse: the register reference is the expression.
                return Expr::Parameter(p, self.prev_span());
            }
            let s = &self.tokens[self.pos - 1];
            let msg = format!("near \"{}\": syntax error", &self.source[s.start..s.end]);
            self.defer_reduce_error(msg, Some(s.start), self.pos);
            if let Some(r) = &mut self.register_ref
                && r.trigger_idx == self.pos
            {
                r.null_expr = true;
            }
            return Expr::literal(Literal::Null);
        }
        // `?N` outside `1..=SQLITE_MAX_VARIABLE_NUMBER` (the lexer's `?0`):
        // `sqlite3ExprAssignVarNumber`'s error, raised from the same reduce
        // action as the register reference above, so resolved the same way
        // (it records the variable's offset for the caret).
        if p == crate::sql::token::Param::Numbered(0) {
            self.defer_reduce_error(
                "variable number must be between ?1 and ?32766".into(),
                Some(self.tokens[self.pos - 1].start),
                self.pos,
            );
            return Expr::literal(Literal::Null);
        }
        // Number parameters by parse position (SQLite's rule,
        // `sqlite3ExprAssignVarNumber`) so a bare `?` binds to a fixed index
        // regardless of evaluation order: a bare `?` becomes one greater than
        // the largest number assigned so far; `?N` raises that maximum, and a
        // named param takes the next number on its first appearance.
        let p = match p {
            crate::sql::token::Param::Anonymous => {
                self.max_param += 1;
                crate::sql::token::Param::Numbered(self.max_param)
            }
            crate::sql::token::Param::Numbered(n) => {
                self.max_param = self.max_param.max(n);
                crate::sql::token::Param::Numbered(n)
            }
            crate::sql::token::Param::Named(name) => {
                if !self.param_names.contains(&name) {
                    self.max_param += 1;
                    self.param_names.push(name.clone());
                }
                crate::sql::token::Param::Named(name)
            }
        };
        Expr::Parameter(p, self.prev_span())
    }

    /// `( select )` as a scalar subquery; the `(` is consumed.
    #[inline(never)]
    fn paren_subquery(&mut self) -> Result<Expr> {
        cov!();
        let guard = self.enter(1)?; // `LP select`
        let sel = self.select_boxed()?;
        drop(guard);
        self.expect(&Token::RParen)?;
        self.set_h(self.last_h + 1)?;
        Ok(Expr::Subquery(sel))
    }

    /// A primary expression introduced by the bare word `w` (just consumed):
    /// a keyword literal or construct, or a column / function name.
    #[inline(never)]
    fn word_primary(&mut self, w: String) -> Result<Expr> {
        cov!();
        let lw = w.to_ascii_lowercase();
        match lw.as_str() {
            "null" => Ok(Expr::Literal(Literal::Null, self.prev_span())),
            // TRUE / FALSE are identifiers to the grammar: a name before
            // `(` or `.`.
            "true" | "false" if self.check(&Token::LParen) || self.check(&Token::Dot) => {
                self.after_name(w, false, false)
            }
            "true" => Ok(Expr::Literal(Literal::Boolean(true), self.prev_span())),
            "false" => Ok(Expr::Literal(Literal::Boolean(false), self.prev_span())),
            // SQL date/time keywords (UTC), equivalent to the
            // `date`/`time`/`datetime` functions on `'now'`.
            "current_date" | "current_time" | "current_timestamp" => {
                Ok(now_datetime_fn(&w, self.prev_span()))
            }
            "case" => self.case_expr(),
            "cast" => self.cast_expr(),
            // In an operand position RAISE is always the keyword (the
            // grammar shifts it rather than fall back to an identifier).
            "raise" if self.check(&Token::LParen) => self.raise_expr(),
            "raise" => Err(self.syntax_error(self.pos)),
            "exists" => self.exists_expr(),
            // `ALL`/`DISTINCT` are quantifiers, valid only after `SELECT`
            // or as the first token inside an aggregate call. In any other
            // (expression-operand) position SQLite rejects them as reserved
            // keywords, e.g. `1 > ALL (SELECT …)` → `near "ALL"`.
            "all" | "distinct" => Err(self.syntax_error(self.pos - 1)),
            // WINDOW / OVER / FILTER left as keywords by `contextual_keywords`.
            _ if is_reserved_keyword(&lw)
                || is_reserved_name(&lw)
                || matches!(lw.as_str(), "window" | "over" | "filter") =>
            {
                Err(self.syntax_error(self.pos - 1))
            }
            _ => self.after_name(w, false, false),
        }
    }

    /// `EXISTS ( select )`; the `EXISTS` is consumed.
    #[inline(never)]
    fn exists_expr(&mut self) -> Result<Expr> {
        cov!();
        self.expect(&Token::LParen)?;
        let guard = self.enter(2)?; // `EXISTS LP select`
        let sel = self.select_boxed()?;
        drop(guard);
        self.expect(&Token::RParen)?;
        self.set_h(self.last_h + 1)?;
        Ok(Expr::Exists {
            select: sel,
            negated: false,
        })
    }

    /// Continue parsing after a name: `name`, `tbl.col`, or `func(args)`.
    ///
    /// `quoted` is true for any quoted identifier (it suppresses function-call
    /// parsing — a quoted name is never a function). `dq` narrows that to the
    /// *double-quote* form specifically, which is the only one SQLite flags as a
    /// possible string-literal typo when the bare name fails to resolve.
    #[inline(never)]
    fn after_name(&mut self, name: String, _quoted: bool, dq: bool) -> Result<Expr> {
        cov!();
        // Span of the bare name token (already consumed, at `pos-1`), captured
        // before any further tokens are eaten so a bare column reference keeps
        // its exact source position for `RENAME COLUMN`.
        let name_span = self.prev_span();
        if let Some(i) = self.pos.checked_sub(1) {
            self.rename_map(&name, i);
        }
        // A quoted identifier is an `id` too (`idj LP exprlist RP`):
        // `"upper"(x)` calls upper() (FTS4's compress= expressions).
        if self.eat(&Token::LParen) {
            return self.function_call(name, name_span);
        }
        if self.eat(&Token::Dot) {
            let mut schema = None;
            let mut table = name;
            let mut column = self.ident()?;
            // SQLite builds `tbl.col` as a `TK_DOT` node over two names (height
            // 2), and `schema.tbl.col` as two of them (height 3).
            self.last_h = 2;
            // A third dotted part means `schema.table.column`: keep the database
            // qualifier so resolution can verify it names the table's actual
            // database (SQLite rejects a mismatched qualifier even when the named
            // database exists).
            if self.eat(&Token::Dot) {
                schema = Some(table);
                table = column;
                column = self.ident()?;
                self.last_h = 3;
            }
            // A table-qualified reference never gets the string-literal hint.
            // The column name was the last token consumed, so `pos-1` spans it.
            return Ok(Expr::Column {
                schema,
                table: Some(table),
                column,
                quoted: false,
                span: self.prev_span(),
            });
        }
        Ok(Expr::Column {
            schema: None,
            table: None,
            column: name,
            quoted: dq,
            span: name_span,
        })
    }

    /// A function call `name(…)`; the `(` is consumed. Parses the argument
    /// list (the part that nests) here and leaves the rest to
    /// [`Parser::finish_function_call`], keeping this frame small.
    #[inline(never)]
    fn function_call(&mut self, name: String, name_span: Span) -> Result<Expr> {
        cov!();
        if self.eat(&Token::Star) {
            self.expect(&Token::RParen)?;
            return self.finish_function_call(name, name_span, false, None, 1);
        }
        let distinct = self.eat_kw("distinct");
        // `ALL` is the (default) opposite of `DISTINCT`; accept and ignore it so
        // `count(ALL a)` parses like `count(a)`. Only one quantifier is allowed,
        // so a following `DISTINCT`/`ALL` falls through to the operand-position
        // rejection in `primary()` (matching SQLite's `near "…"`).
        if !distinct {
            let _ = self.eat_kw("all");
        }
        let mut args = Vec::new();
        let mut h = 0;
        // `exprlist` may be empty, before `)` or the aggregate `ORDER BY`.
        if !self.check(&Token::RParen) && !self.check_kw("order") {
            let d0 = self.depth.get();
            // `idj LP distinct expr`, then `idj LP distinct nexprlist COMMA expr`.
            let g = self.at_depth(d0, 3)?;
            self.push_expr(&mut args)?;
            h = self.last_h;
            drop(g);
            while self.eat(&Token::Comma) {
                let _g = self.at_depth(d0, 5)?;
                self.push_expr(&mut args)?;
                h = h.max(self.last_h);
            }
        }
        self.finish_function_call(name, name_span, distinct, Some(args), h + 1)
    }

    /// The tail of [`Parser::function_call`] after its arguments (`args` is
    /// `None` for `name(*)`): an aggregate `ORDER BY`, the closing `)`, any
    /// `FILTER`/`OVER`, and the `iif`/`lag`/`lead` rewrites. `h` is the call's
    /// height.
    #[inline(never)]
    fn finish_function_call(
        &mut self,
        name: String,
        name_span: Span,
        distinct: bool,
        args: Option<Vec<Expr>>,
        h: u32,
    ) -> Result<Expr> {
        cov!();
        let Some(mut args) = args else {
            let filter = self.filter_clause()?;
            let over = self.window_over()?;
            reject_filter_on_nonaggregate_window(&name, &filter, &over)?;
            self.set_h(h)?;
            return Ok(Expr::Function {
                name,
                distinct: false,
                args: Vec::new(),
                star: true,
                filter,
                order_by: Vec::new(),
                over,
                span: name_span,
            });
        };
        // `ORDER BY …` inside an aggregate call (e.g. `group_concat(x ORDER BY y)`).
        let mut order_by = Vec::new();
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            order_by.push(self.order_term()?);
            while self.eat(&Token::Comma) {
                order_by.push(self.order_term()?);
            }
        }
        self.expect(&Token::RParen)?;
        let filter = self.filter_clause()?;
        let over = self.window_over()?;
        if distinct && over.is_some() {
            // `sqlite3WindowAttach`, from the `over_clause` reduction.
            self.defer_reduce_error(
                String::from("DISTINCT is not supported for window functions"),
                None,
                self.pos,
            );
        }
        reject_filter_on_nonaggregate_window(&name, &filter, &over)?;
        self.set_h(h)?;
        if over.is_some()
            && args.len() >= 2
            && (name.eq_ignore_ascii_case("lag") || name.eq_ignore_ascii_case("lead"))
        {
            args[1] = lag_lead_offset_guard(core::mem::replace(
                &mut args[1],
                Expr::literal(Literal::Null),
            ));
        }
        Ok(Expr::Function {
            name,
            distinct,
            args,
            star: false,
            filter,
            span: name_span,
            order_by,
            over,
        })
    }

    /// Parse an optional `FILTER (WHERE <expr>)` aggregate/window filter.
    fn filter_clause(&mut self) -> Result<Option<Box<Expr>>> {
        cov!();
        if !self.eat_kw("filter") {
            return Ok(None);
        }
        self.expect(&Token::LParen)?;
        self.expect_kw("where")?;
        let e = self.expr()?;
        self.expect(&Token::RParen)?;
        Ok(Some(Box::new(e)))
    }

    /// Parse an optional `OVER ( [PARTITION BY …] [ORDER BY …] )` clause.
    fn window_over(&mut self) -> Result<Option<WindowSpec>> {
        cov!();
        if !self.eat_kw("over") {
            return Ok(None);
        }
        // `OVER window_name` references a named window; `OVER (…)` is inline.
        if !self.check(&Token::LParen) {
            let name = self.window_nm()?;
            return Ok(Some(WindowSpec {
                base_name: Some(name),
                ..WindowSpec::default()
            }));
        }
        Ok(Some(self.window_paren_spec()?))
    }

    /// A window name (`nm`), kept as written: parse.y copies the token's
    /// text undequoted (`sqlite3DbStrNDup(db, X.z, X.n)`), so `OVER "w"`
    /// names the window `"w"`, not `w` (`no such window: "w"`).
    fn window_nm(&mut self) -> Result<String> {
        let start = self.pos;
        self.ident()?;
        match (self.tokens.get(start), self.tokens.get(self.pos - 1)) {
            (Some(a), Some(b)) => Ok(String::from(&self.source[a.start..b.end])),
            _ => Err(self.syntax_error(start)),
        }
    }

    /// Parse a parenthesized window spec `( [name] [PARTITION BY …] [ORDER BY …]
    /// [frame] )`. A leading bare name inherits a named window's spec.
    fn window_paren_spec(&mut self) -> Result<WindowSpec> {
        cov!();
        self.expect(&Token::LParen)?;
        let mut spec = WindowSpec::default();
        // An optional base window name (`nm`, unless it is a clause keyword).
        let clause_kw = matches!(self.peek(), Some(Token::Word(w)) if matches!(
            w.to_ascii_lowercase().as_str(),
            "partition" | "order" | "rows" | "range" | "groups"
        ));
        if !clause_kw && is_id_like(self.peek()) {
            spec.base_name = Some(self.window_nm()?);
            spec.base_parenthesized = true;
        }
        if self.eat_kw("partition") {
            self.expect_kw("by")?;
            spec.partition_by.push(self.expr()?);
            while self.eat(&Token::Comma) {
                spec.partition_by.push(self.expr()?);
            }
        }
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            spec.order_by.push(self.order_term()?);
            while self.eat(&Token::Comma) {
                spec.order_by.push(self.order_term()?);
            }
        }
        spec.frame = self.window_frame()?;
        self.expect(&Token::RParen)?;
        Ok(spec)
    }

    /// Parse an optional frame clause: `(ROWS|RANGE|GROUPS) (BETWEEN a AND b | a)`.
    fn window_frame(&mut self) -> Result<Option<WindowFrame>> {
        cov!();
        let mode = if self.eat_kw("rows") {
            FrameMode::Rows
        } else if self.eat_kw("range") {
            FrameMode::Range
        } else if self.eat_kw("groups") {
            FrameMode::Groups
        } else {
            return Ok(None);
        };
        let (start, end) = if self.eat_kw("between") {
            let s = self.frame_bound(true)?;
            self.expect_kw("and")?;
            let e = self.frame_bound(false)?;
            (s, e)
        } else {
            // A bare start bound; the end defaults to CURRENT ROW.
            (self.frame_bound(true)?, FrameBound::CurrentRow)
        };
        // Optional EXCLUDE clause.
        let exclude = if self.eat_kw("exclude") {
            if self.eat_kw("no") {
                self.expect_kw("others")?;
                FrameExclude::NoOthers
            } else if self.eat_kw("current") {
                self.expect_kw("row")?;
                FrameExclude::CurrentRow
            } else if self.eat_kw("group") {
                FrameExclude::Group
            } else {
                self.expect_kw("ties")?;
                FrameExclude::Ties
            }
        } else {
            FrameExclude::NoOthers
        };
        // Validate the bounds: the start's bound *category* must not come after the
        // end's — sqlite rejects these three combos (CURRENT/PRECEDING,
        // FOLLOWING/PRECEDING, FOLLOWING/CURRENT) with a semantic "unsupported frame
        // specification" (a real message, not a `near` syntax error). The comparison
        // is by category only (UNBOUNDED PRECEDING < PRECEDING < CURRENT ROW <
        // FOLLOWING < UNBOUNDED FOLLOWING); the numeric offset is NOT compared, so
        // `1 PRECEDING AND 2 PRECEDING` is a valid (empty) frame. The two illegal
        // UNBOUNDED directions (UNBOUNDED FOLLOWING as a start, UNBOUNDED PRECEDING
        // as an end) are grammar errors caught in `frame_bound`, not here.
        let rank = |b: &FrameBound| -> u8 {
            match b {
                FrameBound::UnboundedPreceding => 0,
                FrameBound::Preceding(_) => 1,
                FrameBound::CurrentRow => 2,
                FrameBound::Following(_) => 3,
                FrameBound::UnboundedFollowing => 4,
            }
        };
        if rank(&start) > rank(&end) {
            return Err(Error::Parse("unsupported frame specification".into()));
        }
        Ok(Some(WindowFrame {
            mode,
            start,
            end,
            exclude,
        }))
    }

    /// Parse one frame boundary. `is_start` selects the grammar production:
    /// SQLite's start-bound rule forbids `UNBOUNDED FOLLOWING` and its end-bound
    /// rule forbids `UNBOUNDED PRECEDING`, each a `near "FOLLOWING"/"PRECEDING":
    /// syntax error` pointing at the direction keyword.
    fn frame_bound(&mut self, is_start: bool) -> Result<FrameBound> {
        cov!();
        if self.eat_kw("unbounded") {
            if self.check_kw("preceding") {
                if !is_start {
                    // An end bound may not be UNBOUNDED PRECEDING.
                    return Err(self.err("unsupported end frame bound"));
                }
                self.pos += 1;
                return Ok(FrameBound::UnboundedPreceding);
            }
            if is_start {
                // A start bound may not be UNBOUNDED FOLLOWING (pos is at FOLLOWING).
                return Err(self.err("unsupported start frame bound"));
            }
            self.expect_kw("following")?;
            return Ok(FrameBound::UnboundedFollowing);
        }
        if self.eat_kw("current") {
            self.expect_kw("row")?;
            return Ok(FrameBound::CurrentRow);
        }
        // `<offset> PRECEDING|FOLLOWING`. SQLite accepts any constant expression
        // here (e.g. `(1+1)`, `2.0`), not just an integer literal; the offset is
        // validated at run time (a non-negative integer for `ROWS`/`GROUPS`, a
        // non-negative number for `RANGE`). We keep the whole expression and defer
        // that check to evaluation.
        let off = Box::new(self.expr()?);
        if self.eat_kw("preceding") {
            Ok(FrameBound::Preceding(off))
        } else if self.eat_kw("following") {
            Ok(FrameBound::Following(off))
        } else {
            Err(self.err("expected PRECEDING or FOLLOWING"))
        }
    }

    #[inline(never)]
    fn case_expr(&mut self) -> Result<Expr> {
        cov!();
        // Native-stack note: each operand is parsed by `case_part`, which
        // hands it back boxed, so this frame (one per nesting level of a
        // `CASE WHEN … THEN CASE …` chain) holds no `Expr` temporaries.
        let d0 = self.depth.get();
        let mut h = 0;
        let operand = if !self.check_kw("when") {
            Some(self.case_part(d0, 1, &mut h)?) // `CASE expr`
        } else {
            None
        };
        let mut when_then = Vec::new();
        while self.eat_kw("when") {
            // `CASE case_operand [case_exprlist] WHEN expr THEN expr`.
            let extra = if when_then.is_empty() { 3 } else { 4 };
            let cond = self.case_part(d0, extra, &mut h)?;
            self.expect_kw("then")?;
            let result = self.case_part(d0, extra + 2, &mut h)?;
            push_when_then(&mut when_then, cond, result);
        }
        if when_then.is_empty() {
            return Err(self.err("CASE requires at least one WHEN"));
        }
        let else_result = if self.eat_kw("else") {
            // `CASE case_operand case_exprlist ELSE`
            Some(self.case_part(d0, 4, &mut h)?)
        } else {
            None
        };
        self.expect_kw("end")?;
        self.set_h(h + 1)?;
        Ok(Expr::Case {
            operand,
            when_then,
            else_result,
        })
    }

    /// One operand of a CASE, parsed at parser-stack depth `d0 + extra` and
    /// returned on the heap; `h` takes the max of its height.
    #[inline(never)]
    fn case_part(&mut self, d0: usize, extra: usize, h: &mut u32) -> Result<Box<Expr>> {
        let _g = self.at_depth(d0, extra)?;
        let e = Box::new(self.expr()?);
        *h = (*h).max(self.last_h);
        Ok(e)
    }

    #[inline(never)]
    fn cast_expr(&mut self) -> Result<Expr> {
        cov!();
        self.expect(&Token::LParen)?;
        let guard = self.enter(2)?; // `CAST LP expr`
        let expr = Box::new(self.expr()?);
        drop(guard);
        let h = self.last_h + 1;
        self.expect_kw("as")?;
        // A type name is zero or more bare words, optionally followed by a size
        // suffix `(n[,m])` (e.g. `VARCHAR(10)`, `DECIMAL(10,2)`). Only the words
        // matter for affinity; the size is parsed and ignored. An empty type name
        // is allowed (`CAST(x AS)` — SQLite leaves the value unchanged).
        let mut type_name = String::new();
        if self.at_ids() {
            // `typetoken ::= typename [LP signed [COMMA signed] RP]`,
            // `typename ::= ids+`.
            type_name = self.ids()?;
            while self.at_ids() {
                type_name.push(' ');
                type_name.push_str(&self.ids()?);
            }
            if self.eat(&Token::LParen) {
                self.type_size()?;
            }
        }
        self.expect(&Token::RParen)?;
        self.set_h(h)?;
        Ok(Expr::Cast { expr, type_name })
    }

    /// `RAISE ( IGNORE )` or `RAISE ( ABORT|FAIL|ROLLBACK , 'message' )`, valid
    /// only inside a trigger body. Represented canonically as a `raise(...)`
    /// function call whose first argument is the lower-cased action keyword and
    /// whose optional second argument is the message; the executor recognizes this
    /// shape and turns it into the appropriate abort/ignore behavior.
    #[inline(never)]
    fn raise_expr(&mut self) -> Result<Expr> {
        cov!();
        self.expect(&Token::LParen)?;
        // `IGNORE` or a `raisetype` keyword, nothing else.
        let action = match self.peek() {
            Some(Token::Word(w)) => w.to_ascii_lowercase(),
            _ => return Err(self.syntax_error(self.pos)),
        };
        if !matches!(action.as_str(), "ignore" | "abort" | "fail" | "rollback") {
            return Err(self.syntax_error(self.pos));
        }
        self.pos += 1;
        let mut args = alloc::vec![Expr::literal(Literal::Str(action.clone()))];
        let mut h = 1;
        match action.as_str() {
            "ignore" => {}
            "abort" | "fail" | "rollback" => {
                self.expect(&Token::Comma)?;
                let _g = self.enter(4)?; // `RAISE LP raisetype COMMA expr`
                let msg = self.expr()?;
                h = self.last_h + 1;
                args.push(msg);
            }
            _ => {
                return Err(self.err("RAISE() expects IGNORE, ABORT, FAIL, or ROLLBACK"));
            }
        }
        self.expect(&Token::RParen)?;
        self.set_h(h)?;
        Ok(Expr::Function {
            name: String::from("raise"),
            distinct: false,
            args,
            star: false,
            filter: None,
            order_by: Vec::new(),
            over: None,
            span: Span::none(),
        })
    }

    /// Peek at the current infix operator and its binding power, if any.
    fn peek_infix(&self) -> Option<(InfixOp, u8)> {
        let tok = self.peek()?;
        let op = match tok {
            Token::Concat => (InfixOp::Binary(BinaryOp::Concat), BP_CONCAT),
            Token::Star => (InfixOp::Binary(BinaryOp::Mul), BP_MUL),
            Token::Slash => (InfixOp::Binary(BinaryOp::Div), BP_MUL),
            Token::Percent => (InfixOp::Binary(BinaryOp::Mod), BP_MUL),
            Token::Plus => (InfixOp::Binary(BinaryOp::Add), BP_ADD),
            Token::Minus => (InfixOp::Binary(BinaryOp::Sub), BP_ADD),
            Token::BitAnd => (InfixOp::Binary(BinaryOp::BitAnd), BP_BIT),
            Token::BitOr => (InfixOp::Binary(BinaryOp::BitOr), BP_BIT),
            Token::LShift => (InfixOp::Binary(BinaryOp::LShift), BP_BIT),
            Token::RShift => (InfixOp::Binary(BinaryOp::RShift), BP_BIT),
            Token::Arrow => (InfixOp::Binary(BinaryOp::JsonExtract), BP_CONCAT),
            Token::Arrow2 => (InfixOp::Binary(BinaryOp::JsonExtractText), BP_CONCAT),
            Token::Lt => (InfixOp::Binary(BinaryOp::Lt), BP_REL),
            Token::LtEq => (InfixOp::Binary(BinaryOp::LtEq), BP_REL),
            Token::Gt => (InfixOp::Binary(BinaryOp::Gt), BP_REL),
            Token::GtEq => (InfixOp::Binary(BinaryOp::GtEq), BP_REL),
            Token::Eq => (InfixOp::Binary(BinaryOp::Eq), BP_EQ),
            Token::NotEq => (InfixOp::Binary(BinaryOp::NotEq), BP_EQ),
            Token::Word(w) => {
                let lw = w.to_ascii_lowercase();
                match lw.as_str() {
                    "or" => (InfixOp::Binary(BinaryOp::Or), BP_OR),
                    "and" => (InfixOp::Binary(BinaryOp::And), BP_AND),
                    "is" => (InfixOp::Is, BP_EQ),
                    "in" => (InfixOp::In { negated: false }, BP_EQ),
                    "like" => (InfixOp::Like { negated: false }, BP_EQ),
                    "glob" => (InfixOp::Binary(BinaryOp::Glob), BP_EQ),
                    "match" => (InfixOp::Func { negated: false }, BP_EQ),
                    "regexp" => (InfixOp::Func { negated: false }, BP_EQ),
                    "between" => (InfixOp::Between { negated: false }, BP_EQ),
                    "not" => (InfixOp::NotPrefixed, BP_EQ),
                    "isnull" => (InfixOp::IsNullKw { negated: false }, BP_EQ),
                    "notnull" => (InfixOp::IsNullKw { negated: true }, BP_EQ),
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some(op)
    }

    /// Apply one of the infix operators [`Parser::expr_reduce`] does not
    /// suspend on its explicit stack — those that parse their own right-hand
    /// operands — to `left`, whose height is in [`Parser::last_h`]. Leaves the
    /// result's height there.
    #[inline(never)]
    fn infix(&mut self, left: Expr, op: InfixOp, _bp: u8) -> Result<Expr> {
        cov!();
        let lh = self.last_h;
        self.pos += 1; // the operator keyword
        match op {
            InfixOp::IsNullKw { negated } => self.is_null_node(left, lh, negated),
            InfixOp::In { negated } => self.parse_in(left, lh, negated),
            InfixOp::Between { negated } => self.parse_between(left, lh, negated),
            InfixOp::Like { negated } => self.parse_like(left, lh, negated),
            InfixOp::NotPrefixed => {
                // NOT IN / NOT LIKE / NOT BETWEEN / NOT NULL (NOT GLOB / MATCH /
                // REGEXP are suspended by `expr_reduce`).
                if self.eat_kw("in") {
                    self.parse_in(left, lh, true)
                } else if self.eat_kw("between") {
                    self.parse_between(left, lh, true)
                } else if self.eat_kw("like") {
                    self.parse_like(left, lh, true)
                } else if self.eat_kw("null") {
                    // `expr NOT NULL` is the postfix form of `expr IS NOT NULL`.
                    self.is_null_node(left, lh, true)
                } else {
                    Err(self.err("expected IN/LIKE/GLOB/BETWEEN/NULL after NOT"))
                }
            }
            // Handled (suspended) by `expr_reduce`, never routed here.
            InfixOp::Binary(_) | InfixOp::Is | InfixOp::Func { .. } => {
                Err(self.syntax_error(self.pos - 1))
            }
        }
    }

    /// `left ISNULL` / `left NOTNULL` (and `IS [NOT] NULL`), folded like
    /// SQLite's `sqlite3PExprIsNull`; `lh` is `left`'s height.
    #[inline(never)]
    fn is_null_node(&mut self, left: Expr, lh: u32, negated: bool) -> Result<Expr> {
        cov!();
        let e = fold_is_null(left, negated);
        self.set_h(if is_folded_int(&e).is_some() {
            1
        } else {
            lh + 1
        })?;
        Ok(e)
    }

    /// Build the function-call sugar `left OP right` ⇒ `name(right, left)`
    /// (SQLite's `MATCH`/`REGEXP`), wrapping in `NOT` when negated.
    /// `text likeop pattern ESCAPE esc` for `GLOB` / `MATCH` / `REGEXP`
    /// (at the `ESCAPE`): the three-argument call `name(pattern, text,
    /// esc)`, negated for the `NOT` forms.
    fn likeop_escape(
        &mut self,
        name: &str,
        text: Expr,
        pattern: Expr,
        negated: bool,
        span: Span,
    ) -> Result<Expr> {
        self.pos += 1; // ESCAPE
        let esc = self.expr_bp(BP_EQ + 1)?;
        let call = Expr::Function {
            name: String::from(name),
            distinct: false,
            args: alloc::vec![pattern, text, esc],
            star: false,
            filter: None,
            order_by: Vec::new(),
            over: None,
            // `sqlite3ExprFunction(pParse, pList, &OP, 0)`: the call is at
            // the operator token.
            span,
        };
        Ok(if negated {
            Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(call),
            }
        } else {
            call
        })
    }

    fn func_operator(
        &self,
        name: &str,
        left: Expr,
        right: Expr,
        negated: bool,
        span: Span,
    ) -> Result<Expr> {
        let call = Expr::Function {
            name: String::from(name),
            distinct: false,
            args: alloc::vec![right, left],
            star: false,
            filter: None,
            order_by: Vec::new(),
            over: None,
            span,
        };
        Ok(if negated {
            Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(call),
            }
        } else {
            call
        })
    }

    /// Parse the right-hand side of `text LIKE pattern [ESCAPE c]`. Without
    /// `ESCAPE` this is `BinaryOp::Like`; with it, the SQLite 3-argument
    /// `like(pattern, text, escape)` function form. `NOT LIKE` wraps in `NOT`.
    /// `lh` is `left`'s height.
    #[inline(never)]
    fn parse_like(&mut self, left: Expr, lh: u32, negated: bool) -> Result<Expr> {
        cov!();
        // The LIKE keyword (just consumed): the call's position.
        let span = self.prev_span();
        let d0 = self.depth.get();
        let g = self.at_depth(d0, 2)?; // `expr likeop expr`
        let pattern = self.expr_bp(BP_EQ + 1)?;
        drop(g);
        let mut h = lh.max(self.last_h);
        let escape = if self.eat_kw("escape") {
            let _g = self.at_depth(d0, 4)?; // `expr likeop expr ESCAPE expr`
            let e = self.expr_bp(BP_EQ + 1)?;
            h = h.max(self.last_h);
            Some(e)
        } else {
            None
        };
        let core = match escape {
            None => Expr::Binary {
                op: BinaryOp::Like,
                left: Box::new(left),
                right: Box::new(pattern),
                span,
            },
            Some(esc) => Expr::Function {
                name: String::from("like"),
                distinct: false,
                args: alloc::vec![pattern, left, esc], // like(pattern, text, escape)
                star: false,
                filter: None,
                order_by: Vec::new(),
                over: None,
                span,
            },
        };
        self.set_h(h + 1 + u32::from(negated))?;
        if negated {
            Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(core),
            })
        } else {
            Ok(core)
        }
    }

    /// `left [NOT] IN ( … )`; `lh` is `left`'s height.
    #[inline(never)]
    fn parse_in(&mut self, left: Expr, lh: u32, negated: bool) -> Result<Expr> {
        cov!();
        if !self.check(&Token::LParen) {
            return self.parse_in_table(left, lh, negated);
        }
        self.expect(&Token::LParen)?;
        let d0 = self.depth.get();
        // `IN (SELECT …)` / `IN (VALUES …)` / `IN (WITH …)` (all query bodies) vs
        // `IN (v1, v2, …)` (an expression list). A `VALUES` clause is a query in
        // SQLite's grammar, so it parses through `select()` like a SELECT.
        if self.check_kw("select") || self.check_kw("with") || self.check_kw("values") {
            let g = self.at_depth(d0, 3)?; // `expr in_op LP select`
            let sel = self.select_boxed()?;
            drop(g);
            self.expect(&Token::RParen)?;
            self.set_h(lh.max(self.last_h) + 1 + u32::from(negated))?;
            return Ok(Expr::InSelect {
                expr: Box::new(left),
                select: sel,
                negated,
            });
        }
        let mut list = Vec::new();
        let mut eh = 0;
        if !self.check(&Token::RParen) {
            // `expr in_op LP expr`, then `expr in_op LP nexprlist COMMA expr`.
            let g = self.at_depth(d0, 3)?;
            self.push_expr(&mut list)?;
            eh = self.last_h;
            drop(g);
            while self.eat(&Token::Comma) {
                let _g = self.at_depth(d0, 5)?;
                self.push_expr(&mut list)?;
                eh = eh.max(self.last_h);
            }
        }
        self.expect(&Token::RParen)?;
        // `sqlite3ExprListToValues`, run by this reduction (at the next
        // token) for a row-value left operand: each element must have as
        // many terms.
        fn unparen(mut e: &Expr) -> &Expr {
            while let Expr::Paren(inner) = e {
                e = inner;
            }
            e
        }
        if let Expr::RowValue(lv) = unparen(&left)
            && !list.is_empty()
            && !matches!(list.as_slice(), [e] if matches!(unparen(e), Expr::Subquery(_)))
            && let Some(m) = list
                .iter()
                .map(|e| match unparen(e) {
                    Expr::RowValue(v) => v.len(),
                    _ => 1,
                })
                .find(|&m| m != lv.len())
        {
            let msg = alloc::format!(
                "IN(...) element has {m} term{} - expected {}",
                if m > 1 { "s" } else { "" },
                lv.len()
            );
            self.defer_semantic_error(msg, self.pos);
        }
        // Heights of the trees SQLite builds: `x IN ()` folds to a constant
        // (or `const AND/OR x` when `x` holds a function); a single constant
        // element becomes `x == +elem`; a single subquery element becomes
        // `x IN (subquery)`; else a `TK_IN` over the list. `NOT` adds a node.
        let h = match list.as_slice() {
            [] if has_func(&left) => lh.max(1) + 1,
            [] => 1,
            [e] if !matches!(left, Expr::RowValue(_))
                && crate::sql::depth::in_rhs_is_constant(e) =>
            {
                lh.max(eh + 1) + 1
            }
            [Expr::Subquery(_)] => lh.max(eh - 1) + 1,
            _ => lh.max(eh) + 1,
        };
        self.set_h(h + u32::from(negated))?;
        if list.is_empty() && !has_func(&left) {
            // `sqlite3ExprUnmapAndDelete`: the folded-away operand's names
            // leave the rename map.
            self.rename_unmap(&left);
        }
        Ok(Expr::InList {
            expr: Box::new(left),
            list,
            negated,
            candidate_affinity: None,
        })
    }

    /// `left [NOT] IN [schema.]name[(args)]` (`expr in_op nm dbnm
    /// paren_exprlist`): SQLite's `left IN (SELECT * FROM name(args))`.
    #[inline(never)]
    fn parse_in_table(&mut self, left: Expr, lh: u32, negated: bool) -> Result<Expr> {
        cov!();
        let mut name = self.ident()?;
        let mut schema = None;
        if self.eat(&Token::Dot) {
            schema = Some(name);
            name = self.ident()?;
        }
        let tvf_args = if self.eat(&Token::LParen) {
            let mut args = Vec::new();
            if !self.check(&Token::RParen) {
                args.push(self.expr()?);
                while self.eat(&Token::Comma) {
                    args.push(self.expr()?);
                }
            }
            self.expect(&Token::RParen)?;
            // `if( E ) sqlite3SrcListFuncArgs(…)`: an empty list is no
            // table-function call.
            (!args.is_empty()).then_some(args)
        } else {
            None
        };
        let select = Select {
            ctes: Vec::new(),
            compound: Vec::new(),
            distinct: false,
            columns: alloc::vec![ResultColumn::Wildcard],
            from: Some(FromClause {
                first: TableRef {
                    name,
                    schema,
                    alias: None,
                    subquery: None,
                    index_hint: None,
                    tvf_args,
                },
                joins: Vec::new(),
            }),
            where_clause: None,
            group_by: Vec::new(),
            having: None,
            window_defs: Vec::new(),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            values_rows: 0,
            wildcard_spans: Vec::new(),
            order_by_spans: Vec::new(),
            group_by_spans: Vec::new(),
            ..Default::default()
        };
        self.set_h(lh.max(1) + 1 + u32::from(negated))?;
        Ok(Expr::InSelect {
            expr: Box::new(left),
            select: Box::new(select),
            negated,
        })
    }

    /// `left [NOT] BETWEEN low AND high`; `lh` is `left`'s height.
    #[inline(never)]
    fn parse_between(&mut self, left: Expr, lh: u32, negated: bool) -> Result<Expr> {
        cov!();
        let d0 = self.depth.get();
        // The low operand takes any operator but a top-level AND (which is
        // BETWEEN's own): an OR extends it, and inside an OR operand AND is
        // the boolean one again (the LALR automaton has no reduction to
        // make before AND). The high operand ends at an operator of
        // BETWEEN's precedence or lower.
        let g = self.at_depth(d0, 2)?; // `expr between_op expr`
        let mut low = self.expr_bp(BP_AND + 1)?;
        let mut h = lh.max(self.last_h);
        while self.eat_kw("or") {
            let right = self.expr_bp(BP_OR + 1)?;
            let rh = self.last_h;
            low = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(low),
                right: Box::new(right),
                span: Span::none(),
            };
            h = h.max(rh + 1);
        }
        drop(g);
        self.expect_kw("and")?;
        let g = self.at_depth(d0, 4)?; // `expr between_op expr AND expr`
        let high = self.expr_bp(BP_EQ + 1)?;
        drop(g);
        h = h.max(self.last_h);
        self.set_h(h + 1 + u32::from(negated))?;
        Ok(Expr::Between {
            expr: Box::new(left),
            low: Box::new(low),
            high: Box::new(high),
            negated,
        })
    }
}

/// Classification of an infix position for the Pratt loop.
#[derive(Debug, Clone, Copy)]
enum InfixOp {
    Binary(BinaryOp),
    Is,
    IsNullKw {
        negated: bool,
    },
    In {
        negated: bool,
    },
    Between {
        negated: bool,
    },
    Like {
        negated: bool,
    },
    /// An operator that is sugar for a two-argument function call, `x OP y` ⇒
    /// `name(y, x)` — SQLite's `MATCH`/`REGEXP` (which have no built-in
    /// implementation; an application registers the function).
    Func {
        negated: bool,
    },
    NotPrefixed,
}

/// Build the function expression a `CURRENT_DATE`/`CURRENT_TIME`/
/// `CURRENT_TIMESTAMP` keyword desugars to: `<fn>('now')`.
fn now_datetime_fn(keyword: &str, span: Span) -> Expr {
    // `term ::= CTIME_KW`: a call of the zero-argument function named by the
    // keyword as written (`current_timestamp()` is `datetime('now')`), which
    // the authorizer and EXPLAIN report under that name.
    Expr::Function {
        name: String::from(keyword),
        distinct: false,
        args: alloc::vec![],
        star: false,
        filter: None,
        order_by: alloc::vec![],
        over: None,
        span,
    }
}

/// Keywords that end an expression in a result-column/table context, so a bare
/// word here is a clause keyword rather than an implicit alias.
fn is_reserved_after_expr(w: &str) -> bool {
    matches!(
        w.to_ascii_lowercase().as_str(),
        "from"
            | "where"
            | "group"
            | "having"
            | "order"
            | "limit"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "full"
            | "outer"
            | "cross"
            | "natural"
            | "on"
            | "using"
            | "and"
            | "or"
            | "as"
            | "when"
            | "then"
            | "else"
            | "union"
            | "intersect"
            | "except"
            | "window"
            | "indexed"
            | "not"
            // `RETURNING` ends the SELECT that sources an `INSERT … SELECT …
            // RETURNING …`: without this, `opt_alias` treats it as an implicit
            // column/table alias and `ident()` then rejects the reserved word,
            // failing the parse at `RETURNING` before the INSERT's own
            // `returning_clause` runs. A bare `returning` in expression/alias
            // position is still rejected (it is in `is_reserved_name`, so a
            // standalone `SELECT 2 returning` stays `near "returning"`).
            | "returning"
    )
}

/// Keywords that cannot appear where an expression primary is expected. These
/// are the SQLite reserved words that are never usable as bare identifiers in
/// expression position (so `SELECT FROM` is a syntax error, not a column named
/// `FROM`). The list is intentionally conservative — words SQLite allows as
/// bare identifiers in expression position (e.g. `key`, `default`, and notably
/// `offset`/`end`, which only end an expression — see [`is_reserved_after_expr`]
/// — rather than being barred from starting one) are not included.
fn is_reserved_keyword(lower: &str) -> bool {
    matches!(
        lower,
        "select"
            | "from"
            | "where"
            | "group"
            | "having"
            | "order"
            | "limit"
            | "join"
            | "on"
            | "using"
            | "as"
            | "when"
            | "then"
            | "else"
            | "into"
            | "values"
            | "set"
            | "and"
            | "or"
            | "insert"
            | "update"
            | "delete"
            | "create"
            | "drop"
            | "table"
            | "union"
            | "intersect"
            | "except"
    )
}

/// SQLite's exact set of reserved keywords that cannot be used as a *name*
/// (table / column / index / trigger / alias …) without quoting, regardless of
/// position. These are precisely the keywords NOT in SQLite's `%fallback` set
/// for the `nm` grammar rule, so `CREATE TABLE t(select)` and `SELECT 1 AS from`
/// both fail with `near "KW": syntax error`, while a quoted `"select"` is fine.
/// Derived empirically against the sqlite3 3.50.4 CLI over all 146 keywords.
fn is_reserved_name(lower: &str) -> bool {
    matches!(
        lower,
        "add"
            | "all"
            | "alter"
            | "and"
            | "as"
            | "autoincrement"
            | "between"
            | "case"
            | "check"
            | "collate"
            | "commit"
            | "constraint"
            | "create"
            | "default"
            | "deferrable"
            | "delete"
            | "distinct"
            | "drop"
            | "else"
            | "escape"
            | "except"
            | "exists"
            | "foreign"
            | "from"
            | "group"
            | "having"
            | "in"
            | "index"
            | "insert"
            | "intersect"
            | "into"
            | "is"
            | "isnull"
            | "join"
            | "limit"
            | "not"
            | "nothing"
            | "notnull"
            | "null"
            | "on"
            | "or"
            | "order"
            | "primary"
            | "references"
            | "returning"
            | "select"
            | "set"
            | "table"
            | "then"
            | "to"
            | "transaction"
            | "union"
            | "unique"
            | "update"
            | "using"
            | "values"
            | "when"
            | "where"
    )
}

/// Whether `t` is what tokenize.c's `getToken` reports as `TK_ID`: an
/// identifier, a string, or a keyword that can fall back to one.
fn is_id_like(t: Option<&Token>) -> bool {
    match t {
        Some(Token::Word(w)) => !is_reserved_name(&w.to_ascii_lowercase()),
        Some(Token::Ident(_) | Token::Str(_) | Token::RawStr(_)) => true,
        _ => false,
    }
}

/// tokenize.c's `analyzeWindowKeyword` / `analyzeOverKeyword` /
/// `analyzeFilterKeyword`: `WINDOW` is a keyword only before `ID AS`,
/// `OVER` only after `)` and before `(` or an ID, `FILTER` only between `)`
/// and `(`. Anywhere else the word is an identifier.
fn contextual_keywords(tokens: &mut [Spanned]) {
    for i in 0..tokens.len() {
        let Token::Word(w) = &tokens[i].token else {
            continue;
        };
        let lw = w.to_ascii_lowercase();
        let next = |k: usize| tokens.get(i + k).map(|s| &s.token);
        // `getToken`: an identifier, a string, a JOIN_KW, WINDOW, OVER, or a
        // keyword with an ID fallback (not FILTER, not INDEXED).
        let id = |t: Option<&Token>| match t {
            Some(Token::Word(w)) => {
                let lw = w.to_ascii_lowercase();
                !is_reserved_name(&lw) && lw != "filter" && lw != "indexed"
            }
            Some(Token::Ident(_) | Token::Str(_) | Token::RawStr(_)) => true,
            _ => false,
        };
        let after_rp = i > 0 && tokens[i - 1].token == Token::RParen;
        let keyword = match lw.as_str() {
            "window" => {
                id(next(1))
                    && matches!(next(2), Some(Token::Word(a)) if a.eq_ignore_ascii_case("as"))
            }
            "over" => after_rp && (next(1) == Some(&Token::LParen) || id(next(1))),
            "filter" => after_rp && next(1) == Some(&Token::LParen),
            _ => continue,
        };
        if !keyword {
            let w = w.clone();
            tokens[i].token = Token::Ident(w);
        }
    }
}

/// The `JOIN_KW` keywords (`TK_JOIN_KW` in mkkeywordhash.c).
fn is_join_kw(lower: &str) -> bool {
    matches!(
        lower,
        "cross" | "full" | "inner" | "left" | "natural" | "outer" | "right"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn one(sql: &str) -> Statement {
        parse_one(sql).unwrap()
    }

    #[test]
    fn create_virtual_table() {
        let Statement::CreateVirtualTable(cvt) = one("CREATE VIRTUAL TABLE v USING series(1, 5)")
        else {
            panic!()
        };
        assert!(!cvt.if_not_exists);
        assert_eq!(cvt.name, "v");
        assert_eq!(cvt.module, "series");
        assert_eq!(cvt.args, vec![String::from("1"), String::from("5")]);

        // IF NOT EXISTS, a negative argument, and no parens.
        let Statement::CreateVirtualTable(cvt) =
            one("CREATE VIRTUAL TABLE IF NOT EXISTS s USING series(-3, 3, 2)")
        else {
            panic!()
        };
        assert!(cvt.if_not_exists);
        assert_eq!(
            cvt.args,
            vec![String::from("-3"), String::from("3"), String::from("2")]
        );

        let Statement::CreateVirtualTable(cvt) = one("CREATE VIRTUAL TABLE m USING mod") else {
            panic!()
        };
        assert_eq!(cvt.module, "mod");
        assert!(cvt.args.is_empty());
    }

    #[test]
    fn simple_select() {
        let s = one("SELECT a, b AS bee, t.* FROM t WHERE a > 1 ORDER BY b DESC LIMIT 10");
        let Statement::Select(sel) = s else { panic!() };
        assert_eq!(sel.columns.len(), 3);
        assert!(sel.where_clause.is_some());
        assert_eq!(sel.order_by.len(), 1);
        assert!(sel.order_by[0].descending);
        assert!(sel.limit.is_some());
    }

    #[test]
    fn select_star() {
        let Statement::Select(sel) = one("select * from t") else {
            panic!()
        };
        assert_eq!(sel.columns, vec![ResultColumn::Wildcard]);
        assert_eq!(sel.from.unwrap().first.name, "t");
    }

    #[test]
    fn expression_precedence() {
        // 1 + 2 * 3 = 7, and AND binds looser than comparison.
        let Statement::Select(sel) = one("SELECT 1 + 2 * 3 WHERE a = 1 AND b = 2") else {
            panic!()
        };
        let ResultColumn::Expr { expr, .. } = &sel.columns[0] else {
            panic!()
        };
        // Top of the projected expr must be Add, with Mul on the right.
        let Expr::Binary {
            op: BinaryOp::Add,
            right,
            ..
        } = expr
        else {
            panic!("expected Add at top, got {expr:?}")
        };
        assert!(matches!(
            **right,
            Expr::Binary {
                op: BinaryOp::Mul,
                ..
            }
        ));
        // WHERE must be (a=1) AND (b=2).
        let Some(Expr::Binary {
            op: BinaryOp::And, ..
        }) = sel.where_clause
        else {
            panic!("expected AND at top of WHERE")
        };
    }

    #[test]
    fn in_between_is_null_like() {
        one("SELECT * FROM t WHERE a IN (1,2,3)");
        one("SELECT * FROM t WHERE a NOT IN (1,2)");
        one("SELECT * FROM t WHERE a BETWEEN 1 AND 10");
        one("SELECT * FROM t WHERE a NOT BETWEEN 1 AND 10");
        one("SELECT * FROM t WHERE a IS NULL");
        one("SELECT * FROM t WHERE a IS NOT NULL");
        one("SELECT * FROM t WHERE name LIKE 'a%'");
    }

    #[test]
    fn functions_and_case_and_cast() {
        one("SELECT count(*), max(a), substr(b,1,2) FROM t");
        one("SELECT count(DISTINCT a) FROM t");
        one("SELECT CASE WHEN a > 0 THEN 'p' WHEN a < 0 THEN 'n' ELSE 'z' END FROM t");
        one("SELECT CAST(a AS TEXT) FROM t");
    }

    #[test]
    fn insert_forms() {
        let Statement::Insert(ins) = one("INSERT INTO t(a,b) VALUES (1,'x'),(2,'y')") else {
            panic!()
        };
        assert_eq!(ins.columns, vec!["a", "b"]);
        match ins.source {
            InsertSource::Values(rows) => assert_eq!(rows.len(), 2),
            _ => panic!(),
        }
        one("INSERT INTO t DEFAULT VALUES");
        one("INSERT INTO t SELECT * FROM u");
        one("INSERT OR REPLACE INTO t VALUES (1)");
    }

    #[test]
    fn update_delete() {
        let Statement::Update(u) = one("UPDATE t SET a = 1, b = a + 1 WHERE id = 5") else {
            panic!()
        };
        assert_eq!(u.assignments.len(), 2);
        assert!(u.where_clause.is_some());

        let Statement::Delete(d) = one("DELETE FROM t WHERE a < 0") else {
            panic!()
        };
        assert_eq!(d.table, "t");
    }

    #[test]
    fn create_table_and_index() {
        let Statement::CreateTable(ct) = one(
            "CREATE TABLE IF NOT EXISTS t(a INTEGER PRIMARY KEY, b TEXT NOT NULL, c REAL DEFAULT 0)",
        ) else {
            panic!()
        };
        assert!(ct.if_not_exists);
        assert_eq!(ct.columns.len(), 3);
        assert_eq!(ct.columns[0].type_name.as_deref(), Some("INTEGER"));
        assert!(
            ct.columns[0]
                .constraints
                .iter()
                .any(|c| matches!(c, ColumnConstraint::PrimaryKey { .. }))
        );

        let Statement::CreateIndex(ci) = one("CREATE UNIQUE INDEX idx ON t(b, c DESC)") else {
            panic!()
        };
        assert!(ci.unique);
        assert_eq!(ci.columns.len(), 2);
        assert!(ci.columns[1].descending);
    }

    #[test]
    fn create_table_with_table_constraint() {
        let Statement::CreateTable(ct) = one("CREATE TABLE t(a, b, PRIMARY KEY(a, b))") else {
            panic!()
        };
        assert_eq!(ct.columns.len(), 2);
        assert_eq!(ct.constraints.len(), 1);
    }

    #[test]
    fn create_table_full_constraint_grammar() {
        // Real-world constraints (CHECK, REFERENCES, FOREIGN KEY, named
        // CONSTRAINT, conflict clauses) must parse so stored schemas load.
        let Statement::CreateTable(ct) = one("CREATE TABLE child(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, \
               pid INT REFERENCES parent(id) ON DELETE CASCADE, \
               qty INT NOT NULL CHECK(qty > 0) DEFAULT 1, \
               name TEXT COLLATE NOCASE UNIQUE ON CONFLICT IGNORE, \
               CONSTRAINT uq UNIQUE(pid, qty), \
               FOREIGN KEY(pid) REFERENCES parent(id))")
        else {
            panic!()
        };
        assert_eq!(ct.columns.len(), 4); // id, pid, qty, name
        assert_eq!(ct.columns[0].name, "id");
        assert!(
            ct.columns[2]
                .constraints
                .iter()
                .any(|c| matches!(c, ColumnConstraint::NotNull(_)))
        );
        // The column-level REFERENCES on `pid` is captured with its action.
        let pid_fk = ct.columns[1]
            .constraints
            .iter()
            .find_map(|c| match c {
                ColumnConstraint::References(fk) => Some(fk),
                _ => None,
            })
            .expect("pid REFERENCES captured");
        assert_eq!(pid_fk.ref_table, "parent");
        assert_eq!(pid_fk.on_delete, FkAction::Cascade);
        // Table constraints: the UNIQUE and the table-level FOREIGN KEY.
        assert_eq!(ct.constraints.len(), 2);
        assert!(
            ct.constraints
                .iter()
                .any(|c| matches!(c, TableConstraint::Unique(..)))
        );
        assert!(
            ct.constraints
                .iter()
                .any(|c| matches!(c, TableConstraint::ForeignKey(_)))
        );
    }

    #[test]
    fn drop_and_tx_and_pragma() {
        assert!(matches!(one("DROP TABLE IF EXISTS t"), Statement::Drop(_)));
        assert!(matches!(one("BEGIN"), Statement::Begin(_)));
        assert!(matches!(one("COMMIT"), Statement::Commit));
        assert!(matches!(one("ROLLBACK"), Statement::Rollback));
        let Statement::Pragma(p) = one("PRAGMA page_size = 4096") else {
            panic!()
        };
        assert_eq!(p.name, "page_size");
        assert!(p.value.is_some());
    }

    #[test]
    fn multiple_statements() {
        let stmts = parse("CREATE TABLE t(a); INSERT INTO t VALUES (1); SELECT * FROM t;").unwrap();
        assert_eq!(stmts.len(), 3);
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse("SELECT FROM").is_err());
        assert!(parse("INSERT INTO").is_err());
        assert!(parse("!!!").is_err());
    }
}
