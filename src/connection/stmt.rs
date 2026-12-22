//! Prepared statements stepped one row at a time (`sqlite3_prepare` /
//! `sqlite3_bind_*` / `sqlite3_step` / `sqlite3_column_*`).
//!
//! [`Connection::prepare`] returns a [`Statement`]; binding values and
//! calling [`Statement::query`] starts it and returns [`Rows`], whose
//! [`next`](Rows::next) runs the program to the next result row. A [`Row`]
//! borrows the program's result registers: reading a column copies nothing
//! until asked for an owned [`Value`]. Rows produced before a run-time error
//! have already been returned when [`Rows::next`] reports the error, exactly
//! as with `sqlite3_step`.
//!
//! ```
//! use graphitesql::{Connection, Value, ValueRef};
//!
//! let mut db = Connection::open_memory()?;
//! db.execute_batch("CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'one'), (2, 'two');")?;
//! let mut stmt = db.prepare("SELECT a, b FROM t WHERE a >= ?1 ORDER BY a")?;
//! stmt.bind(1, Value::Integer(2))?;
//! let mut rows = stmt.query()?;
//! assert_eq!(rows.columns(), ["a", "b"]);
//! while let Some(row) = rows.next()? {
//!     assert_eq!(row.get_ref(0), Some(ValueRef::Integer(2)));
//!     assert_eq!(row.get_ref(1), Some(ValueRef::Text("two")));
//! }
//! # Ok::<(), graphitesql::Error>(())
//! ```

use super::vm_route::{RunSlot, SelectRun, mem_to_value};
use super::{Connection, Opened, Params, QueryResult};
use crate::error::{Error, Result};
use crate::value::{Value, ValueRef};
use crate::vm::vdbe::mem::{
    MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, MEM_ZERO, Mem,
};
use alloc::string::String;
use alloc::vec::Vec;

/// `SQLITE_MAX_SCHEMA_RETRY`: how many times a statement that keeps meeting
/// a stale schema before its first row is run again.
const SQLITE_MAX_SCHEMA_RETRY: usize = 50;

impl Connection {
    /// Prepare a statement for row-at-a-time execution (`sqlite3_prepare`).
    ///
    /// The statement text is checked for syntax errors now; the statement is
    /// compiled (or its cached program reused) when it is started by
    /// [`Statement::query`]. A statement prepared this way runs anything
    /// [`query`](Self::query) runs, with the same results and errors.
    ///
    /// The [`Statement`] borrows the connection, so the connection cannot be
    /// written through ([`execute`](Self::execute) and friends) while it
    /// lives; drop it first.
    pub fn prepare(&self, sql: &str) -> Result<Statement<'_>> {
        crate::util::stack::enter();
        let mut slot = RunSlot::default();
        // A text whose program is already cached parsed before.
        slot.hint = self.vm_text_hit(sql);
        if slot.hint.is_none() {
            self.parse_cached(sql)
                .map_err(|e| self.locate_error(sql, e))?;
        }
        Ok(Statement {
            conn: self,
            sql: String::from(sql),
            params: Params::default(),
            slot,
        })
    }
}

/// A prepared statement (`sqlite3_stmt`), created by
/// [`Connection::prepare`].
///
/// Bind parameter values with [`bind`](Self::bind) /
/// [`bind_name`](Self::bind_name), then start it with
/// [`query`](Self::query). The bindings persist across runs, so a statement
/// can be re-run with only the changed values re-bound (`sqlite3_reset` keeps
/// them; [`clear_bindings`](Self::clear_bindings) clears them).
pub struct Statement<'c> {
    conn: &'c Connection,
    sql: String,
    params: Params,
    slot: RunSlot,
}

impl core::fmt::Debug for Statement<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Statement")
            .field("sql", &self.sql)
            .field("params", &self.params)
            .finish_non_exhaustive()
    }
}

impl<'c> Statement<'c> {
    /// The statement's SQL text (`sqlite3_sql`).
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// Bind `value` to the parameter numbered `index` (`?NNN`, or the
    /// `index`-th `?`), counting from 1 (`sqlite3_bind_*`). A parameter
    /// left unbound reads as `NULL`; a binding the statement has no
    /// parameter for is ignored.
    ///
    /// # Errors
    ///
    /// `index` 0 is out of range.
    pub fn bind(&mut self, index: usize, value: Value) -> Result<()> {
        let Some(i) = index.checked_sub(1) else {
            return Err(Error::Error(String::from("column index out of range")));
        };
        let p = &mut self.params.positional;
        if p.len() <= i {
            p.resize(i + 1, Value::Null);
        }
        p[i] = value;
        Ok(())
    }

    /// Bind `value` to the named parameter `name`, written with its sigil
    /// (`:id`, `@id`, `$id`) as in the SQL text.
    pub fn bind_name(&mut self, name: &str, value: Value) {
        let named = &mut self.params.named;
        match named.iter_mut().find(|(k, _)| k == name) {
            Some((_, v)) => *v = value,
            None => named.push((String::from(name), value)),
        }
    }

    /// Replace every binding with `params`.
    pub fn bind_params(&mut self, params: &Params) {
        self.params.clone_from(params);
    }

    /// Clear every binding (`sqlite3_clear_bindings`): all parameters read
    /// as `NULL` again.
    pub fn clear_bindings(&mut self) {
        self.params.positional.clear();
        self.params.named.clear();
    }

    /// Start the statement with its current bindings, returning its result
    /// rows to be stepped with [`Rows::next`].
    ///
    /// A `SELECT` runs on the VM one row per [`Rows::next`]; any other
    /// statement [`Connection::query`] accepts (a `PRAGMA`, `EXPLAIN`) runs
    /// to completion here and its rows are then returned one by one.
    ///
    /// # Errors
    ///
    /// The errors [`Connection::query`] reports before producing a row: an
    /// unknown table or column, a statement that does not return rows (it
    /// must run through [`Connection::execute`]), a busy database, …
    pub fn query(&mut self) -> Result<Rows<'_>> {
        let Statement {
            conn,
            sql,
            params,
            slot,
        } = self;
        let conn: &Connection = conn;
        let sql: &str = sql;
        let params: &Params = params;
        crate::util::stack::enter();
        let live = conn.misc.stmt_begin(sql);
        match conn.query_open(sql, params, slot) {
            Ok(opened) => Ok(Rows::new(conn, sql, params, opened, live, 0)),
            Err(e) => {
                conn.misc.stmt_end(live);
                Err(conn.locate_error(sql, e))
            }
        }
    }
}

/// The result rows of a running [`Statement`] (see [`Statement::query`]).
///
/// [`next`](Self::next) steps the statement to its next row. The statement
/// keeps the database's read lock until its last row has been read, an
/// error is returned, or the `Rows` is dropped (`sqlite3_reset`).
pub struct Rows<'s> {
    conn: &'s Connection,
    sql: &'s str,
    params: &'s Params,
    state: State<'s>,
    /// The statement's entry in `sqlite_stmt`.
    live: Option<u64>,
    /// How many times the statement met a stale schema before its first
    /// row and was run again.
    retry: usize,
}

/// Where a [`Rows`] stands.
///
/// The running program is kept inline: boxing it would cost an allocation
/// per query, and the value is moved only once, when the query starts.
#[allow(clippy::large_enum_variant)]
enum State<'s> {
    /// A `SELECT` running on the VM. `row` holds the current row when it had
    /// to be converted (a zero-filled blob is materialized).
    Select {
        run: SelectRun<'s>,
        row: Option<Vec<Value>>,
    },
    /// A complete result being returned row by row.
    Rows {
        result: QueryResult,
        /// The index of the next row; the current one is the one before.
        next: usize,
    },
    /// Finished (the column names are kept).
    Done(Columns<'s>),
}

/// The column names of a finished [`Rows`].
enum Columns<'s> {
    Borrowed(&'s [String]),
    Owned(Vec<String>),
}

impl core::fmt::Debug for Rows<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Rows")
            .field("sql", &self.sql)
            .field("columns", &self.columns())
            .finish_non_exhaustive()
    }
}

impl<'s> Rows<'s> {
    pub(super) fn new(
        conn: &'s Connection,
        sql: &'s str,
        params: &'s Params,
        opened: Opened<'s>,
        live: Option<u64>,
        retry: usize,
    ) -> Rows<'s> {
        let state = match opened {
            Opened::Rows(result) => State::Rows { result, next: 0 },
            Opened::Select(run) => State::Select { run, row: None },
        };
        Rows {
            conn,
            sql,
            params,
            state,
            live,
            retry,
        }
    }

    /// The result column names (`sqlite3_column_name`), in order.
    pub fn columns(&self) -> &[String] {
        match &self.state {
            State::Select { run, .. } => run.columns(),
            State::Rows { result, .. } => &result.columns,
            State::Done(Columns::Borrowed(c)) => c,
            State::Done(Columns::Owned(c)) => c,
        }
    }

    /// The number of result columns (`sqlite3_column_count`).
    pub fn column_count(&self) -> usize {
        self.columns().len()
    }

    /// Step to the next result row (`sqlite3_step`): `Ok(None)` once every
    /// row has been returned.
    ///
    /// # Errors
    ///
    /// A run-time error of the statement (a constraint, an overflow, a
    /// malformed JSON argument, …). The rows before it have been returned;
    /// the statement is finished and later calls return `Ok(None)`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Row<'_>>> {
        crate::util::stack::enter();
        match self.advance() {
            Ok(true) => Ok(Some(self.current())),
            Ok(false) => Ok(None),
            Err(e) => Err(self.conn.locate_error(self.sql, e)),
        }
    }

    /// The row the last [`advance`](Self::advance) stopped on.
    fn current(&self) -> Row<'_> {
        match &self.state {
            State::Select { row: Some(v), .. } => Row(RowData::Values(v)),
            State::Select { run, row: None } => Row(RowData::Mem(run.row())),
            State::Rows { result, next } => Row(RowData::Values(&result.rows[*next - 1])),
            State::Done(_) => Row(RowData::Values(&[])),
        }
    }

    /// Step to the next row (`true`) or the end (`false`), without
    /// locating errors.
    fn advance(&mut self) -> Result<bool> {
        match &mut self.state {
            State::Select { run, row } => {
                let first = !run.started;
                let r = self.conn.select_run_step(run);
                match r {
                    Ok(true) => {
                        let regs = run.row();
                        if regs.iter().any(|m| m.flags & MEM_ZERO != 0) {
                            *row = Some(regs.iter().map(mem_to_value).collect());
                        } else {
                            *row = None;
                        }
                        Ok(true)
                    }
                    Ok(false) => {
                        self.finish(true);
                        Ok(false)
                    }
                    Err(e) => {
                        self.finish(false);
                        if first && self.conn.select_schema_retry(&e) {
                            // Nothing ran: run the statement again on the
                            // reloaded schema.
                            if self.retry >= SQLITE_MAX_SCHEMA_RETRY {
                                return Err(Error::Error(String::from(
                                    "database schema has changed",
                                )));
                            }
                            let result =
                                self.conn
                                    .query_collect(self.sql, self.params, self.retry + 1)?;
                            self.state = State::Rows { result, next: 0 };
                            return self.advance();
                        }
                        Err(e)
                    }
                }
            }
            State::Rows { result, next } => {
                if *next < result.rows.len() {
                    *next += 1;
                    Ok(true)
                } else {
                    self.finish(true);
                    Ok(false)
                }
            }
            State::Done(_) => Ok(false),
        }
    }

    /// End the statement, releasing its locks.
    fn finish(&mut self, completed: bool) {
        let done = match &self.state {
            State::Select { run, .. } => State::Done(Columns::Borrowed(run.columns())),
            State::Rows { .. } => State::Done(Columns::Owned(Vec::new())),
            State::Done(_) => {
                self.conn.misc.stmt_end(self.live.take());
                return;
            }
        };
        match core::mem::replace(&mut self.state, done) {
            State::Select { run, .. } => self.conn.select_run_finish(run, self.sql, completed),
            State::Rows { result, .. } => self.state = State::Done(Columns::Owned(result.columns)),
            State::Done(_) => {}
        }
        self.conn.misc.stmt_end(self.live.take());
    }

    /// Every remaining row, collected (errors not located).
    pub(super) fn collect_raw(mut self) -> Result<QueryResult> {
        // A complete result is handed over as is.
        if let State::Rows { result, next: 0 } = &mut self.state {
            let result = core::mem::take(result);
            self.state = State::Done(Columns::Owned(Vec::new()));
            return Ok(result);
        }
        let columns = self.columns().to_vec();
        let mut rows = Vec::new();
        while self.advance()? {
            rows.push(self.current().to_vec());
        }
        Ok(QueryResult { columns, rows })
    }
}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        self.finish(false);
    }
}

/// One result row of a [`Rows`], borrowed from the running statement until
/// the next [`Rows::next`].
///
/// Columns are numbered from 0. Reading a column through
/// [`get_ref`](Self::get_ref) or [`get_bytes`](Self::get_bytes) borrows the
/// value; [`get`](Self::get) and [`to_vec`](Self::to_vec) copy it out.
#[derive(Clone, Copy)]
pub struct Row<'r>(RowData<'r>);

#[derive(Clone, Copy)]
enum RowData<'r> {
    Mem(&'r [Mem]),
    Values(&'r [Value]),
}

impl core::fmt::Debug for Row<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list()
            .entries((0..self.len()).filter_map(|i| self.get_ref(i)))
            .finish()
    }
}

impl<'r> Row<'r> {
    /// The number of columns.
    pub fn len(&self) -> usize {
        match self.0 {
            RowData::Mem(m) => m.len(),
            RowData::Values(v) => v.len(),
        }
    }

    /// Whether the row has no columns.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A borrowed view of column `i` (`sqlite3_column_*`), `None` past the
    /// last column.
    ///
    /// Text that is not valid UTF-8 reads as `""` here (as through
    /// [`Text::as_str`](crate::Text::as_str)); [`get`](Self::get) and
    /// [`get_bytes`](Self::get_bytes) return its exact bytes.
    pub fn get_ref(&self, i: usize) -> Option<ValueRef<'r>> {
        Some(match self.0 {
            RowData::Mem(m) => mem_ref(m.get(i)?),
            RowData::Values(v) => match v.get(i)? {
                Value::Null => ValueRef::Null,
                Value::Integer(n) => ValueRef::Integer(*n),
                Value::Real(r) => ValueRef::Real(*r),
                Value::Text(t) => ValueRef::Text(t.as_str()),
                Value::Blob(b) => ValueRef::Blob(b),
            },
        })
    }

    /// The bytes of column `i` if it is text or a blob (exact, even for
    /// text that is not valid UTF-8); `None` for another type or past the
    /// last column.
    pub fn get_bytes(&self, i: usize) -> Option<&'r [u8]> {
        match self.0 {
            RowData::Mem(m) => {
                let m = m.get(i)?;
                (m.flags & MEM_NULL == 0 && m.flags & (MEM_STR | MEM_BLOB) != 0)
                    .then_some(m.z.as_slice())
            }
            RowData::Values(v) => match v.get(i)? {
                Value::Text(t) => Some(t.as_bytes()),
                Value::Blob(b) => Some(b),
                _ => None,
            },
        }
    }

    /// An owned copy of column `i`, `None` past the last column.
    pub fn get(&self, i: usize) -> Option<Value> {
        match self.0 {
            RowData::Mem(m) => m.get(i).map(mem_to_value),
            RowData::Values(v) => v.get(i).cloned(),
        }
    }

    /// An owned copy of every column.
    pub fn to_vec(&self) -> Vec<Value> {
        match self.0 {
            RowData::Mem(m) => m.iter().map(mem_to_value).collect(),
            RowData::Values(v) => v.to_vec(),
        }
    }
}

/// The [`ValueRef`] of a result register (`sqlite3_column_*`; see
/// [`mem_to_value`]).
fn mem_ref(m: &Mem) -> ValueRef<'_> {
    let f = m.flags;
    if f & MEM_NULL != 0 {
        ValueRef::Null
    } else if f & MEM_INT != 0 {
        ValueRef::Integer(m.i)
    } else if f & MEM_INTREAL != 0 {
        ValueRef::Real(m.i as f64)
    } else if f & MEM_REAL != 0 {
        ValueRef::Real(m.r)
    } else if f & MEM_STR != 0 {
        ValueRef::Text(core::str::from_utf8(&m.z).unwrap_or(""))
    } else if f & MEM_BLOB != 0 {
        // A zero-filled blob's row is materialized (see `Rows::advance`).
        ValueRef::Blob(&m.z)
    } else {
        ValueRef::Null
    }
}
