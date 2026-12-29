//! The abstract syntax tree produced by the parser.
//!
//! These types model the subset of SQLite's grammar graphitesql currently
//! parses. They are deliberately close to SQLite's own parse structures so the
//! code generator (Phase 5/7) can map them onto VDBE programs directly. The
//! grammar source of truth is `parse.y`.

use crate::sql::token::Param;
use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

/// A complete parsed statement.
// Variants differ in size (Select is the largest); boxing every variant would
// hurt ergonomics more than the size gap costs, and statements are short-lived.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    /// A `SELECT` query.
    Select(Select),
    /// An `INSERT` statement.
    Insert(Insert),
    /// An `UPDATE` statement.
    Update(Update),
    /// A `DELETE` statement.
    Delete(Delete),
    /// A `CREATE TABLE` statement.
    CreateTable(CreateTable),
    /// A `CREATE INDEX` statement.
    CreateIndex(CreateIndex),
    /// A `CREATE VIEW` statement.
    CreateView(CreateView),
    /// A `CREATE VIRTUAL TABLE … USING module(args)` statement.
    CreateVirtualTable(CreateVirtualTable),
    /// A `CREATE TRIGGER` statement.
    CreateTrigger(CreateTrigger),
    /// A `DROP TABLE`/`DROP INDEX`/… statement.
    Drop(Drop),
    /// An `ALTER TABLE` statement.
    Alter(Alter),
    /// `BEGIN [DEFERRED|IMMEDIATE|EXCLUSIVE] [TRANSACTION]`.
    Begin(TransactionType),
    /// `COMMIT`/`END`.
    Commit,
    /// `ROLLBACK`.
    Rollback,
    /// `SAVEPOINT name`: open a named savepoint (nested transaction).
    Savepoint(String),
    /// `RELEASE [SAVEPOINT] name`: keep changes since the savepoint, drop it.
    Release(String),
    /// `ROLLBACK [TRANSACTION] TO [SAVEPOINT] name`: undo changes since the
    /// savepoint, keeping it open.
    RollbackTo(String),
    /// A `PRAGMA` statement.
    Pragma(Pragma),
    /// A `VACUUM` statement. Plain `VACUUM [schema]` compacts in place; `VACUUM
    /// [schema] INTO <file>` writes a compact copy to a new database file (the
    /// expression evaluates to the target path). The optional `schema` (a database
    /// name) is kept to validate it — SQLite rejects an unknown one.
    Vacuum {
        /// The optional database name (`main`/`temp`/an attached schema).
        schema: Option<String>,
        /// The optional `INTO <file>` target path expression.
        into: Option<Box<Expr>>,
    },
    /// `REINDEX [schema.]name` — accepted as a no-op: graphitesql rebuilds an
    /// index whenever the underlying rows change, so indexes are always current.
    /// The optional target (a collation, table, or index name) is kept only to
    /// validate it, since SQLite rejects an unidentifiable one; the optional
    /// `schema.` qualifier is validated too (an unknown database is rejected
    /// ahead of the object lookup).
    Reindex {
        /// Optional `schema.` (database) qualifier on the target.
        schema: Option<String>,
        /// The collation / table / index name, if any.
        name: Option<String>,
    },
    /// `ANALYZE [name]`: gather statistics into `sqlite_stat1`. `None` analyzes
    /// the whole database; `Some(name)` a single table or index.
    Analyze(Option<String>),
    /// `ATTACH [DATABASE] <expr> AS <name>`: open another database under `name`.
    Attach {
        /// The file path expression (`':memory:'`/`''` → a new in-memory db).
        file: Expr,
        /// The schema name to attach as (the identifier or string as
        /// written; empty when the name is a general expression).
        name: String,
        // Parser-parity (appended fields):
        /// The schema-name expression when it is not a bare identifier or a
        /// string (`AS 'a'||'b'`, `AS ?`): evaluated at run time.
        name_expr: Option<Expr>,
        /// The `KEY <expr>` clause, if any (evaluated, then ignored: this
        /// build has no encryption codec).
        key: Option<Expr>,
    },
    /// `DETACH [DATABASE] <name>`: close an attached database.
    Detach(String),
    /// `EXPLAIN [QUERY PLAN] <stmt>`.
    Explain {
        /// `EXPLAIN QUERY PLAN` (true) vs plain `EXPLAIN` (false, VDBE bytecode,
        /// which this engine does not produce).
        query_plan: bool,
        /// The statement being explained.
        stmt: Box<Statement>,
    },
    // Parser-parity (appended variant):
    /// `DETACH [DATABASE] <expr>` whose schema name is a general expression
    /// (`DETACH ?`, `DETACH 'a'||'b'`), evaluated at run time. A bare
    /// identifier or string is [`Statement::Detach`].
    DetachExpr(Expr),
}

/// The transaction type of a `BEGIN` (`TK_DEFERRED` / `TK_IMMEDIATE` /
/// `TK_EXCLUSIVE` in parse.y's `transtype`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TransactionType {
    /// `BEGIN` / `BEGIN DEFERRED`.
    #[default]
    Deferred,
    /// `BEGIN IMMEDIATE`.
    Immediate,
    /// `BEGIN EXCLUSIVE`.
    Exclusive,
}

/// A common table expression (`WITH name AS (select)`).
#[derive(Debug, Clone, PartialEq)]
pub struct Cte {
    /// The CTE's name.
    pub name: String,
    /// Optional explicit column names.
    pub columns: Vec<String>,
    /// The CTE's query.
    pub select: Box<Select>,
    /// The optional optimizer hint after `AS`: `Some(true)` for `MATERIALIZED`,
    /// `Some(false)` for `NOT MATERIALIZED`, `None` when absent. SQLite uses it to
    /// force or forbid materializing the CTE; graphite's execution is unaffected
    /// (the rows are the same either way) but `EXPLAIN QUERY PLAN` honors a
    /// `MATERIALIZED` hint by rendering a `MATERIALIZE <name>` node instead of
    /// flattening the body into the outer plan.
    pub materialized: Option<bool>,
}

/// A window-function `OVER (…)` specification.
///
/// Explicit frame clauses (`ROWS`/`RANGE BETWEEN …`) are not yet modeled; the
/// executor applies SQLite's default frame (RANGE UNBOUNDED PRECEDING to CURRENT
/// ROW when `ORDER BY` is present, the whole partition otherwise).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct WindowSpec {
    /// `PARTITION BY` expressions.
    pub partition_by: Vec<Expr>,
    /// `ORDER BY` terms within each partition.
    pub order_by: Vec<OrderTerm>,
    /// An explicit frame clause, if given (else the default frame applies).
    pub frame: Option<WindowFrame>,
    /// For `OVER window_name`, the referenced named window (resolved against the
    /// query's `WINDOW name AS (…)` definitions before computation).
    pub base_name: Option<String>,
    /// `true` when the base window is referenced from a *parenthesized* spec
    /// (`OVER (base …)`) rather than the bare `OVER base` form. Only the
    /// parenthesized form may extend the base, and extending a base that already
    /// carries a PARTITION/ORDER BY/frame is an error (SQLite's
    /// `sqlite3WindowChain`); the bare form uses the base as-is.
    pub base_parenthesized: bool,
}

/// A window frame: a mode (`ROWS`/`RANGE`/`GROUPS`), start/end bounds, and an
/// optional `EXCLUDE` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowFrame {
    /// `ROWS`, `RANGE`, or `GROUPS`.
    pub mode: FrameMode,
    /// The frame's starting bound.
    pub start: FrameBound,
    /// The frame's ending bound (`CURRENT ROW` when no `BETWEEN` is given).
    pub end: FrameBound,
    /// The `EXCLUDE` clause (default `NO OTHERS`).
    pub exclude: FrameExclude,
}

/// A window frame's `EXCLUDE` clause: which rows of the computed frame to drop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameExclude {
    /// `EXCLUDE NO OTHERS` (the default): keep the whole frame.
    #[default]
    NoOthers,
    /// `EXCLUDE CURRENT ROW`: drop the current row.
    CurrentRow,
    /// `EXCLUDE GROUP`: drop the current row's entire peer group.
    Group,
    /// `EXCLUDE TIES`: drop the current row's peers but keep the current row.
    Ties,
}

/// The unit a window frame is measured in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameMode {
    /// `ROWS` — physical row offsets.
    Rows,
    /// `RANGE` — logical (peer) ranges.
    Range,
    /// `GROUPS` — peer-group offsets.
    Groups,
}

/// One bound of a window frame.
#[derive(Debug, Clone, PartialEq)]
pub enum FrameBound {
    /// `UNBOUNDED PRECEDING`.
    UnboundedPreceding,
    /// `<expr> PRECEDING`. The offset is a constant expression — SQLite accepts
    /// any constant (e.g. `(1+1)`, `2.0`), not just an integer literal, and
    /// validates it at run time (a non-negative integer for `ROWS`/`GROUPS`, a
    /// non-negative number for `RANGE`).
    Preceding(Box<Expr>),
    /// `CURRENT ROW`.
    CurrentRow,
    /// `<expr> FOLLOWING`.
    Following(Box<Expr>),
    /// `UNBOUNDED FOLLOWING`.
    UnboundedFollowing,
}

/// A compound-query operator joining two `SELECT`s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompoundOp {
    /// `UNION` (distinct).
    Union,
    /// `UNION ALL`.
    UnionAll,
    /// `INTERSECT`.
    Intersect,
    /// `EXCEPT`.
    Except,
}

/// A `SELECT` query.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Select {
    /// `WITH` common table expressions, in declaration order.
    pub ctes: Vec<Cte>,
    /// Compound continuations (`UNION`/`INTERSECT`/`EXCEPT` …), left-associative.
    /// The outer `order_by`/`limit`/`offset` apply to the whole compound.
    pub compound: Vec<(CompoundOp, Select)>,
    /// `SELECT DISTINCT`?
    pub distinct: bool,
    /// The projected result columns.
    pub columns: Vec<ResultColumn>,
    /// The `FROM` clause, if any.
    pub from: Option<FromClause>,
    /// The `WHERE` predicate, if any.
    pub where_clause: Option<Expr>,
    /// `GROUP BY` expressions.
    pub group_by: Vec<Expr>,
    /// `HAVING` predicate.
    pub having: Option<Expr>,
    /// `WINDOW name AS (spec)` named-window definitions.
    pub window_defs: Vec<(String, WindowSpec)>,
    /// `ORDER BY` terms.
    pub order_by: Vec<OrderTerm>,
    /// `LIMIT` expression.
    pub limit: Option<Expr>,
    /// `OFFSET` expression.
    pub offset: Option<Expr>,
    /// When this select is a `VALUES (…), (…), …` query core, the number of
    /// rows in that clause (≥ 1); `0` for an ordinary `SELECT`. The parser
    /// desugars a multi-row `VALUES` into `UNION ALL` compound arms, so this
    /// records how many leading [`compound`](Self::compound) arms (its first
    /// `values_rows - 1`) are extra rows of one `VALUES` clause rather than true
    /// compound continuations — which SQLite renders as a single
    /// `SCAN N-ROW VALUES CLAUSE` node in `EXPLAIN QUERY PLAN`. Purely
    /// informational; it does not affect execution (the `UNION ALL` desugaring
    /// already has the right semantics).
    pub values_rows: usize,
    // VM-parity-tails (appended field):
    /// The span of the `*` token of each [`ResultColumn::Wildcard`] /
    /// [`ResultColumn::TableWildcard`] of [`columns`](Self::columns), in
    /// order (SQLite reports a `*` expansion's errors at its `*`). Empty for
    /// a synthetically constructed select.
    pub wildcard_spans: Vec<Span>,
    /// The span of the first token of each [`order_by`](Self::order_by)
    /// term, in order (SQLite reports an out-of-range term there). Empty
    /// for a synthetically constructed select.
    pub order_by_spans: Vec<Span>,
    /// The span of the first token of each [`group_by`](Self::group_by)
    /// term, in order. Empty for a synthetically constructed select.
    pub group_by_spans: Vec<Span>,
    // Parser-parity (appended fields):
    /// `SF_NestedFrom`: this select is the `SELECT * FROM <join>` that
    /// parse.y builds for a parenthesized join used as one FROM term
    /// (`FROM t, (a JOIN b) AS s`). Its `*` expands to the inner tables'
    /// columns under their own names.
    pub nested_from: bool,
    /// The `LIMIT` was written `LIMIT <offset>, <limit>` (the comma form):
    /// [`offset`](Self::offset) precedes [`limit`](Self::limit) in the
    /// source, which fixes the order named parameters are numbered in.
    pub limit_comma: bool,
}

/// A single result column in a `SELECT`.
// `Expr` is by far the most common variant and carries a full `Expr`; boxing it
// to shrink the unit `Wildcard`/`TableWildcard` variants would pessimise the
// common case for no real gain.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum ResultColumn {
    /// `*`
    Wildcard,
    /// `table.*`
    TableWildcard(String),
    /// An expression with an optional alias.
    Expr {
        /// The projected expression.
        expr: Expr,
        /// `AS alias`, if present.
        alias: Option<String>,
        /// The verbatim source text of `expr` (whitespace preserved), captured by
        /// the parser. SQLite names an unaliased non-column result column after
        /// this span — `SELECT a  +  b` yields a column literally named `a  +  b`.
        /// `None` for synthetically constructed columns (no source span).
        source: Option<String>,
    },
}

/// A `FROM` clause: a left table joined with zero or more others.
#[derive(Debug, Clone, PartialEq)]
pub struct FromClause {
    /// The first table source.
    pub first: TableRef,
    /// Subsequent joins.
    pub joins: Vec<Join>,
}

/// A reference to a table in a `FROM` clause.
#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    /// The table name (empty when this source is a subquery).
    pub name: String,
    /// A `schema.` qualifier (`FROM aux.t`), if any — the database to resolve
    /// `name` in (`main`/`temp`/an attached database).
    pub schema: Option<String>,
    /// An optional alias (`AS x` or bare `x`).
    pub alias: Option<String>,
    /// A derived-table subquery (`FROM (SELECT …) [AS] alias`), if any.
    pub subquery: Option<Box<Select>>,
    /// `INDEXED BY name` / `NOT INDEXED` query-planner hint, if given.
    pub index_hint: Option<IndexHint>,
    /// Table-valued-function arguments (`FROM generate_series(1, 10)`), if this
    /// source is a TVF call rather than a table.
    pub tvf_args: Option<Vec<Expr>>,
}

/// A `FROM` table's index hint.
#[derive(Debug, Clone, PartialEq)]
pub enum IndexHint {
    /// `NOT INDEXED` — forbid using any index for this table (force a scan).
    NotIndexed,
    /// `INDEXED BY name` — require that the named index be used.
    IndexedBy(String),
}

/// The kind of join.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    /// `,` or `CROSS JOIN` or `INNER JOIN`.
    Inner,
    /// `LEFT [OUTER] JOIN`.
    Left,
    /// `RIGHT [OUTER] JOIN`.
    Right,
    /// `FULL [OUTER] JOIN`.
    Full,
}

/// A join onto a table.
#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    /// The kind of join.
    pub kind: JoinKind,
    /// The joined table.
    pub table: TableRef,
    /// An `ON` predicate, if present.
    pub on: Option<Expr>,
    /// `NATURAL` join: join on equality of all columns common to both sides
    /// (mutually exclusive with `on`/`using`).
    pub natural: bool,
    /// `USING (col, …)`: join on equality of the named columns, which are then
    /// coalesced into a single output column each (mutually exclusive with `on`).
    pub using: Vec<String>,
    /// Written `CROSS JOIN`: an inner join SQLite's planner never reorders
    /// (the left table always stays the outer loop).
    pub cross: bool,
}

/// One `ORDER BY` term.
#[derive(Debug, Clone, PartialEq)]
pub struct OrderTerm {
    /// The ordering expression.
    pub expr: Expr,
    /// `DESC`?
    pub descending: bool,
    /// Explicit `NULLS FIRST` (`Some(true)`) / `NULLS LAST` (`Some(false)`).
    /// `None` uses SQLite's default: NULLs sort first under `ASC`, last under
    /// `DESC`.
    pub nulls_first: Option<bool>,
}

/// An `INSERT` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Insert {
    /// A leading `WITH` clause whose CTEs are in scope for the source — the
    /// inserted `SELECT`, or a subquery inside a `VALUES` expression. Empty when
    /// the statement has no `WITH` prefix.
    pub ctes: Vec<Cte>,
    /// Target table.
    pub table: String,
    /// A `schema.` qualifier (`INSERT INTO aux.t`), if any.
    pub schema: Option<String>,
    /// Explicit column list, if given.
    pub columns: Vec<String>,
    /// The data source.
    pub source: InsertSource,
    /// Conflict resolution (`INSERT OR …` / `REPLACE`).
    pub on_conflict: OnConflict,
    /// Whether the statement wrote an explicit `OR <action>` (or `REPLACE`). When
    /// false (a plain `INSERT`), a violated constraint's own `ON CONFLICT` action
    /// applies instead of the default `Abort`.
    pub on_conflict_explicit: bool,
    /// `ON CONFLICT … DO …` upsert clauses, in order. SQLite allows several
    /// chained clauses with distinct conflict targets; the one whose target the
    /// conflict matches wins (a final target-less clause is the catch-all).
    pub upsert: Vec<Upsert>,
    /// `RETURNING` projection, empty when absent.
    pub returning: Vec<ResultColumn>,
    // Parser-parity (appended field):
    /// `INSERT INTO t AS alias`: the alias the upsert's `DO UPDATE` clause
    /// names the target row by (parse.y `xfullname ::= nm AS nm`).
    pub alias: Option<String>,
}

/// An `ON CONFLICT [(target)] DO …` upsert clause.
#[derive(Debug, Clone, PartialEq)]
pub struct Upsert {
    /// Conflict-target column names (empty for a bare `ON CONFLICT`).
    pub target: Vec<String>,
    /// Optional `WHERE` on the conflict target (partial-index match).
    pub target_where: Option<Expr>,
    /// What to do on conflict.
    pub action: UpsertAction,
    // Error offsets (appended field):
    /// The source span of each [`target`](Self::target) name (where
    /// `no such column` puts its caret).
    pub target_spans: Vec<Span>,
    // Parser-parity (appended field):
    /// Every conflict-target term as written (`sortlist`: columns or
    /// expressions, `COLLATE` included). [`target`](Self::target) holds the
    /// names when every term is a bare column.
    pub target_exprs: Vec<Expr>,
    // Parser-parity (appended fields):
    /// The first conflict-target term written with `NULLS FIRST` (`true`) or
    /// `NULLS LAST` (`false`), which `sqlite3HasExplicitNulls` rejects.
    pub target_nulls_first: Option<bool>,
    /// `DO UPDATE SET (c1, c2, …) = (SELECT …)` row-value-subquery
    /// assignments (as [`Update::row_assignments`]); the others are in the
    /// action's `assignments`.
    pub row_assignments: Vec<(Vec<String>, Box<Select>)>,
    /// For each entry of [`row_assignments`](Self::row_assignments), the
    /// number of `assignments` written before it (as
    /// [`Update::row_assignment_at`]).
    pub row_assignment_at: Vec<usize>,
}

/// The action of an `ON CONFLICT … DO …` clause.
#[derive(Debug, Clone, PartialEq)]
// `DO UPDATE` carries assignments + an optional predicate; boxing them would hurt
// ergonomics more than the size gap costs (see the module note), and upsert
// statements are short-lived.
#[allow(clippy::large_enum_variant)]
pub enum UpsertAction {
    /// `DO NOTHING`: silently skip the conflicting row.
    Nothing,
    /// `DO UPDATE SET … [WHERE …]`: update the conflicting row. The assignments
    /// and predicate may reference the existing row by column name and the
    /// would-be-inserted row via the `excluded` pseudo-table.
    Update {
        /// `SET col = expr` assignments.
        assignments: Vec<(String, Expr)>,
        /// Optional `WHERE` filtering which conflicts get updated.
        where_clause: Option<Expr>,
    },
}

/// Conflict resolution policy for `INSERT`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnConflict {
    /// Default: fail the statement and roll back the changes it made so far
    /// (but keep changes from earlier statements in the transaction).
    Abort,
    /// `OR FAIL`: fail the statement but keep the rows it already changed before
    /// the failure (no statement-level rollback).
    Fail,
    /// `OR ROLLBACK`: fail and roll back the entire surrounding transaction.
    Rollback,
    /// Skip the conflicting row.
    Ignore,
    /// Replace the conflicting row(s).
    Replace,
}

/// Where an `INSERT` gets its rows.
#[derive(Debug, Clone, PartialEq)]
pub enum InsertSource {
    /// `VALUES (…), (…)`.
    Values(Vec<Vec<Expr>>),
    /// `INSERT … SELECT …`.
    Select(Box<Select>),
    /// `DEFAULT VALUES`.
    DefaultValues,
}

/// An `UPDATE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Update {
    /// `WITH` common table expressions prefixing the statement, in declaration
    /// order; visible to the `SET`/`WHERE`/`FROM` subqueries.
    pub ctes: Vec<Cte>,
    /// Target table.
    pub table: String,
    /// A `schema.` qualifier (`UPDATE aux.t`), if any.
    pub schema: Option<String>,
    /// A target-table alias (`UPDATE t AS x …`), if written. SQLite requires the
    /// `AS` keyword. When present, the alias is the sole qualifier for the
    /// target's columns in `SET`/`WHERE`/`ORDER BY` (`x.col`); the real table
    /// name no longer resolves there. (Quirk: `RETURNING` still resolves against
    /// the real table name, not the alias.)
    pub alias: Option<String>,
    /// `INDEXED BY name` / `NOT INDEXED` query-planner hint on the target, if
    /// given (`UPDATE t INDEXED BY ix SET …`).
    pub index_hint: Option<IndexHint>,
    /// `UPDATE OR <action>` conflict resolution (default `Abort`).
    pub on_conflict: OnConflict,
    /// Whether an explicit `OR <action>` was written (see [`Insert::on_conflict_explicit`]).
    pub on_conflict_explicit: bool,
    /// `SET col = expr` assignments.
    pub assignments: Vec<(String, Expr)>,
    /// `SET (c1, c2, …) = (SELECT …)` row-value-subquery assignments: the
    /// subquery is run once per target row (correlated allowed) and its first
    /// row's columns are assigned to the listed columns (no row → NULLs).
    pub row_assignments: Vec<(Vec<String>, Box<Select>)>,
    /// `UPDATE … SET … FROM <sources>` — extra tables joined to the target so
    /// the `SET`/`WHERE` expressions can read their columns (SQLite extension).
    pub from: Option<FromClause>,
    /// `WHERE` predicate.
    pub where_clause: Option<Expr>,
    /// `ORDER BY` for a `LIMIT`ed update (empty when absent).
    pub order_by: Vec<OrderTerm>,
    /// `LIMIT` row cap (with the SQLite update/delete-limit extension).
    pub limit: Option<Expr>,
    /// `OFFSET` skip count.
    pub offset: Option<Expr>,
    /// `RETURNING` projection, empty when absent.
    pub returning: Vec<ResultColumn>,
    /// (Added for the VM's `UPDATE`: the SET list order.) For each entry of
    /// [`row_assignments`](Self::row_assignments), the number of
    /// [`assignments`](Self::assignments) written before it, so the original
    /// order of the SET list (SQLite's `pChanges`) can be rebuilt.
    pub row_assignment_at: Vec<usize>,
}

/// A `DELETE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Delete {
    /// `WITH` common table expressions prefixing the statement, in declaration
    /// order; visible to the `WHERE` subqueries.
    pub ctes: Vec<Cte>,
    /// Target table.
    pub table: String,
    /// A `schema.` qualifier (`DELETE FROM aux.t`), if any.
    pub schema: Option<String>,
    /// A target-table alias (`DELETE FROM t AS x …`), if written. SQLite requires
    /// the `AS` keyword. When present, the alias is the sole qualifier for the
    /// target's columns in `WHERE`/`ORDER BY` (`x.col`); the real table name no
    /// longer resolves there. (Quirk: `RETURNING` still resolves against the real
    /// table name, not the alias.)
    pub alias: Option<String>,
    /// `INDEXED BY name` / `NOT INDEXED` query-planner hint on the target, if
    /// given (`DELETE FROM t INDEXED BY ix WHERE …`).
    pub index_hint: Option<IndexHint>,
    /// `WHERE` predicate.
    pub where_clause: Option<Expr>,
    /// `ORDER BY` for a `LIMIT`ed delete (empty when absent).
    pub order_by: Vec<OrderTerm>,
    /// `LIMIT` row cap (with the SQLite update/delete-limit extension).
    pub limit: Option<Expr>,
    /// `OFFSET` skip count.
    pub offset: Option<Expr>,
    /// `RETURNING` projection, empty when absent.
    pub returning: Vec<ResultColumn>,
}

/// A `CREATE TABLE` statement.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CreateTable {
    /// `IF NOT EXISTS`?
    pub if_not_exists: bool,
    /// Table name.
    pub name: String,
    /// A `schema.` qualifier (`CREATE TABLE aux.t`), if any.
    pub schema: Option<String>,
    /// Column definitions.
    pub columns: Vec<ColumnDef>,
    /// Table-level constraints (raw, for now).
    pub constraints: Vec<TableConstraint>,
    /// `WITHOUT ROWID`?
    pub without_rowid: bool,
    /// `STRICT`? A strict table restricts column types to the six rigid types
    /// (`INT`/`INTEGER`/`REAL`/`TEXT`/`BLOB`/`ANY`) and type-checks every stored
    /// value against its column's declared type.
    pub strict: bool,
    /// An unrecognized name found in table-option position after the column
    /// list, e.g. the `FOO` in `CREATE TABLE t(a) FOO`. Recorded verbatim (with
    /// any quotes) rather than rejected at parse time so the executor can apply
    /// SQLite's check order: a `STRICT` table's missing/invalid-datatype error
    /// takes precedence, and only then is this surfaced as
    /// `unknown table option: NAME`.
    pub bad_table_option: Option<String>,
    /// `CREATE TABLE … AS SELECT …` — the table's columns and rows come from the
    /// query. When present, `columns`/`constraints` are empty until materialized.
    pub as_select: Option<Box<Select>>,
    // Parser-parity (appended field):
    /// A parse error past the table name, as `(message, byte offset)`.
    /// SQLite's `sqlite3StartTable` runs from the reduction at `(` / `AS`,
    /// so its errors (unknown database, the table already exists, …)
    /// outrank anything wrong in the rest of the statement; the executor
    /// raises this once those checks pass. The column list is then
    /// incomplete.
    pub deferred_error: Option<(String, Option<usize>)>,
    /// The explicit `COLLATE` of each term of a `PRIMARY KEY` / `UNIQUE`
    /// table constraint: entry `i` belongs to `constraints[i]` (missing or
    /// empty when the constraint has none), term by term. SQLite builds the
    /// constraint's implied index with these collations.
    pub key_collations: Vec<Vec<Option<String>>>,
    // Parser-parity (appended field):
    /// An error of a parse action on the new table (`sqlite3AddPrimaryKey`,
    /// `sqlite3CreateIndex` for a PRIMARY KEY / UNIQUE constraint, …), as
    /// `(message, byte offset)`: raised (in place of
    /// [`deferred_error`](Self::deferred_error)) once the table is known to
    /// be new. With `IF NOT EXISTS` naming an existing table those actions
    /// do nothing, and `deferred_error` is what SQLite reports.
    pub table_action_error: Option<(String, Option<usize>)>,
}

/// A column definition in `CREATE TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    /// Column name.
    pub name: String,
    /// Declared type name (e.g. `INTEGER`), if any.
    pub type_name: Option<String>,
    /// Column constraints.
    pub constraints: Vec<ColumnConstraint>,
    /// The declared type is a custom one (SQLite's `COLFLAG_HASTYPE`): not
    /// one of the standard names `INT`, `INTEGER`, `REAL`, `TEXT`, `BLOB`,
    /// `ANY` as `sqlite3AddColumn` recognises them (the whole type, quoted
    /// at most once around all of it). `"int" x` is the custom type `int`,
    /// reported as written; `"int"` is the standard `INT`.
    pub custom_type: bool,
}

/// A referential action for a foreign key (`ON DELETE`/`ON UPDATE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FkAction {
    /// `NO ACTION` (the default) — reject if dependent rows remain at statement end.
    #[default]
    NoAction,
    /// `RESTRICT` — reject immediately.
    Restrict,
    /// `CASCADE` — propagate the delete/update to child rows.
    Cascade,
    /// `SET NULL` — null the child's referencing columns.
    SetNull,
    /// `SET DEFAULT` — reset the child's referencing columns to their defaults.
    SetDefault,
}

/// A foreign-key definition (column- or table-level).
#[derive(Debug, Clone, PartialEq)]
pub struct ForeignKey {
    /// Child columns that make up the key.
    pub columns: Vec<String>,
    /// Referenced (parent) table.
    pub ref_table: String,
    /// Referenced (parent) columns; empty means the parent's primary key.
    pub ref_columns: Vec<String>,
    /// `ON DELETE` action.
    pub on_delete: FkAction,
    /// `ON UPDATE` action.
    pub on_update: FkAction,
    /// `DEFERRABLE INITIALLY DEFERRED` — the constraint is checked at `COMMIT`
    /// rather than at statement time. `false` for immediate / `NOT DEFERRABLE` /
    /// `DEFERRABLE INITIALLY IMMEDIATE`.
    pub initially_deferred: bool,
}

/// A column-level constraint.
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnConstraint {
    /// `PRIMARY KEY [ASC|DESC] [ON CONFLICT …] [AUTOINCREMENT]`.
    PrimaryKey {
        /// Descending primary key?
        descending: bool,
        /// `AUTOINCREMENT` present (only valid on an `INTEGER PRIMARY KEY`).
        autoincrement: bool,
        /// The declared `ON CONFLICT <action>` for this key (default `Abort`).
        on_conflict: OnConflict,
    },
    /// `NOT NULL [ON CONFLICT <action>]`; the action defaults to `Abort`.
    NotNull(OnConflict),
    /// `UNIQUE [ON CONFLICT <action>]`; the action defaults to `Abort`.
    Unique(OnConflict),
    /// `DEFAULT <value>`. The second field is the value's **verbatim source text**
    /// (the literal as written, or the inner text of a parenthesized
    /// `DEFAULT ( expr )` with the outer parens stripped), which SQLite reproduces
    /// byte-for-byte in `PRAGMA table_info`'s `dflt_value` — e.g. `0x1F`, `-1.5e3`,
    /// `TRUE`, `CURRENT_TIMESTAMP`, `1+1`. `None` for a synthetically constructed
    /// default (no source span), which falls back to re-printing the expression.
    Default(Expr, Option<String>),
    /// `COLLATE <name>`.
    Collate(String),
    /// `CHECK (<expr>)`. The second field is the constraint's *label* for error
    /// messages — its name if written `CONSTRAINT <name> CHECK …`, else the
    /// verbatim source text of `<expr>` — matching SQLite's
    /// `CHECK constraint failed: <label>`.
    Check(Expr, Option<String>),
    /// `REFERENCES parent(cols) …` — a column-level foreign key.
    References(ForeignKey),
    /// `[GENERATED ALWAYS] AS (expr) [STORED|VIRTUAL]` — a generated column.
    Generated {
        /// The generation expression.
        expr: Expr,
        /// `STORED` (true) materializes the value on disk; `VIRTUAL` (false, the
        /// default) computes it on read and is not stored.
        stored: bool,
    },
}

/// A table-level constraint.
#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    /// `PRIMARY KEY (cols…) [ON CONFLICT <action>]`. Each column carries its
    /// declared direction as `(name, descending)` — `DESC` is significant for a
    /// `WITHOUT ROWID` table, whose clustered b-tree is ordered by the PK.
    PrimaryKey(Vec<(String, bool)>, OnConflict),
    /// `UNIQUE (cols…) [ON CONFLICT <action>]`. Each column carries its declared
    /// direction as `(name, descending)` — `DESC` is significant because the
    /// auto-created UNIQUE index is ordered by these columns.
    Unique(Vec<(String, bool)>, OnConflict),
    /// `CHECK (<expr>)`. The second field is the constraint's *label* (see
    /// [`ColumnConstraint::Check`]).
    Check(Expr, Option<String>),
    /// `FOREIGN KEY (cols) REFERENCES parent(cols) …`.
    ForeignKey(ForeignKey),
}

/// A `CREATE INDEX` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateIndex {
    /// `UNIQUE`?
    pub unique: bool,
    /// `IF NOT EXISTS`?
    pub if_not_exists: bool,
    /// Optional `schema.` (database) qualifier on the index name.
    pub schema: Option<String>,
    /// Index name.
    pub name: String,
    /// Indexed table.
    pub table: String,
    /// Indexed columns, with direction.
    pub columns: Vec<OrderTerm>,
    /// Partial-index `WHERE`.
    pub where_clause: Option<Expr>,
}

/// A `CREATE VIEW` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateView {
    /// `IF NOT EXISTS`?
    pub if_not_exists: bool,
    /// Optional `schema.` (database) qualifier.
    pub schema: Option<String>,
    /// View name.
    pub name: String,
    /// Optional explicit column names.
    pub columns: Vec<String>,
    /// The view's `SELECT`.
    pub select: Box<Select>,
    // Parser-parity (appended field):
    /// An error a reduction of the statement's last token raised, as
    /// `(message, byte offset)`: `sqlite3CreateView` runs from the
    /// reduction that same token triggers next, so its own checks (unknown
    /// database, the view already exists, …) replace it; the compiler
    /// raises this once they pass.
    pub deferred_error: Option<(String, Option<usize>)>,
}

/// A `CREATE VIRTUAL TABLE [IF NOT EXISTS] name USING module[(arg, …)]`
/// statement.
///
/// The module name is an identifier; the arguments are captured verbatim as
/// strings (SQLite passes them to the module untouched, never evaluating them as
/// expressions).
#[derive(Debug, Clone, PartialEq)]
pub struct CreateVirtualTable {
    /// `IF NOT EXISTS`?
    pub if_not_exists: bool,
    /// Optional `schema.` (database) qualifier.
    pub schema: Option<String>,
    /// The virtual table's name.
    pub name: String,
    /// The module name following `USING`.
    pub module: String,
    /// The comma-separated module arguments, captured verbatim (empty when no
    /// parenthesized argument list was given).
    pub args: Vec<String>,
    /// A parse error in the argument list or after it, as `(message, byte
    /// offset)`: `sqlite3VtabBeginParse` (`sqlite3StartTable`) runs from the
    /// reduction at the token after the module name, so its errors (unknown
    /// database, the table already exists, …) outrank it; the executor
    /// raises it once those checks pass. `args` is then incomplete.
    pub deferred_error: Option<(String, Option<usize>)>,
}

/// When a trigger fires relative to its event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    /// `BEFORE` the row change.
    Before,
    /// `AFTER` the row change.
    After,
    /// `INSTEAD OF` (views) — parsed but not executed.
    InsteadOf,
}

/// The data-change event a trigger fires on.
#[derive(Debug, Clone, PartialEq)]
pub enum TriggerEvent {
    /// `INSERT`.
    Insert,
    /// `UPDATE [OF col, …]`.
    Update(Vec<String>),
    /// `DELETE`.
    Delete,
}

/// A `CREATE TRIGGER` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct CreateTrigger {
    /// `IF NOT EXISTS`?
    pub if_not_exists: bool,
    /// Optional `schema.` (database) qualifier.
    pub schema: Option<String>,
    /// Trigger name.
    pub name: String,
    /// `BEFORE`/`AFTER`/`INSTEAD OF`.
    pub timing: TriggerTiming,
    /// The firing event.
    pub event: TriggerEvent,
    /// The table the trigger is attached to.
    pub table: String,
    /// `WHEN <expr>` guard, if any.
    pub when: Option<Expr>,
    /// The trigger body: statements between `BEGIN` and `END`.
    pub body: Vec<Statement>,
    /// A trigger-step grammar violation detected while parsing the body, deferred
    /// so the executor can surface it only *after* the target-resolution checks.
    /// SQLite resolves the trigger's table (missing-table / system-table / timing)
    /// before parsing the body steps, so those errors outrank a body syntax error;
    /// recording the violation here instead of throwing it at parse time preserves
    /// that precedence. The first violation in body source order wins; `None` if
    /// the body is well-formed. Currently records the `UPDATE`/`DELETE` row-limit
    /// extension (`ORDER BY`/`LIMIT`), e.g. `near "ORDER": syntax error`.
    pub body_error: Option<String>,
    /// [`body_error`](Self::body_error) as it applies when the trigger lives in
    /// the `temp` database: identical except that a schema-qualified
    /// `INSERT`/`UPDATE`/`DELETE` target is allowed (SQLite only forbids it in
    /// non-TEMP triggers). Whether the trigger is TEMP may depend on where its
    /// table lives, so the executor picks between the two.
    pub body_error_temp: Option<String>,
    // Parser-parity (appended field):
    /// A parse error in the body, as `(message, byte offset)`: SQLite's
    /// `sqlite3BeginTrigger` runs from the reduction at `BEGIN`, so its
    /// errors outrank it; the executor raises this once they pass. The
    /// body then holds only the steps before the error.
    pub deferred_error: Option<(String, Option<usize>)>,
}

/// What kind of object a `DROP` targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropKind {
    /// `DROP TABLE`.
    Table,
    /// `DROP INDEX`.
    Index,
    /// `DROP VIEW`.
    View,
    /// `DROP TRIGGER`.
    Trigger,
}

/// A `DROP` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Drop {
    /// What is being dropped.
    pub kind: DropKind,
    /// `IF EXISTS`?
    pub if_exists: bool,
    /// Object name.
    pub name: String,
    /// A `schema.` qualifier (`DROP TABLE aux.t`), if any.
    pub schema: Option<String>,
}

/// An `ALTER TABLE` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Alter {
    /// Optional `schema.` (database) qualifier.
    pub schema: Option<String>,
    /// The table being altered.
    pub table: String,
    /// What to do to it.
    pub action: AlterAction,
    // Parser-parity (appended field):
    /// `ADD COLUMN`: a parse error past the column's type, as `(message,
    /// byte offset)`. SQLite's `sqlite3AlterBeginAddColumn` runs from the
    /// reduction that follows the type, so its errors (no such table, a
    /// view, …) outrank it; the compiler raises this once they pass. The
    /// column definition then has its name only.
    pub deferred_error: Option<(String, Option<usize>)>,
}

/// The action of an `ALTER TABLE`.
#[derive(Debug, Clone, PartialEq)]
pub enum AlterAction {
    /// `RENAME TO new_name`.
    RenameTable(String),
    /// `RENAME [COLUMN] old TO new`.
    RenameColumn {
        /// Existing column name.
        old: String,
        /// New column name (unquoted).
        new: String,
        /// The new name rendered for the stored schema text — bare if the user
        /// wrote it as a bare word, double-quoted if they quoted it — so a
        /// text-preserving rewrite reproduces SQLite's output.
        new_text: String,
    },
    /// `ADD [COLUMN] <column-def>`. The second field is the column definition's
    /// verbatim source text, which SQLite appends to the stored CREATE text as
    /// written (rather than reprinting from the AST).
    AddColumn(ColumnDef, Option<String>),
    /// `DROP [COLUMN] name`.
    DropColumn(String),
    // Parser-parity (appended variants, SQLite 3.55's constraint edits):
    /// `DROP CONSTRAINT name` (the name as written, unquoted).
    DropConstraint(String),
    /// `ALTER [COLUMN] col DROP NOT NULL`.
    DropNotNull(String),
    /// `ALTER [COLUMN] col SET NOT NULL [ON CONFLICT …]`.
    SetNotNull {
        /// The column.
        column: String,
        /// The constraint text from `NOT` to the end of the statement, as
        /// written (appended to the column's definition).
        constraint_text: String,
    },
    /// `ADD [CONSTRAINT name] CHECK (expr) [ON CONFLICT …]`.
    AddCheck {
        /// The constraint name, if given.
        name: Option<String>,
        /// The CHECK expression.
        expr: Expr,
        /// The expression's text between the parentheses.
        expr_text: String,
        /// The constraint text from `CONSTRAINT` / `CHECK` to the end of the
        /// statement, as written (appended to the table's definition).
        constraint_text: String,
    },
}

/// A `PRAGMA` statement.
#[derive(Debug, Clone, PartialEq)]
pub struct Pragma {
    /// A `schema.` (database) qualifier — `PRAGMA aux.table_info(t)` — selecting
    /// which attached database an introspection pragma targets. `None` for the
    /// unqualified form (the `main`/active database).
    pub schema: Option<String>,
    /// Pragma name.
    pub name: String,
    /// `PRAGMA name = value` or `PRAGMA name(value)`.
    pub value: Option<Expr>,
}

/// Source byte span `(start, end)` of a parsed node.
///
/// Carried on [`Expr::Column`] so `ALTER TABLE … RENAME COLUMN` can rewrite the
/// *exact* occurrence of a bare column name when the same name binds to two
/// different tables in one statement (the A-rn3-edge mixed-scope case) — a
/// spans-in-construction-order side-channel is unreliable because the parser
/// backtracks. Synthetic (desugared) columns have no source position and carry
/// `Span(None)`.
///
/// The position never perturbs [`Expr`] equality: the planner dedups column
/// references by identity (SQLite's `isDupColumn`), which must stay
/// position-insensitive. Only the span's *token form* (see [`Span::form`])
/// takes part in equality.
#[derive(Debug, Clone, Copy, Default)]
pub struct Span(pub Option<(u32, u32)>, u32);

impl Span {
    /// A synthetic node with no source position.
    pub const fn none() -> Self {
        Span(None, 0)
    }

    /// A node spanning source bytes `[start, end)`.
    pub const fn new(start: u32, end: u32) -> Self {
        Span(Some((start, end)), 0)
    }

    /// The span of a literal whose token text matters beyond its value: a
    /// hash of that text (never 0), or 0.
    pub(crate) const fn with_form(self, form: u32) -> Self {
        Span(self.0, form)
    }

    /// The token form of a literal: SQLite's `sqlite3ExprCompare` compares a
    /// `TK_FLOAT`, a `TK_BLOB` and a `TK_INTEGER` outside the int32 range by
    /// their token text, so `1.5` and `1.50`, or `0x7fffffffffffffff` and
    /// `9223372036854775807`, are different expressions. Such a literal's
    /// span carries a hash of its text (0 for any other node, and for an
    /// integer written in decimal), which literal equality compares.
    pub const fn form(&self) -> u32 {
        self.1
    }
}

impl PartialEq for Span {
    /// Positions never affect expression equality; token forms do.
    fn eq(&self, other: &Self) -> bool {
        self.1 == other.1
    }
}

impl Expr {
    /// Call `f` on each direct operand of this expression, in source order —
    /// not descending into nested `SELECT`s, nor into a function's `FILTER`,
    /// aggregate `ORDER BY` or window specification.
    pub fn for_each_child<'a>(&'a self, mut f: impl FnMut(&'a Expr)) {
        match self {
            Expr::Unary { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Paren(expr)
            | Expr::Collate { expr, .. }
            | Expr::InSelect { expr, .. } => f(expr),
            Expr::Binary { left, right, .. } => {
                f(left);
                f(right);
            }
            Expr::Function { args: items, .. } | Expr::RowValue(items) => {
                items.iter().for_each(f);
            }
            // Deleted by the parser: an integer leaf.
            Expr::FalseAnd { .. } => {}
            Expr::InList { expr, list, .. } => {
                f(expr);
                list.iter().for_each(f);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                f(expr);
                f(low);
                f(high);
            }
            Expr::Case {
                operand,
                when_then,
                else_result,
            } => {
                if let Some(o) = operand {
                    f(o);
                }
                for (w, t) in when_then {
                    f(w);
                    f(t);
                }
                if let Some(e) = else_result {
                    f(e);
                }
            }
            Expr::Literal(_, _)
            | Expr::Parameter(_, _)
            | Expr::Column { .. }
            | Expr::Subquery(_)
            | Expr::Exists { .. } => {}
        }
    }
}

/// A field-for-field clone, written out by hand so that the recursive path —
/// through the operators that nest thousands deep within SQLite's limits —
/// runs through a small stack frame even in unoptimized builds (the derived
/// impl's frame holds temporaries for every variant at once).
impl Clone for Expr {
    fn clone(&self) -> Self {
        match self {
            Expr::Binary {
                op,
                left,
                right,
                span,
            } => Expr::Binary {
                op: *op,
                left: left.clone(),
                right: right.clone(),
                span: *span,
            },
            Expr::Unary { op, expr } => Expr::Unary {
                op: *op,
                expr: expr.clone(),
            },
            Expr::Paren(e) => Expr::Paren(e.clone()),
            _ => self.clone_other(),
        }
    }
}

impl Expr {
    /// [`Clone::clone`] for the variants not handled inline there.
    #[inline(never)]
    fn clone_other(&self) -> Self {
        match self {
            Expr::Literal(l, span) => Expr::Literal(l.clone(), *span),
            Expr::Parameter(p, span) => Expr::Parameter(p.clone(), *span),
            Expr::Column {
                schema,
                table,
                column,
                quoted,
                span,
            } => Expr::Column {
                schema: schema.clone(),
                table: table.clone(),
                column: column.clone(),
                quoted: *quoted,
                span: *span,
            },
            Expr::Unary { op, expr } => Expr::Unary {
                op: *op,
                expr: expr.clone(),
            },
            Expr::Binary {
                op,
                left,
                right,
                span,
            } => Expr::Binary {
                op: *op,
                left: left.clone(),
                right: right.clone(),
                span: *span,
            },
            Expr::Function {
                name,
                distinct,
                args,
                star,
                filter,
                order_by,
                over,
                span,
            } => Expr::Function {
                name: name.clone(),
                distinct: *distinct,
                args: args.clone(),
                star: *star,
                filter: filter.clone(),
                order_by: order_by.clone(),
                over: over.clone(),
                span: *span,
            },
            Expr::IsNull { expr, negated } => Expr::IsNull {
                expr: expr.clone(),
                negated: *negated,
            },
            Expr::FalseAnd { left, right } => Expr::FalseAnd {
                left: left.clone(),
                right: right.clone(),
            },
            Expr::InList {
                expr,
                list,
                negated,
                candidate_affinity,
            } => Expr::InList {
                expr: expr.clone(),
                list: list.clone(),
                negated: *negated,
                candidate_affinity: candidate_affinity.clone(),
            },
            Expr::Between {
                expr,
                low,
                high,
                negated,
            } => Expr::Between {
                expr: expr.clone(),
                low: low.clone(),
                high: high.clone(),
                negated: *negated,
            },
            Expr::Case {
                operand,
                when_then,
                else_result,
            } => Expr::Case {
                operand: operand.clone(),
                when_then: when_then.clone(),
                else_result: else_result.clone(),
            },
            Expr::Cast { expr, type_name } => Expr::Cast {
                expr: expr.clone(),
                type_name: type_name.clone(),
            },
            Expr::Paren(e) => Expr::Paren(e.clone()),
            Expr::RowValue(items) => Expr::RowValue(items.clone()),
            Expr::Collate { expr, collation } => Expr::Collate {
                expr: expr.clone(),
                collation: collation.clone(),
            },
            Expr::Subquery(s) => Expr::Subquery(s.clone()),
            Expr::Exists { select, negated } => Expr::Exists {
                select: select.clone(),
                negated: *negated,
            },
            Expr::InSelect {
                expr,
                select,
                negated,
            } => Expr::InSelect {
                expr: expr.clone(),
                select: select.clone(),
                negated: *negated,
            },
        }
    }
}

/// Like [`try_walk_shallow`], but also descending into a function call's
/// `FILTER` predicate and aggregate `ORDER BY` terms (after its arguments).
pub fn try_walk_operands<'a, E>(
    e: &'a Expr,
    f: &mut impl FnMut(&'a Expr) -> core::result::Result<(), E>,
) -> core::result::Result<(), E> {
    let mut stack: Vec<&'a Expr> = Vec::new();
    let mut next = Some(e);
    while let Some(n) = next.take().or_else(|| stack.pop()) {
        f(n)?;
        let start = stack.len();
        n.for_each_child(|c| stack.push(c));
        if let Expr::Function {
            filter, order_by, ..
        } = n
        {
            stack.extend(filter.as_deref());
            stack.extend(order_by.iter().map(|t| &t.expr));
        }
        stack[start..].reverse();
    }
    Ok(())
}

/// [`walk_shallow`] with a fallible visitor: stops at (and returns) the first
/// error, in pre-order.
pub fn try_walk_shallow<'a, E>(
    e: &'a Expr,
    f: &mut impl FnMut(&'a Expr) -> core::result::Result<(), E>,
) -> core::result::Result<(), E> {
    let mut stack: Vec<&'a Expr> = Vec::new();
    let mut next = Some(e);
    while let Some(n) = next.take().or_else(|| stack.pop()) {
        f(n)?;
        let start = stack.len();
        n.for_each_child(|c| stack.push(c));
        stack[start..].reverse();
    }
    Ok(())
}

/// Visit `e` and every sub-expression reachable through
/// [`Expr::for_each_child`] in pre-order, without native recursion — so an
/// arbitrarily deep tree costs heap, not stack.
pub fn walk_shallow<'a>(e: &'a Expr, f: &mut impl FnMut(&'a Expr)) {
    // The root is visited without touching the (lazily allocated) stack, so
    // walking a leaf never allocates.
    let mut stack: Vec<&'a Expr> = Vec::new();
    let mut next = Some(e);
    while let Some(n) = next.take().or_else(|| stack.pop()) {
        f(n);
        let start = stack.len();
        n.for_each_child(|c| stack.push(c));
        // Children were pushed in source order; visit the first one next.
        stack[start..].reverse();
    }
}

/// A scalar expression.
#[derive(Debug, PartialEq)]
pub enum Expr {
    /// A literal value, with the source byte span of its token when parsed
    /// from SQL text (the shell's error caret points at it); synthetic
    /// literals carry [`Span::none`]. The span does not affect equality.
    Literal(Literal, Span),
    /// A bound parameter, with the source byte span of its token (as for
    /// [`Literal`](Self::Literal)).
    Parameter(Param, Span),
    /// A column reference, optionally table-qualified.
    Column {
        /// `schema.` qualifier of a three-part `schema.table.column` reference,
        /// if any. Only ever set together with [`table`](Self::Column::table);
        /// it must name the database the table actually lives in, otherwise the
        /// reference is `no such column: schema.table.column` (SQLite validates
        /// the qualifier even when the named database exists).
        schema: Option<String>,
        /// `table.` qualifier, if any.
        table: Option<String>,
        /// Column name.
        column: String,
        /// Whether the (unqualified) column name was written as a double-quoted
        /// identifier (`"foo"`), which SQLite treats as a possible string-literal
        /// typo: an unresolved such name is reported as
        /// `no such column: "foo" - should this be a string literal in
        /// single-quotes?`. Bare words, `[bracketed]`, `` `backtick` ``, and any
        /// table-qualified reference set this to `false`.
        quoted: bool,
        /// Source byte span of this reference, when parsed from SQL text; used
        /// to rewrite the exact occurrence during `RENAME COLUMN`. Synthetic
        /// (desugared) references carry [`Span::none`]. Does not affect equality.
        span: Span,
    },
    /// A unary operation.
    Unary {
        /// The operator.
        op: UnaryOp,
        /// The operand.
        expr: Box<Expr>,
    },
    /// A binary operation.
    Binary {
        /// The operator.
        op: BinaryOp,
        /// Left operand.
        left: Box<Expr>,
        /// Right operand.
        right: Box<Expr>,
        /// The operator token's source span, when parsed from SQL text:
        /// SQLite builds `LIKE`, `GLOB`, `->` and `->>` as calls named by
        /// that token (`sqlite3ExprFunction`), which is where an error at
        /// the call points. Does not affect equality.
        span: Span,
    },
    /// A function call.
    Function {
        /// Function name.
        name: String,
        /// `COUNT(DISTINCT …)` etc.
        distinct: bool,
        /// Arguments (`COUNT(*)` has an empty list with `star = true`).
        args: Vec<Expr>,
        /// Whether the argument was `*`.
        star: bool,
        /// `FILTER (WHERE …)` — restricts which rows an aggregate/window function
        /// consumes.
        filter: Option<Box<Expr>>,
        /// `ORDER BY …` inside an aggregate call (`group_concat(x ORDER BY y)`).
        order_by: Vec<OrderTerm>,
        /// `OVER (…)` window specification, making this a window-function call.
        over: Option<WindowSpec>,
        /// Source byte span of the function name, when parsed from SQL text; used
        /// to place the shell's error caret on the exact call (e.g. an arity error
        /// on a repeated function name). Synthetic calls carry [`Span::none`]. Does
        /// not affect equality.
        span: Span,
    },
    /// `left AND right` with a literal-false operand and no function call,
    /// which `sqlite3ExprAnd` folds to the integer `0` at parse time. Only
    /// built when an operand had parse-time side effects SQLite keeps after
    /// deleting it — subqueries (each took a `selId`) or bound parameters
    /// (each took a number) — so that converting the statement can repeat
    /// them. Otherwise the fold is a plain [`IsNull`](Self::IsNull) over `0`.
    /// Walks treat it as the integer leaf it folded to.
    FalseAnd {
        /// The deleted left operand.
        left: Box<Expr>,
        /// The deleted right operand.
        right: Box<Expr>,
    },
    /// `expr IS [NOT] NULL`.
    IsNull {
        /// The tested expression.
        expr: Box<Expr>,
        /// `IS NOT NULL`?
        negated: bool,
    },
    /// `expr [NOT] IN (list)`.
    InList {
        /// The tested expression.
        expr: Box<Expr>,
        /// Candidate list.
        list: Vec<Expr>,
        /// `NOT IN`?
        negated: bool,
        /// Comparison affinity contributed by the candidate side, as a canonical
        /// type name (`"INTEGER"`/`"TEXT"`/`"REAL"`/`"NUMERIC"`/`"BLOB"`).
        ///
        /// `None` for an ordinary `IN (list)`: each element carries its own
        /// (usually NONE) comparison affinity and the left operand's affinity
        /// drives every comparison. `Some(t)` was set only by the deleted
        /// tree-walking executor when it folded a non-correlated bare-column
        /// `x IN (SELECT col)` (the parser never sets it) — SQLite then
        /// compares under `combine(left_aff, col_aff)`, where `col_aff` is the
        /// candidate column's affinity (which a plain literal list would not
        /// supply). The VDBE compiler feeds this as the right-operand affinity of
        /// every element comparison so the existing `Op::Compare` reproduces the
        /// `IN (SELECT)` semantics exactly. A type-name `String` (not an `eval`
        /// type) keeps `ast.rs` free of an `exec` dependency, like `Expr::Cast`.
        candidate_affinity: Option<String>,
    },
    /// `expr [NOT] BETWEEN low AND high`.
    Between {
        /// The tested expression.
        expr: Box<Expr>,
        /// Lower bound.
        low: Box<Expr>,
        /// Upper bound.
        high: Box<Expr>,
        /// `NOT BETWEEN`?
        negated: bool,
    },
    /// A `CASE` expression.
    Case {
        /// Optional base operand (`CASE x WHEN …`).
        operand: Option<Box<Expr>>,
        /// `(when, then)` pairs.
        when_then: Vec<(Expr, Expr)>,
        /// `ELSE` result.
        else_result: Option<Box<Expr>>,
    },
    /// `CAST(expr AS type)`.
    Cast {
        /// The cast operand.
        expr: Box<Expr>,
        /// The target type name.
        type_name: String,
    },
    /// A parenthesized expression (kept for fidelity; semantically transparent).
    Paren(Box<Expr>),
    /// A row value `(a, b, …)` with two or more elements — used in comparisons
    /// (`(a,b) < (c,d)`) and `IN` lists (`(a,b) IN ((1,2),(3,4))`).
    RowValue(Vec<Expr>),
    /// `expr COLLATE name` — assigns a collating sequence for comparison.
    Collate {
        /// The operand.
        expr: Box<Expr>,
        /// The collation name (`BINARY`/`NOCASE`/`RTRIM`).
        collation: String,
    },
    /// A scalar subquery `(SELECT …)` — yields its first row's first column.
    Subquery(Box<Select>),
    /// `[NOT] EXISTS (SELECT …)`.
    Exists {
        /// The subquery to test for any rows.
        select: Box<Select>,
        /// `NOT EXISTS`?
        negated: bool,
    },
    /// `expr [NOT] IN (SELECT …)`.
    InSelect {
        /// The tested expression.
        expr: Box<Expr>,
        /// The subquery whose first column is the candidate set.
        select: Box<Select>,
        /// `NOT IN`?
        negated: bool,
    },
}

impl Expr {
    /// A literal with no source position ([`Expr::Literal`] with
    /// [`Span::none`]).
    pub fn literal(l: Literal) -> Expr {
        Expr::Literal(l, Span::none())
    }

    /// A bound parameter with no source position ([`Expr::Parameter`] with
    /// [`Span::none`]).
    pub fn parameter(p: Param) -> Expr {
        Expr::Parameter(p, Span::none())
    }
}

/// A literal value in an expression.
#[derive(Debug, Clone, PartialEq)]
pub enum Literal {
    /// `NULL`.
    Null,
    /// An integer.
    Integer(i64),
    /// A real.
    Real(f64),
    /// A text string.
    Str(String),
    /// A blob.
    Blob(Vec<u8>),
    /// `TRUE` / `FALSE` (stored as 1/0 in SQLite, kept distinct for clarity).
    Boolean(bool),
}

/// Unary operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    /// `-x`
    Negate,
    /// `+x`
    Identity,
    /// `NOT x`
    Not,
    /// `~x`
    BitNot,
}

/// Binary operators, grouped roughly by precedence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    /// `OR`
    Or,
    /// `AND`
    And,
    /// `=`
    Eq,
    /// `<>` / `!=`
    NotEq,
    /// `<`
    Lt,
    /// `<=`
    LtEq,
    /// `>`
    Gt,
    /// `>=`
    GtEq,
    /// `IS`
    Is,
    /// `IS NOT`
    IsNot,
    /// `LIKE`
    Like,
    /// `GLOB`
    Glob,
    /// `+`
    Add,
    /// `-`
    Sub,
    /// `*`
    Mul,
    /// `/`
    Div,
    /// `%`
    Mod,
    /// `||`
    Concat,
    /// `&`
    BitAnd,
    /// `|`
    BitOr,
    /// `<<`
    LShift,
    /// `>>`
    RShift,
    /// `->` — JSON extract, returning the result as JSON.
    JsonExtract,
    /// `->>` — JSON extract, returning the result as a SQL text/value.
    JsonExtractText,
}
