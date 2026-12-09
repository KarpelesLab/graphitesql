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
const BP_COLLATE: u8 = 110; // postfix COLLATE binds tighter than any operator

/// Parse a SQL string into a list of statements (split on `;`).
pub fn parse(sql: &str) -> Result<Vec<Statement>> {
    parse_with_limits(sql, ParseLimits::default())
}

/// [`parse`] under a connection's own parse-time [`ParseLimits`].
pub(crate) fn parse_with_limits(sql: &str, limits: ParseLimits) -> Result<Vec<Statement>> {
    parse_one_with_limits_deep(sql, limits).map(|(v, _)| v)
}

fn parse_one_with_limits_deep(sql: &str, limits: ParseLimits) -> Result<(Vec<Statement>, bool)> {
    let tokens = tokenize(sql)?;
    let mut parser = Parser::new(tokens, sql);
    parser.limits = limits;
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
    let (stmts, deep) = parse_one_with_limits_deep(sql, limits)?;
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
            },
            off,
        )],
        else_result: Some(Box::new(Expr::Literal(Literal::Integer(FAR)))),
    }
}

/// A string literal whose bytes are not valid UTF-8, spelled as
/// `CAST(x'…' AS TEXT)`: the cast preserves the bytes exactly, yielding the same
/// text value SQLite produces for the literal.
fn raw_text_literal(bytes: Vec<u8>) -> Expr {
    Expr::Cast {
        expr: Box::new(Expr::Literal(Literal::Blob(bytes))),
        type_name: String::from("TEXT"),
    }
}

/// Parse exactly one statement, erroring if there is trailing input.
pub fn parse_one(sql: &str) -> Result<Statement> {
    one_statement(parse(sql)?)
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
    /// First trigger-body grammar violation seen while `in_trigger_body`, recorded
    /// rather than thrown so the executor can surface it only after resolving the
    /// trigger target (see [`ast::CreateTrigger::body_error`]). First-wins.
    trigger_body_err: Option<String>,
    /// Like `trigger_body_err`, but ignoring the qualified-DML-target violation,
    /// which SQLite only raises for a trigger that does not live in `temp` (see
    /// [`ast::CreateTrigger::body_error_temp`]). First-wins.
    trigger_body_err_temp: Option<String>,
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
    /// Byte offset of the `#N` token, for the CLI's `^--- error here` caret.
    offset: usize,
    /// Index of the token *after* `#N` — the lookahead that triggers sqlite's
    /// erroring `expr ::= VARIABLE` reduction, and the last token its parser
    /// processes before abandoning the statement.
    trigger_idx: usize,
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
    matches!(e, Expr::Literal(Literal::Integer(0)))
}

/// Whether `e` contains a function call outside any subquery (SQLite's
/// propagated `EP_HasFunc` flag), which blocks the parse-time `AND` fold.
fn has_func(e: &Expr) -> bool {
    let mut found = false;
    crate::sql::ast::walk_shallow(e, &mut |n| {
        if matches!(n, Expr::Function { .. }) {
            found = true;
        }
    });
    found
}

/// `sqlite3PExprIsNull`: `x ISNULL` / `x NOTNULL` where `x` is a non-NULL
/// literal (under any `+`/`-` prefixes) folds to the integer `0`/`1` at parse
/// time, so a chain of them never grows the tree.
fn fold_is_null(expr: Expr, negated: bool) -> Expr {
    let mut p = &expr;
    while let Expr::Unary {
        op: UnaryOp::Negate | UnaryOp::Identity,
        expr,
    } = p
    {
        p = expr;
    }
    match p {
        Expr::Literal(
            Literal::Integer(_) | Literal::Real(_) | Literal::Str(_) | Literal::Blob(_),
        ) => Expr::Literal(Literal::Integer(i64::from(negated))),
        _ => Expr::IsNull {
            expr: Box::new(expr),
            negated,
        },
    }
}

/// An operator waiting for its right-hand operand in the iterative Pratt loop
/// of [`Parser::expr_bp`].
enum Pending {
    /// A prefix operator.
    Unary(UnaryOp),
    /// `left OP …`, with the left operand's height.
    Binary(Expr, u32, BinaryOp),
    /// `left MATCH|REGEXP …` (function sugar), optionally negated.
    FuncOp(Expr, u32, &'static str, bool),
    /// `left NOT GLOB …`.
    NotGlob(Expr, u32),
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
    fn new(tokens: Vec<Spanned>, source: &str) -> Parser {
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
            trigger_body_err: None,
            trigger_body_err_temp: None,
            register_ref: None,
            nested: false,
            rename: None,
            hex_err: None,
            hex_neg_lit: None,
            schema_text: false,
        }
    }

    /// `sqlite3RenameTokenMap`: in rename mode, remember that the name `s`
    /// was created from token `idx`. A newer mapping of the same address
    /// replaces an older one (the older string was freed). Empty names have
    /// no address of their own and are not mapped.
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
                if at_trigger {
                    Err(e)
                } else {
                    Err(Error::ParseAt(reg.msg.clone(), reg.offset))
                }
            }
            // On completion `self.pos` sits at the statement's terminating `;`
            // (or at the end of input).
            Ok(_) if reg.trigger_idx >= self.pos && !self.limits.schema_read => {
                Err(Error::Parse(reg.msg.clone()))
            }
            Ok(_) => Err(Error::ParseAt(reg.msg.clone(), reg.offset)),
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

    /// Byte span of the most recently consumed token (`pos-1`), for attaching a
    /// source position to a parsed [`Expr::Column`] (used by `RENAME COLUMN`).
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
            return Ok(Expr::Literal(Literal::Integer(i64::MIN)));
        }
        let bad = self.pos;
        let term = match self.advance() {
            Some(Token::Integer(i)) => Expr::Literal(Literal::Integer(i)),
            Some(Token::Int2Pow63) => Expr::Literal(Literal::Real(9223372036854775808.0)),
            // A DEFAULT is not coded at CREATE: SQLite reports "hex literal
            // too big" when an INSERT codes it (the VM re-reads the verbatim
            // text). The placeholder is never coded.
            Some(Token::HexTooBig(_)) => Expr::Literal(Literal::Integer(0)),
            Some(Token::Float(f)) => Expr::Literal(Literal::Real(f)),
            Some(Token::Str(s)) => Expr::Literal(Literal::Str(s)),
            Some(Token::RawStr(b)) => raw_text_literal(b),
            Some(Token::Blob(b)) => Expr::Literal(Literal::Blob(b)),
            Some(Token::Word(w)) => match w.to_ascii_lowercase().as_str() {
                "null" => Expr::Literal(Literal::Null),
                "true" => Expr::Literal(Literal::Boolean(true)),
                "false" => Expr::Literal(Literal::Boolean(false)),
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
                _ => Expr::Literal(Literal::Str(w)),
            },
            // A quoted identifier (`DEFAULT "x"`, `DEFAULT [x]`) is a string
            // too: SQLite's grammar (`DEFAULT scantok id`) makes any `id` a
            // TK_STRING, independent of the double-quoted-string setting.
            Some(Token::Ident(name)) => Expr::Literal(Literal::Str(name)),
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

    /// Parse an identifier (a bare word or a quoted identifier).
    fn ident(&mut self) -> Result<String> {
        match self.advance() {
            Some(Token::Word(w)) => {
                // A bare word that is one of SQLite's reserved keywords cannot be
                // used as a name (`CREATE TABLE t(select)` → `near "select":
                // syntax error`); a quoted identifier (`"select"`) still can.
                if is_reserved_name(&w.to_ascii_lowercase()) {
                    return Err(self.syntax_error(self.pos - 1));
                }
                self.rename_map(&w, self.pos - 1);
                Ok(w)
            }
            Some(Token::Ident(i)) => {
                self.rename_map(&i, self.pos - 1);
                Ok(i)
            }
            None => Err(Error::Parse("incomplete input".into())),
            _ => Err(self.syntax_error(self.pos - 1)),
        }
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
                Token::Word(w) if !is_reserved_name(&w.to_ascii_lowercase()) => (s.start, s.end),
                _ => return None,
            },
            None => return None,
        };
        self.pos += 1;
        Some(String::from(&self.source[start..end]))
    }

    // ---- statements ---------------------------------------------------------

    fn statement(&mut self) -> Result<Statement> {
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
            let _ = self.eat_kw("transaction");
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
            let name = self.ident()?;
            return Ok(Statement::Attach { file, name });
        }
        if self.eat_kw("detach") {
            // `DETACH [DATABASE] <name>`.
            let _ = self.eat_kw("database");
            let name = self.ident()?;
            return Ok(Statement::Detach(name));
        }
        Err(self.err("unrecognized statement"))
    }

    /// Parse a statement that begins with a `WITH …` common-table-expression
    /// clause. The clause may prefix either a `SELECT` or an `INSERT … SELECT`.
    fn with_prefixed(&mut self) -> Result<Statement> {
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
        if let Some(Token::Word(w)) = self.peek() {
            let w = w.clone();
            self.pos += 1;
            // A `.` here would make a schema-qualified argument (`main.t`), which
            // SQLite does not accept — the error points at the dot.
            if matches!(self.peek(), Some(Token::Dot)) {
                return Err(self.err("syntax error"));
            }
            return Ok(Expr::Column {
                schema: None,
                table: None,
                column: w,
                quoted: false,
                span: Span::none(),
            });
        }
        self.expr()
    }

    /// Parse the body of a `WITH [RECURSIVE] cte, …` clause, assuming the `WITH`
    /// keyword has already been consumed. Returns the parsed CTE definitions.
    /// Shared by `SELECT` and the `WITH …`-prefixed DML statements.
    fn parse_cte_list(&mut self) -> Result<Vec<Cte>> {
        // `RECURSIVE` is accepted as a keyword but recursion is not yet run.
        let _ = self.eat_kw("recursive");
        let mut ctes = Vec::new();
        loop {
            let name = self.ident()?;
            let mut columns = Vec::new();
            if self.eat(&Token::LParen) {
                columns.push(self.ident()?);
                while self.eat(&Token::Comma) {
                    columns.push(self.ident()?);
                }
                self.expect(&Token::RParen)?;
            }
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
        Ok(Box::new(self.select()?))
    }

    /// Parse a (possibly `WITH`-prefixed) query, leaving its SQLite
    /// `heightOfSelect` in [`Parser::last_h`].
    #[inline(never)]
    fn select(&mut self) -> Result<Select> {
        if !self.eat_kw("with") {
            return self.select_body();
        }
        let ctes = self.parse_cte_list()?;
        // `WITH wqlist selectnowith`.
        let _guard = self.enter(2)?;
        let mut sel = self.select_body()?;
        sel.ctes = ctes;
        Ok(sel)
    }

    /// Parse a SELECT/VALUES query body — the query core(s), any compound
    /// continuations, and the trailing `ORDER BY`/`LIMIT`/`OFFSET` — without a
    /// leading `WITH` clause (the caller attaches CTEs to the returned select).
    #[inline(never)]
    fn select_body(&mut self) -> Result<Select> {
        crate::util::stack::check()?;
        // First query core, then any compound continuations (left-associative).
        // Track whether the *last* core parsed is a `VALUES` clause: SQLite's
        // grammar attaches `ORDER BY`/`LIMIT` only to the `SELECT` form of a query
        // core, never the `VALUES` form, so a trailing `VALUES` core leaves no slot
        // for them (`VALUES (1),(2) ORDER BY 1` is `near "ORDER": syntax error`).
        let d0 = self.depth.get();
        let mut last_is_values = self.check_kw("values");
        let mut outer = self.select_core()?;
        // SQLite's `heightOfSelect`: the tallest expression of any arm.
        let mut h = self.last_h;
        let mut terms = 1usize;
        while let Some(op) = self.compound_op() {
            last_is_values = self.check_kw("values");
            // `selectnowith multiselect_op oneselect`.
            let g = self.at_depth(d0, 2)?;
            let right = self.select_core()?;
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
            let g = self.at_depth(d0, 9)?;
            outer.order_by_spans.push(self.next_span());
            outer.order_by.push(self.order_term()?);
            h = h.max(self.last_h);
            drop(g);
            while self.eat(&Token::Comma) {
                let _g = self.at_depth(d0, 11)?;
                outer.order_by_spans.push(self.next_span());
                outer.order_by.push(self.order_term()?);
                h = h.max(self.last_h);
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
            let op = match op {
                CompoundOp::Union => "UNION",
                CompoundOp::UnionAll => "UNION ALL",
                CompoundOp::Intersect => "INTERSECT",
                CompoundOp::Except => "EXCEPT",
            };
            return Err(Error::Parse(alloc::format!(
                "{clause} clause should come after {op} not before"
            )));
        }
        // `SQLITE_LIMIT_COMPOUND_SELECT`, which SQLite does not apply to a
        // compound ending in a (multi-row) `VALUES` clause.
        let max_terms = self.limits.compound_select;
        if max_terms > 0 && terms > max_terms as usize && !last_is_values {
            return Err(Error::Parse("too many terms in compound SELECT".into()));
        }
        self.last_h = h;
        Ok(outer)
    }

    /// Record a deferred `CREATE TRIGGER` body grammar violation, first-wins.
    /// SQLite parses a trigger's body steps only after resolving its target, so a
    /// missing-table / system-table / timing-mismatch error must outrank any body
    /// syntax error; recording the violation here (instead of throwing it at parse
    /// time) lets [`exec`](crate::connection) surface it at the right precedence. The
    /// first violation in body source order wins. Outside a body this is a no-op.
    fn record_trigger_body_err(&mut self, msg: String) {
        if self.in_trigger_body {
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
    fn note_trigger_body_qualified_target(&mut self, schema: &Option<String>) {
        if schema.is_some() && self.in_trigger_body && self.trigger_body_err.is_none() {
            self.trigger_body_err = Some(
                "qualified table names are not allowed on INSERT, UPDATE, and \
                 DELETE statements within triggers"
                    .into(),
            );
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
    #[inline(never)]
    fn select_core(&mut self) -> Result<Select> {
        if self.check_kw("values") {
            return self.values_core();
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
            group_by_spans.push(self.next_span());
            group_by.push(self.expr()?);
            h = h.max(self.last_h);
            drop(g);
            while self.eat(&Token::Comma) {
                let _g = self.at_depth(d0, 9)?;
                group_by_spans.push(self.next_span());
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
                let name = self.ident()?;
                self.expect_kw("as")?;
                let spec = self.window_paren_spec()?;
                window_defs.push((name, spec));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            resolve_window_def_chains(&mut window_defs)?;
        }

        self.last_h = h;
        Ok(Select {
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
        })
    }

    /// Parse a `VALUES (…), (…), …` query, desugared to a `SELECT` of the first
    /// row `UNION ALL`-ed with the rest. Columns are named `column1`, `column2`,
    /// … as SQLite does.
    #[inline(never)]
    fn values_core(&mut self) -> Result<Select> {
        self.expect_kw("values")?;
        let mut rows = Vec::new();
        rows.push(self.value_row()?);
        let mut h = self.last_h;
        while self.eat(&Token::Comma) {
            // `values COMMA LP nexprlist`.
            let _g = self.enter(2)?;
            rows.push(self.value_row()?);
            h = h.max(self.last_h);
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
        if self.eat(&Token::Star) {
            return Ok(ResultColumn::Wildcard);
        }
        // `table.*` ?  This is a speculative lookahead: a leading reserved word
        // (e.g. `CASE`) makes `ident()` fail, in which case it is not a `table.*`
        // and we fall through to parse the expression normally.
        if let Some(Token::Word(_)) | Some(Token::Ident(_)) = self.peek() {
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

    #[inline(never)]
    fn tables_clause(&mut self) -> Result<FromClause> {
        let first = self.table_ref()?;
        let mut joins = Vec::new();
        loop {
            if self.eat(&Token::Comma) {
                let table = self.table_ref()?;
                joins.push(Join {
                    kind: JoinKind::Inner,
                    table,
                    on: None,
                    natural: false,
                    using: Vec::new(),
                    cross: false,
                });
                continue;
            }
            // An optional `NATURAL` prefixes the join type.
            let natural = self.eat_kw("natural");
            let mut cross = false;
            let kind = if self.eat_kw("left") {
                let _ = self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Left
            } else if self.eat_kw("right") {
                let _ = self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Right
            } else if self.eat_kw("full") {
                let _ = self.eat_kw("outer");
                self.expect_kw("join")?;
                JoinKind::Full
            } else if self.eat_kw("inner") {
                self.expect_kw("join")?;
                JoinKind::Inner
            } else if self.eat_kw("cross") {
                cross = true;
                self.expect_kw("join")?;
                JoinKind::Inner
            } else if self.eat_kw("join") {
                JoinKind::Inner
            } else if natural {
                // SQLite's grammar treats `NATURAL <non-join>` as a premature
                // end of the join clause rather than a syntax error at the
                // stray token.
                return Err(Error::Parse("incomplete input".into()));
            } else {
                break;
            };
            let table = self.table_ref()?;
            // `ON <expr>` or `USING (col, …)` — at most one, and neither with
            // NATURAL.
            let mut on = None;
            let mut using = Vec::new();
            if self.eat_kw("on") {
                if natural {
                    return Err(Error::Parse(
                        "a NATURAL join may not have an ON or USING clause".into(),
                    ));
                }
                // `stl_prefix nm dbnm as ON expr`.
                let _g = self.enter(5)?;
                on = Some(self.expr()?);
            } else if self.eat_kw("using") {
                if natural {
                    return Err(Error::Parse(
                        "a NATURAL join may not have an ON or USING clause".into(),
                    ));
                }
                self.expect(&Token::LParen)?;
                using.push(self.ident()?);
                while self.eat(&Token::Comma) {
                    using.push(self.ident()?);
                }
                self.expect(&Token::RParen)?;
            }
            joins.push(Join {
                kind,
                table,
                on,
                natural,
                using,
                cross,
            });
        }
        Ok(FromClause { first, joins })
    }

    #[inline(never)]
    fn table_ref(&mut self) -> Result<TableRef> {
        if self.eat(&Token::LParen) {
            // `stl_prefix LP` on the parser stack.
            let guard = self.enter(2)?;
            // A derived table: `(SELECT …) [AS] alias`.
            if self.check_kw("select") || self.check_kw("with") || self.check_kw("values") {
                let select = self.select_boxed()?;
                drop(guard);
                self.expect(&Token::RParen)?;
                let alias = self.opt_alias()?;
                return Ok(TableRef {
                    name: String::new(),
                    schema: None,
                    alias,
                    subquery: Some(select),
                    index_hint: None,
                    tvf_args: None,
                });
            }
            // Otherwise the parens wrap a `table-or-subquery` (SQLite allows
            // redundant parentheses around a single FROM element, e.g.
            // `((SELECT 1) x)` or `((t))`). Recurse, then require `)`: a `,` or
            // JOIN keyword here would start a parenthesized *join group*, which
            // the executor's flat join model does not represent yet, so we let
            // it surface as a parse error rather than mis-parse it.
            let mut inner = self.table_ref()?;
            drop(guard);
            self.expect(&Token::RParen)?;
            // An alias written outside the parens overrides any inner one.
            if let Some(alias) = self.opt_alias()? {
                inner.alias = Some(alias);
            }
            // A trailing index hint binds to the (now un-parenthesized) element.
            if inner.index_hint.is_none() {
                inner.index_hint = self.index_hint()?;
            }
            return Ok(inner);
        }
        // `[schema .] name` — a `.` qualifier names the database to resolve in.
        let mut name = self.ident()?;
        let mut schema = None;
        if self.eat(&Token::Dot) {
            schema = Some(name);
            name = self.ident()?;
        }
        // A table-valued function: `name(args)` as a FROM source.
        let tvf_args = if self.eat(&Token::LParen) {
            // `stl_prefix nm dbnm LP exprlist`.
            let _g = self.enter(4)?;
            let mut args = Vec::new();
            if !self.check(&Token::RParen) {
                args.push(self.expr()?);
                while self.eat(&Token::Comma) {
                    args.push(self.expr()?);
                }
            }
            self.expect(&Token::RParen)?;
            Some(args)
        } else {
            None
        };
        let alias = self.opt_alias()?;
        let index_hint = self.index_hint()?;
        Ok(TableRef {
            name,
            schema,
            alias,
            subquery: None,
            index_hint,
            tvf_args,
        })
    }

    /// Parse an optional `INDEXED BY name` / `NOT INDEXED` hint after a table.
    fn index_hint(&mut self) -> Result<Option<IndexHint>> {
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
        if matches!(self.peek(), Some(Token::Word(_)) | Some(Token::Ident(_))) {
            let _ = self.ident()?;
        }
        Ok(())
    }

    fn insert(&mut self) -> Result<Insert> {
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
                    let _ = self.advance(); // ABORT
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
        } else {
            self.expect_kw("values")?;
            let mut rows = Vec::new();
            rows.push(self.value_row()?);
            while self.eat(&Token::Comma) {
                rows.push(self.value_row()?);
            }
            InsertSource::Values(rows)
        };
        let upsert = self.upsert_clause()?;
        // A trigger body's INSERT may not use RETURNING — `cannot use RETURNING in
        // a trigger` (a fixed message, unlike the `near "RETURNING"` that a body
        // UPDATE/DELETE RETURNING gives). Recorded for deferred surfacing.
        if self.check_kw("returning") {
            self.record_trigger_body_err("cannot use RETURNING in a trigger".into());
        }
        let returning = self.returning_clause()?;
        self.note_trigger_body_qualified_target(&schema);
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
        })
    }

    /// Parse an optional `ON CONFLICT [(target) [WHERE …]] DO {NOTHING | UPDATE …}`.
    fn upsert_clause(&mut self) -> Result<Vec<Upsert>> {
        let mut clauses = Vec::new();
        // SQLite permits a chain of `ON CONFLICT … DO …` clauses with distinct
        // targets; only the last may be target-less.
        while self.eat_kw("on") {
            self.expect_kw("conflict")?;
            let mut target = Vec::new();
            let mut target_spans = Vec::new();
            let mut target_where = None;
            if self.eat(&Token::LParen) {
                target_spans.push(self.next_span());
                target.push(self.ident()?);
                while self.eat(&Token::Comma) {
                    target_spans.push(self.next_span());
                    target.push(self.ident()?);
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
                let mut assignments = Vec::new();
                loop {
                    let col = self.ident()?;
                    self.expect(&Token::Eq)?;
                    let value = self.expr()?;
                    assignments.push((col, value));
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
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
            clauses.push(Upsert {
                target,
                target_where,
                action,
                target_spans,
            });
        }
        Ok(clauses)
    }

    /// Parse an optional `RETURNING <result columns>`; empty when absent.
    fn returning_clause(&mut self) -> Result<Vec<ResultColumn>> {
        if !self.eat_kw("returning") {
            return Ok(Vec::new());
        }
        let mut cols = Vec::new();
        cols.push(self.result_column()?);
        while self.eat(&Token::Comma) {
            cols.push(self.result_column()?);
        }
        // SQLite forbids a `TABLE.*` wildcard in `RETURNING` (a bare `*` is
        // fine), rejecting it at prepare time for INSERT/UPDATE/DELETE alike.
        if cols
            .iter()
            .any(|c| matches!(c, ResultColumn::TableWildcard(_)))
        {
            return Err(Error::Error(
                "RETURNING may not use \"TABLE.*\" wildcards".into(),
            ));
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
                self.expect(&Token::LParen)?;
                if self.check_kw("select") || self.check_kw("values") || self.check_kw("with") {
                    let select = self.select_boxed()?;
                    self.expect(&Token::RParen)?;
                    row_assignment_at.push(assignments.len());
                    row_assignments.push((cols, select));
                } else {
                    let mut exprs = alloc::vec![self.expr()?];
                    while self.eat(&Token::Comma) {
                        exprs.push(self.expr()?);
                    }
                    self.expect(&Token::RParen)?;
                    if cols.len() != exprs.len() {
                        // SQLite reports this as a semantic error (no parse
                        // location), with the same wording it uses when a
                        // `(c1,…) = (SELECT …)` row value has the wrong width.
                        return Err(Error::Error(alloc::format!(
                            "{} columns assigned {} values",
                            cols.len(),
                            exprs.len()
                        )));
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
        let returning_idx = self.check_kw("returning").then_some(self.pos);
        let returning = self.returning_clause()?;
        if let Some(idx) = returning_idx {
            let msg = self.near_msg(idx);
            self.record_trigger_body_err(msg);
        }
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
        let where_clause = if self.eat_kw("where") {
            Some(self.expr()?)
        } else {
            None
        };
        // A trigger body's `DELETE … RETURNING` is `near "RETURNING": syntax
        // error` (recorded, first-wins), preceding the row-limit check.
        let returning_idx = self.check_kw("returning").then_some(self.pos);
        let returning = self.returning_clause()?;
        if let Some(idx) = returning_idx {
            let msg = self.near_msg(idx);
            self.record_trigger_body_err(msg);
        }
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
        self.expect_kw("create")?;
        let unique = self.eat_kw("unique");
        // `TEMP`/`TEMPORARY` before TABLE/VIEW/TRIGGER routes the object to the
        // `temp` database (modeled as a `schema = "temp"` qualifier).
        let temp = self.eat_kw("temp") || self.eat_kw("temporary");
        if self.eat_kw("table") {
            if unique {
                return Err(self.err("UNIQUE is not valid for CREATE TABLE"));
            }
            let mut ct = self.create_table()?;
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
                cv.schema = temp_object_schema(
                    cv.schema.take(),
                    "temporary table name must be unqualified",
                )?;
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
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        // `pName`, the (unqualified) name token: where `%T` puts the caret.
        let name_off = self
            .pos
            .checked_sub(1)
            .and_then(|i| self.tokens.get(i))
            .map_or(0, |s| s.start);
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
        // SQLite accepts a schema-qualified target table (`ON db.t`). The database
        // must be the trigger's own — a non-TEMP trigger can only reference objects
        // in its own database (a TEMP trigger may reference any) — otherwise it is
        // `trigger <name> cannot reference objects in database <db>`. When the
        // schema agrees the bare table name resolves there, so the qualifier is
        // dropped; the caret points at the trigger name (`%T` of `pName`).
        let (table_schema, table) = self.qualified_name()?;
        if let Some(tsch) = &table_schema
            && !temp
            && !self.schema_text
            && !tsch.eq_ignore_ascii_case(schema.as_deref().unwrap_or("main"))
        {
            return Err(Error::ParseAt(
                format!("trigger {name} cannot reference objects in database {tsch}"),
                name_off,
            ));
        }
        if self.eat_kw("for") {
            self.expect_kw("each")?;
            self.expect_kw("row")?;
        }
        let when = if self.eat_kw("when") {
            Some(self.expr()?)
        } else {
            None
        };
        self.expect_kw("begin")?;
        let mut body = Vec::new();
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
            let stmt = self.statement()?;
            body.push(stmt);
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
        if body.is_empty() && body_error.is_none() {
            body_error = Some(self.near_msg(self.pos));
        }
        if body.is_empty() && body_error_temp.is_none() {
            body_error_temp = Some(self.near_msg(self.pos));
        }
        self.expect_kw("end")?;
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
        })
    }

    fn create_view(&mut self) -> Result<CreateView> {
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        let mut columns = Vec::new();
        if self.eat(&Token::LParen) {
            columns.push(self.ident()?);
            while self.eat(&Token::Comma) {
                columns.push(self.ident()?);
            }
            self.expect(&Token::RParen)?;
        }
        self.expect_kw("as")?;
        let select = self.select_boxed()?;
        Ok(CreateView {
            if_not_exists,
            schema,
            name,
            columns,
            select,
        })
    }

    fn create_virtual_table(&mut self) -> Result<CreateVirtualTable> {
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        self.expect_kw("using")?;
        let module = self.ident()?;
        let mut args = Vec::new();
        if self.eat(&Token::LParen) {
            // SQLite passes the module arguments to the module verbatim; we don't
            // evaluate them as expressions. Capture each comma-separated argument
            // as a string, reassembling the raw token text. A bare comma at depth
            // zero separates arguments; nested parentheses are kept within an arg.
            if !self.check(&Token::RParen) {
                loop {
                    args.push(self.vtab_arg()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
            }
            self.expect(&Token::RParen)?;
        }
        Ok(CreateVirtualTable {
            if_not_exists,
            schema,
            name,
            module,
            args,
        })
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
        let text = String::from(self.source.get(start..end).unwrap_or("").trim());
        if text.is_empty() {
            return Err(self.err("empty virtual-table argument"));
        }
        Ok(text)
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
        let if_not_exists = self.if_not_exists()?;
        let (schema, name) = self.qualified_name()?;
        // `CREATE TABLE name AS SELECT …`.
        if self.eat_kw("as") {
            let select = self.select_boxed()?;
            return Ok(CreateTable {
                if_not_exists,
                name,
                schema,
                columns: Vec::new(),
                constraints: Vec::new(),
                bad_table_option: None,
                without_rowid: false,
                strict: false,
                as_select: Some(select),
            });
        }
        self.expect(&Token::LParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        let mut seen_constraint = false;
        loop {
            // SQLite requires the list to begin with a column definition: a table
            // constraint may only follow at least one column, so a leading
            // constraint keyword (`CREATE TABLE t(check(…))`) is a `near "KW"`
            // syntax error rather than a constraint-only table.
            if self.starts_table_constraint() && !columns.is_empty() {
                seen_constraint = true;
                if let Some(tc) = self.table_constraint()? {
                    constraints.push(tc);
                }
            } else if seen_constraint {
                // Once a table constraint appears every following item must also be
                // one: a column definition after a constraint (`CREATE TABLE t(a,
                // CHECK(a>0), b)`) is a `near "<col>": syntax error` in SQLite.
                return Err(self.err("column definition after a table constraint"));
            } else {
                columns.push(self.column_def()?);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        // Table options after the column list: a possibly-empty, comma-separated
        // list of `WITHOUT ROWID` and/or `STRICT`, in any order. SQLite reports
        // any *other* name in option position (a bare word, a quoted identifier,
        // or a string literal) as `unknown table option: NAME` — rendered
        // verbatim, including quotes — while a non-name token there is a plain
        // `near "TOKEN"` syntax error left to the caller. The unknown name is
        // recorded rather than rejected here so the executor can apply SQLite's
        // check order (the STRICT datatype check wins; see `exec_create_table`).
        let mut without_rowid = false;
        let mut strict = false;
        let mut bad_table_option = None;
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
            } else {
                break;
            }
            if !self.eat(&Token::Comma) {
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
        })
    }

    fn column_def(&mut self) -> Result<ColumnDef> {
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
        if matches!(self.peek(), Some(Token::Word(_)) | Some(Token::Ident(_)))
            && !is_column_constraint_kw(self.peek())
        {
            // Capture the type's verbatim source span — including any
            // `(length[, scale])` — so `VARCHAR(10)` / `DECIMAL(4,2)` keep
            // their parameters, as SQLite reports them in table_info. A quoted
            // type name (`"weird type"`) is accepted too.
            let start_pos = self.pos;
            let start = self.tokens.get(self.pos).map(|s| s.start);
            self.advance(); // first type word
            while matches!(self.peek(), Some(Token::Word(_)) | Some(Token::Ident(_)))
                && !is_column_constraint_kw(self.peek())
            {
                self.advance();
            }
            let had_paren = self.eat(&Token::LParen);
            if had_paren {
                while !self.check(&Token::RParen) && !self.at_end() {
                    self.advance();
                }
                self.expect(&Token::RParen)?;
            }
            // A lone quoted identifier (`"weird type"`) is the unquoted token
            // value; everything else is the verbatim span (preserving `(10)`).
            let single_ident = (!had_paren && self.pos == start_pos + 1)
                .then(|| match &self.tokens[start_pos].token {
                    Token::Ident(s) => Some(s.clone()),
                    _ => None,
                })
                .flatten();
            type_name = single_ident.or_else(|| match (start, self.tokens.get(self.pos - 1)) {
                (Some(s), Some(last)) if s <= last.end && last.end <= self.source.len() => {
                    Some(String::from(self.source[s..last.end].trim()))
                }
                _ => None,
            });
        }
        let mut constraints = Vec::new();
        // A `CONSTRAINT <name>` prefix names the constraint that follows; SQLite
        // uses it in a CHECK violation message. Carried to the next kind.
        let mut pending_name: Option<String> = None;
        loop {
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
                let on_conflict = self.eat_conflict_clause();
                let autoincrement = self.eat_kw("autoincrement");
                constraints.push(ColumnConstraint::PrimaryKey {
                    descending,
                    autoincrement,
                    on_conflict,
                });
            } else if self.eat_kw("not") {
                self.expect_kw("null")?;
                let on_conflict = self.eat_conflict_clause();
                constraints.push(ColumnConstraint::NotNull(on_conflict));
            } else if self.eat_kw("null") {
                // A bare NULL (explicitly nullable): no constraint to record.
            } else if self.eat_kw("unique") {
                let on_conflict = self.eat_conflict_clause();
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
                constraints.push(ColumnConstraint::Default(e, text));
            } else if self.eat_kw("collate") {
                constraints.push(ColumnConstraint::Collate(self.ident()?));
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
                let _ = self.eat_kw("always");
                self.expect_kw("as")?;
                constraints.push(self.generated_column()?);
            } else if self.eat_kw("as") {
                constraints.push(self.generated_column()?);
            } else {
                break;
            }
        }
        Ok(ColumnDef {
            name,
            type_name,
            constraints,
        })
    }

    /// Parse the tail of a generated-column clause, after `AS`:
    /// `(expr) [STORED|VIRTUAL]`.
    fn generated_column(&mut self) -> Result<ColumnConstraint> {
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
        // `CONSTRAINT <name>` names the constraint; SQLite uses the name in a
        // CHECK violation message (`CHECK constraint failed: <name>`).
        let name = if self.eat_kw("constraint") {
            Some(self.ident()?)
        } else {
            None
        };
        if self.eat_kw("primary") {
            self.expect_kw("key")?;
            let cols = self.paren_columns_dir()?;
            let oc = self.eat_conflict_clause();
            Ok(Some(TableConstraint::PrimaryKey(cols, oc)))
        } else if self.eat_kw("unique") {
            let cols = self.paren_columns_dir()?;
            let oc = self.eat_conflict_clause();
            Ok(Some(TableConstraint::Unique(cols, oc)))
        } else if self.eat_kw("check") {
            self.expect(&Token::LParen)?;
            let start = self.tokens.get(self.pos).map(|s| s.start);
            let e = self.expr()?;
            // The label is the constraint name if given, else the verbatim expr.
            let label = name.or_else(|| self.span_text(start));
            self.expect(&Token::RParen)?;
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
    fn eat_conflict_clause(&mut self) -> OnConflict {
        if self.eat_kw("on") {
            let _ = self.eat_kw("conflict");
            let action = if self.eat_kw("replace") {
                OnConflict::Replace
            } else if self.eat_kw("ignore") {
                OnConflict::Ignore
            } else if self.eat_kw("fail") {
                OnConflict::Fail
            } else if self.eat_kw("rollback") {
                OnConflict::Rollback
            } else {
                let _ = self.eat_kw("abort");
                OnConflict::Abort
            };
            return action;
        }
        OnConflict::Abort
    }

    /// Parse the tail of a `REFERENCES` clause (target table, optional parent
    /// columns, and `ON DELETE/UPDATE …` / `MATCH …` / `DEFERRABLE …` actions)
    /// into a [`ForeignKey`], given the child `columns`.
    fn parse_fk_clause(&mut self, columns: Vec<String>) -> Result<ForeignKey> {
        let ref_table = self.ident()?;
        let ref_columns = if self.check(&Token::LParen) {
            self.paren_columns()?
        } else {
            Vec::new()
        };
        let mut on_delete = FkAction::default();
        let mut on_update = FkAction::default();
        let mut initially_deferred = false;
        loop {
            if self.eat_kw("on") {
                let is_delete = self.eat_kw("delete");
                if !is_delete {
                    let _ = self.eat_kw("update");
                }
                let action = if self.eat_kw("set") {
                    if self.eat_kw("null") {
                        FkAction::SetNull
                    } else {
                        let _ = self.eat_kw("default");
                        FkAction::SetDefault
                    }
                } else if self.eat_kw("cascade") {
                    FkAction::Cascade
                } else if self.eat_kw("restrict") {
                    FkAction::Restrict
                } else if self.eat_kw("no") {
                    let _ = self.eat_kw("action");
                    FkAction::NoAction
                } else {
                    FkAction::NoAction
                };
                if is_delete {
                    on_delete = action;
                } else {
                    on_update = action;
                }
            } else if self.eat_kw("match") {
                let _ = self.advance();
            } else if self.eat_kw("not") {
                // `NOT DEFERRABLE [INITIALLY …]` — always checked immediately.
                let _ = self.eat_kw("deferrable");
                if self.eat_kw("initially") {
                    let _ = self.advance();
                }
                initially_deferred = false;
            } else if self.eat_kw("deferrable") {
                // `DEFERRABLE` defaults to `INITIALLY IMMEDIATE`; only
                // `INITIALLY DEFERRED` actually defers the check to COMMIT.
                if self.eat_kw("initially") {
                    initially_deferred = self.eat_kw("deferred");
                    if !initially_deferred {
                        let _ = self.eat_kw("immediate");
                    }
                }
            } else {
                break;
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
    fn paren_columns(&mut self) -> Result<Vec<String>> {
        self.expect(&Token::LParen)?;
        let mut names = Vec::new();
        loop {
            names.push(self.ident()?);
            if self.eat_kw("collate") {
                let _ = self.ident()?;
            }
            let _ = self.eat_kw("asc") || self.eat_kw("desc");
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
    fn paren_columns_dir(&mut self) -> Result<Vec<(String, bool)>> {
        self.expect(&Token::LParen)?;
        let mut cols = Vec::new();
        loop {
            let name = self.ident()?;
            if self.eat_kw("collate") {
                let _ = self.ident()?;
            }
            let descending = if self.eat_kw("desc") {
                true
            } else {
                let _ = self.eat_kw("asc");
                false
            };
            cols.push((name, descending));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(cols)
    }

    fn create_index(&mut self, unique: bool) -> Result<CreateIndex> {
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
        self.expect_kw("alter")?;
        self.expect_kw("table")?;
        let (schema, table) = self.qualified_name()?;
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
            let _ = self.eat_kw("column");
            let start = self.tokens.get(self.pos).map(|s| s.start);
            let cd = self.column_def()?;
            AlterAction::AddColumn(cd, self.span_text(start))
        } else if self.eat_kw("drop") {
            let _ = self.eat_kw("column");
            AlterAction::DropColumn(self.ident()?)
        } else {
            return Err(self.err("expected RENAME, ADD, or DROP after ALTER TABLE"));
        };
        Ok(Alter {
            schema,
            table,
            action,
        })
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
        let mut lh = self.last_h;
        loop {
            // A postfix COLLATE binds tighter than any binary operator, so it
            // applies to the operand just completed (`x COLLATE NOCASE = y`,
            // `(…) COLLATE C`, `x IN (…) COLLATE C`).
            if BP_COLLATE >= *cur_min && self.check_kw("collate") {
                self.pos += 1;
                let collation = self.ident()?;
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
                    InfixOp::Binary(b) => {
                        self.pos += 1;
                        (Pending::Binary(left, lh, b), 2)
                    }
                    InfixOp::Is => {
                        self.pos += 1; // IS
                        let negated = self.eat_kw("not");
                        if self.eat_kw("null") {
                            left = fold_is_null(left, negated);
                            lh = if matches!(left, Expr::Literal(_)) {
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
                        (Pending::Binary(left, lh, b), cost)
                    }
                    InfixOp::Func { name, negated } => {
                        self.pos += 1; // the operator keyword
                        (Pending::FuncOp(left, lh, name, negated), 2)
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
                        let Some(Token::Word(w)) = self.advance() else {
                            unreachable!("checked above");
                        };
                        let pending = if w.eq_ignore_ascii_case("glob") {
                            Pending::NotGlob(left, lh)
                        } else if w.eq_ignore_ascii_case("match") {
                            Pending::FuncOp(left, lh, "match", true)
                        } else {
                            Pending::FuncOp(left, lh, "regexp", true)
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
                Pending::Binary(l, h, b) => {
                    // `sqlite3ExprAnd`: an AND with a literal `0` operand and no
                    // function call on either side folds to `0` at parse time.
                    if b == BinaryOp::And
                        && (is_false_literal(&l) || is_false_literal(&left))
                        && !has_func(&l)
                        && !has_func(&left)
                    {
                        left = Expr::Literal(Literal::Integer(0));
                        lh = 1;
                    } else {
                        left = Expr::Binary {
                            op: b,
                            left: Box::new(l),
                            right: Box::new(left),
                        };
                        lh = lh.max(h) + 1;
                    }
                }
                Pending::FuncOp(l, h, name, negated) => {
                    left = self.func_operator(name, l, left, negated)?;
                    lh = lh.max(h) + 1 + u32::from(negated);
                }
                Pending::NotGlob(l, h) => {
                    left = Expr::Unary {
                        op: UnaryOp::Not,
                        expr: Box::new(Expr::Binary {
                            op: BinaryOp::Glob,
                            left: Box::new(l),
                            right: Box::new(left),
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
        self.last_h = 1;
        let Some(tok) = self.advance() else {
            return Err(Error::Parse("incomplete input".into()));
        };
        match tok {
            Token::Integer(i) => Ok(Expr::Literal(Literal::Integer(i))),
            // `-9223372036854775808` (possibly after whitespace) is exactly
            // i64::MIN — fold it into an integer literal like SQLite, rather
            // than negating the real that `2^63` would otherwise produce.
            // (SQLite's tree still holds the minus: height 2.) `expr_bp` only
            // leaves a minus to this point when `2^63` follows.
            Token::Minus => {
                self.expect(&Token::Int2Pow63)?;
                self.last_h = 2;
                Ok(Expr::Literal(Literal::Integer(i64::MIN)))
            }
            // `2^63` used positively is a real, like any i64-overflowing integer.
            Token::Int2Pow63 => Ok(Expr::Literal(Literal::Real(9223372036854775808.0))),
            Token::HexTooBig(_) => {
                // Recorded (unless its unary minus already did), not raised:
                // see `Parser::hex_err`. The placeholder is never coded.
                if self.hex_neg_lit != Some(self.pos - 1) {
                    self.hex_err = Some(self.hex_too_big(false, self.pos - 1));
                }
                Ok(Expr::Literal(Literal::Integer(0)))
            }
            Token::Float(f) => Ok(Expr::Literal(Literal::Real(f))),
            Token::Str(s) => Ok(Expr::Literal(Literal::Str(s))),
            Token::RawStr(b) => {
                self.last_h = 2;
                Ok(raw_text_literal(b))
            }
            Token::Blob(b) => Ok(Expr::Literal(Literal::Blob(b))),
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
                return Expr::Parameter(p);
            }
            if self.register_ref.is_none() {
                let s = &self.tokens[self.pos - 1];
                self.register_ref = Some(RegisterRef {
                    msg: format!("near \"{}\": syntax error", &self.source[s.start..s.end]),
                    offset: s.start,
                    trigger_idx: self.pos,
                });
            }
            return Expr::Literal(Literal::Null);
        }
        // `?N` outside `1..=SQLITE_MAX_VARIABLE_NUMBER` (the lexer's `?0`):
        // `sqlite3ExprAssignVarNumber`'s error, raised from the same reduce
        // action as the register reference above, so resolved the same way
        // (it records the variable's offset for the caret).
        if p == crate::sql::token::Param::Numbered(0) {
            if self.register_ref.is_none() {
                self.register_ref = Some(RegisterRef {
                    msg: "variable number must be between ?1 and ?32766".into(),
                    offset: self.tokens[self.pos - 1].start,
                    trigger_idx: self.pos,
                });
            }
            return Expr::Literal(Literal::Null);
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
        Expr::Parameter(p)
    }

    /// `( select )` as a scalar subquery; the `(` is consumed.
    #[inline(never)]
    fn paren_subquery(&mut self) -> Result<Expr> {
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
        let lw = w.to_ascii_lowercase();
        match lw.as_str() {
            "null" => Ok(Expr::Literal(Literal::Null)),
            "true" => Ok(Expr::Literal(Literal::Boolean(true))),
            "false" => Ok(Expr::Literal(Literal::Boolean(false))),
            // SQL date/time keywords (UTC), equivalent to the
            // `date`/`time`/`datetime` functions on `'now'`.
            "current_date" | "current_time" | "current_timestamp" => {
                Ok(now_datetime_fn(&w, self.prev_span()))
            }
            "case" => self.case_expr(),
            "cast" => self.cast_expr(),
            "raise" if self.check(&Token::LParen) => self.raise_expr(),
            "exists" => self.exists_expr(),
            // `ALL`/`DISTINCT` are quantifiers, valid only after `SELECT`
            // or as the first token inside an aggregate call. In any other
            // (expression-operand) position SQLite rejects them as reserved
            // keywords, e.g. `1 > ALL (SELECT …)` → `near "ALL"`.
            "all" | "distinct" => Err(self.syntax_error(self.pos - 1)),
            _ if is_reserved_keyword(&lw) => Err(self.syntax_error(self.pos - 1)),
            _ => self.after_name(w, false, false),
        }
    }

    /// `EXISTS ( select )`; the `EXISTS` is consumed.
    #[inline(never)]
    fn exists_expr(&mut self) -> Result<Expr> {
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
        if !self.check(&Token::RParen) {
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
        reject_filter_on_nonaggregate_window(&name, &filter, &over)?;
        self.set_h(h)?;
        // SQLite implements `iif(...)`/`if(...)` as a CASE expression: the
        // arguments are `(when, then)` pairs with an optional trailing ELSE,
        // evaluated with short-circuit semantics so an untaken branch is never
        // run. Desugar here (for the plain scalar form only) so the multi-branch
        // forms `iif(c1,v1,c2,v2,…[,else])` work and a branch like
        // `iif(1,'a',<overflowing>)` does not error. Fewer than two arguments is
        // left to the function path, which raises the arity error.
        if (name.eq_ignore_ascii_case("iif") || name.eq_ignore_ascii_case("if"))
            && !distinct
            && order_by.is_empty()
            && filter.is_none()
            && over.is_none()
            && args.len() >= 2
        {
            let else_result = if args.len() % 2 == 1 {
                Some(Box::new(
                    args.pop().expect("odd arg count has a last element"),
                ))
            } else {
                None
            };
            let mut when_then = Vec::with_capacity(args.len() / 2);
            let mut it = args.into_iter();
            while let (Some(w), Some(t)) = (it.next(), it.next()) {
                when_then.push((w, t));
            }
            return Ok(Expr::Case {
                operand: None,
                when_then,
                else_result,
            });
        }
        if over.is_some()
            && args.len() >= 2
            && (name.eq_ignore_ascii_case("lag") || name.eq_ignore_ascii_case("lead"))
        {
            args[1] = lag_lead_offset_guard(core::mem::replace(
                &mut args[1],
                Expr::Literal(Literal::Null),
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
        if !self.eat_kw("over") {
            return Ok(None);
        }
        // `OVER window_name` references a named window; `OVER (…)` is inline.
        if !self.check(&Token::LParen) {
            let name = self.ident()?;
            return Ok(Some(WindowSpec {
                base_name: Some(name),
                ..WindowSpec::default()
            }));
        }
        Ok(Some(self.window_paren_spec()?))
    }

    /// Parse a parenthesized window spec `( [name] [PARTITION BY …] [ORDER BY …]
    /// [frame] )`. A leading bare name inherits a named window's spec.
    fn window_paren_spec(&mut self) -> Result<WindowSpec> {
        self.expect(&Token::LParen)?;
        let mut spec = WindowSpec::default();
        // An optional base window name (anything that isn't a clause keyword).
        if let Some(Token::Word(w)) = self.peek() {
            let lw = w.to_ascii_lowercase();
            if !matches!(
                lw.as_str(),
                "partition" | "order" | "rows" | "range" | "groups"
            ) {
                spec.base_name = Some(self.ident()?);
                spec.base_parenthesized = true;
            }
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
        let d0 = self.depth.get();
        let mut h = 0;
        let operand = if !self.check_kw("when") {
            let _g = self.at_depth(d0, 1)?; // `CASE expr`
            let e = self.expr()?;
            h = self.last_h;
            Some(Box::new(e))
        } else {
            None
        };
        let mut when_then = Vec::new();
        while self.eat_kw("when") {
            // `CASE case_operand [case_exprlist] WHEN expr THEN expr`.
            let extra = if when_then.is_empty() { 3 } else { 4 };
            let g = self.at_depth(d0, extra)?;
            let cond = self.expr()?;
            h = h.max(self.last_h);
            drop(g);
            self.expect_kw("then")?;
            let g = self.at_depth(d0, extra + 2)?;
            let result = self.expr()?;
            h = h.max(self.last_h);
            drop(g);
            when_then.push((cond, result));
        }
        if when_then.is_empty() {
            return Err(self.err("CASE requires at least one WHEN"));
        }
        let else_result = if self.eat_kw("else") {
            let _g = self.at_depth(d0, 4)?; // `CASE case_operand case_exprlist ELSE`
            let e = self.expr()?;
            h = h.max(self.last_h);
            Some(Box::new(e))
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

    #[inline(never)]
    fn cast_expr(&mut self) -> Result<Expr> {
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
        if let Some(Token::Word(_)) = self.peek() {
            type_name = self.ident()?;
            while let Some(Token::Word(_)) = self.peek() {
                type_name.push(' ');
                type_name.push_str(&self.ident()?);
            }
            if self.eat(&Token::LParen) {
                while !self.check(&Token::RParen) && !self.at_end() {
                    self.advance();
                }
                self.expect(&Token::RParen)?;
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
        self.expect(&Token::LParen)?;
        let action = self.ident()?.to_ascii_lowercase();
        let mut args = alloc::vec![Expr::Literal(Literal::Str(action.clone()))];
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
                    "match" => (
                        InfixOp::Func {
                            name: "match",
                            negated: false,
                        },
                        BP_EQ,
                    ),
                    "regexp" => (
                        InfixOp::Func {
                            name: "regexp",
                            negated: false,
                        },
                        BP_EQ,
                    ),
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
        let e = fold_is_null(left, negated);
        self.set_h(if matches!(e, Expr::Literal(_)) {
            1
        } else {
            lh + 1
        })?;
        Ok(e)
    }

    /// Build the function-call sugar `left OP right` ⇒ `name(right, left)`
    /// (SQLite's `MATCH`/`REGEXP`), wrapping in `NOT` when negated.
    fn func_operator(&self, name: &str, left: Expr, right: Expr, negated: bool) -> Result<Expr> {
        let call = Expr::Function {
            name: String::from(name),
            distinct: false,
            args: alloc::vec![right, left],
            star: false,
            filter: None,
            order_by: Vec::new(),
            over: None,
            span: Span::none(),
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
            },
            Some(esc) => Expr::Function {
                name: String::from("like"),
                distinct: false,
                args: alloc::vec![pattern, left, esc], // like(pattern, text, escape)
                star: false,
                filter: None,
                order_by: Vec::new(),
                over: None,
                span: Span::none(),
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
            Some(args)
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
        let d0 = self.depth.get();
        // Operands bind tighter than AND so BETWEEN's AND is not the boolean one.
        let g = self.at_depth(d0, 2)?; // `expr between_op expr`
        let low = self.expr_bp(BP_BIT)?;
        drop(g);
        let mut h = lh.max(self.last_h);
        self.expect_kw("and")?;
        let g = self.at_depth(d0, 4)?; // `expr between_op expr AND expr`
        let high = self.expr_bp(BP_BIT)?;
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
        name: &'static str,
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
            | "end"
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
            | "inner"
            | "left"
            | "right"
            | "cross"
            | "on"
            | "using"
            | "as"
            | "when"
            | "then"
            | "else"
            | "into"
            | "values"
            | "set"
            | "by"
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

fn is_column_constraint_kw(tok: Option<&Token>) -> bool {
    matches!(tok, Some(Token::Word(w)) if matches!(
        w.to_ascii_lowercase().as_str(),
        "constraint" | "primary" | "not" | "null" | "unique" | "default" | "collate"
            | "check" | "references" | "generated" | "as" | "autoincrement"
    ))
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
