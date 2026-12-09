//! `completion` (ext/misc/completion.c): the eponymous virtual table the
//! `sqlite3` shell's tab completion reads — the keywords, then the
//! databases, the tables and the columns whose names start with the
//! prefix. Registered on a connection by
//! [`Connection::register_shell_modules`](crate::Connection::register_shell_modules).

use crate::error::{Error, Result};
use crate::value::Value;
use crate::vm::codegen::vtab::*;
use crate::vm::vdbe::mem::Mem;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// `COMPLETION_*` phases.
const COMPLETION_KEYWORDS: i64 = 1;
const COMPLETION_DATABASES: i64 = 7;
const COMPLETION_TABLES: i64 = 8;
const COMPLETION_COLUMNS: i64 = 9;
const COMPLETION_EOF: i64 = 11;

/// `COMPLETION_COLUMN_*`.
const COMPLETION_COLUMN_CANDIDATE: i32 = 0;
const COMPLETION_COLUMN_PREFIX: i32 = 1;
const COMPLETION_COLUMN_WHOLELINE: i32 = 2;
const COMPLETION_COLUMN_PHASE: i32 = 3;

/// The `xConnect` of `completion`.
pub(crate) fn completion_connect() -> VtabConnect {
    VtabConnect {
        decl: String::from(
            "CREATE TABLE x(  candidate TEXT,  prefix TEXT HIDDEN,  wholeline TEXT HIDDEN,  \
             phase INT HIDDEN)",
        ),
        module: Box::new(CompletionVtab),
        b_all_schemas: false,
    }
}

/// `completionModule`.
#[derive(Debug)]
struct CompletionVtab;

/// `completion_cursor`, with the candidates materialized by `xFilter`.
#[derive(Default)]
struct CompletionCursor {
    /// `zPrefix`.
    prefix: Option<String>,
    /// `zLine`.
    line: Option<String>,
    /// The candidates and the phase each was found in.
    rows: Vec<(Option<Vec<u8>>, i64)>,
    /// The current row.
    k: usize,
}

impl VtabModule for CompletionVtab {
    /// `completionBestIndex`.
    fn best_index(&self, info: &mut IndexInfo) -> Result<bool> {
        let mut idx_num = 0;
        let (mut prefix_idx, mut wholeline_idx) = (None, None);
        for (i, c) in info.a_constraint.iter().enumerate() {
            if !c.usable || c.op != SQLITE_INDEX_CONSTRAINT_EQ {
                continue;
            }
            match c.i_column {
                COMPLETION_COLUMN_PREFIX => {
                    prefix_idx = Some(i);
                    idx_num |= 1;
                }
                COMPLETION_COLUMN_WHOLELINE => {
                    wholeline_idx = Some(i);
                    idx_num |= 2;
                }
                _ => {}
            }
        }
        let mut n_arg = 0;
        for j in [prefix_idx, wholeline_idx].into_iter().flatten() {
            n_arg += 1;
            let u = &mut info.a_constraint_usage[j];
            u.argv_index = n_arg;
            u.omit = true;
        }
        info.idx_num = idx_num;
        info.estimated_cost = f64::from(5000 - 1000 * n_arg);
        info.estimated_rows = i64::from(500 - 100 * n_arg);
        Ok(BEST_INDEX_OK)
    }

    fn open(&self) -> Result<Box<dyn VtabCursor>> {
        Ok(Box::new(CompletionCursor::default()))
    }
}

/// `sqlite3_value_text` of an argument, `None` when empty or NULL (a C
/// string stops at its first NUL).
fn arg_text(m: &Mem) -> Option<String> {
    let z = match m.to_value() {
        crate::value::Value::Null => return None,
        crate::value::Value::Text(t) => t.as_bytes().to_vec(),
        crate::value::Value::Blob(b) => b.to_vec(),
        v => crate::exec::eval::to_text(&v).into_bytes(),
    };
    let n = z.iter().position(|&c| c == 0).unwrap_or(z.len());
    (n > 0).then(|| String::from_utf8_lossy(&z[..n]).into_owned())
}

/// `%w`: double the `"` of an identifier.
fn quote_w(z: &str) -> String {
    z.replace('"', "\"\"")
}

impl VtabCursor for CompletionCursor {
    /// `completionFilter`, with every `completionNext` phase run up front.
    fn filter(
        &mut self,
        ctx: &mut VtabCtx<'_, '_>,
        idx_num: i32,
        _idx_str: Option<&str>,
        argv: &mut [Mem],
    ) -> Result<()> {
        *self = CompletionCursor::default();
        let mut i_arg = 0;
        if idx_num & 1 != 0 {
            self.prefix = argv.get(i_arg).and_then(arg_text);
            i_arg = 1;
        }
        if idx_num & 2 != 0 {
            self.line = argv.get(i_arg).and_then(arg_text);
        }
        if self.prefix.is_none()
            && let Some(line) = &self.line
        {
            let b = line.as_bytes();
            let mut i = b.len();
            while i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_') {
                i -= 1;
            }
            if i < b.len() {
                self.prefix = Some(String::from_utf8_lossy(&b[i..]).into_owned());
            }
        }
        let prefix = self.prefix.clone().unwrap_or_default();
        let keep = |z: Option<&[u8]>| -> bool {
            if prefix.is_empty() {
                return true;
            }
            let z = z.unwrap_or(&[]);
            prefix.len() <= z.len() && z[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        };
        for kw in SQL_KEYWORDS {
            if keep(Some(kw.as_bytes())) {
                self.rows
                    .push((Some(kw.as_bytes().to_vec()), COMPLETION_KEYWORDS));
            }
        }
        let Some(host) = ctx.env.func_host else {
            return Ok(());
        };
        let query = |sql: &str| -> Result<Vec<Vec<Value>>> {
            host.vtab_query(sql)
                .unwrap_or_else(|| Err(Error::Error(String::from("no connection"))))
        };
        let dbs: Vec<String> = query("PRAGMA database_list")?
            .into_iter()
            .map(|r| match r.get(1) {
                Some(Value::Text(t)) => String::from(t.as_str()),
                _ => String::new(),
            })
            .collect();
        let text = |v: Option<&Value>| -> Option<Vec<u8>> {
            match v? {
                Value::Null => None,
                Value::Text(t) => Some(t.as_bytes().to_vec()),
                Value::Blob(b) => Some(b.to_vec()),
                other => Some(crate::exec::eval::to_text(other).into_bytes()),
            }
        };
        for d in &dbs {
            let z = Some(d.as_bytes().to_vec());
            if keep(z.as_deref()) {
                self.rows.push((z, COMPLETION_DATABASES));
            }
        }
        let tables = dbs
            .iter()
            .map(|d| format!("SELECT name FROM \"{}\".sqlite_schema", quote_w(d)))
            .collect::<Vec<_>>()
            .join(" UNION ");
        let columns = dbs
            .iter()
            .map(|d| {
                format!(
                    "SELECT pti.name FROM \"{}\".sqlite_schema AS sm JOIN \
                     pragma_table_xinfo(sm.name,'{}') AS pti WHERE sm.type='table'",
                    quote_w(d),
                    d.replace('\'', "''")
                )
            })
            .collect::<Vec<_>>()
            .join(" UNION ");
        for (sql, phase) in [(tables, COMPLETION_TABLES), (columns, COMPLETION_COLUMNS)] {
            if sql.is_empty() {
                continue;
            }
            for r in query(&sql)? {
                let z = text(r.first());
                if keep(z.as_deref()) {
                    self.rows.push((z, phase));
                }
            }
        }
        Ok(())
    }
    fn next(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<()> {
        self.k += 1;
        Ok(())
    }
    fn eof(&self) -> bool {
        self.k >= self.rows.len()
    }
    /// `completionColumn`.
    fn column(&mut self, _ctx: &mut VtabCtx<'_, '_>, i: i32, out: &mut Mem) -> Result<()> {
        match i {
            COMPLETION_COLUMN_CANDIDATE => {
                if let Some((Some(z), _)) = self.rows.get(self.k) {
                    out.set_str(z);
                }
            }
            COMPLETION_COLUMN_PREFIX => {
                if let Some(p) = &self.prefix {
                    out.set_str(p.as_bytes());
                }
            }
            COMPLETION_COLUMN_WHOLELINE => {
                if let Some(l) = &self.line {
                    out.set_str(l.as_bytes());
                }
            }
            COMPLETION_COLUMN_PHASE => {
                out.set_int(self.rows.get(self.k).map_or(COMPLETION_EOF, |r| r.1));
            }
            _ => {}
        }
        Ok(())
    }
    fn rowid(&mut self, _ctx: &mut VtabCtx<'_, '_>) -> Result<i64> {
        Ok(self.k as i64 + 1)
    }
}

/// SQLite's SQL keywords, in `sqlite3_keyword_name` order.
pub(crate) const SQL_KEYWORDS: [&str; 147] = [
    "REINDEX",
    "INDEXED",
    "INDEX",
    "DESC",
    "ESCAPE",
    "EACH",
    "CHECK",
    "KEY",
    "BEFORE",
    "FOREIGN",
    "FOR",
    "IGNORE",
    "REGEXP",
    "EXPLAIN",
    "INSTEAD",
    "ADD",
    "DATABASE",
    "AS",
    "SELECT",
    "TABLE",
    "LEFT",
    "THEN",
    "END",
    "DEFERRABLE",
    "ELSE",
    "EXCLUDE",
    "DELETE",
    "TEMPORARY",
    "TEMP",
    "OR",
    "ISNULL",
    "NULLS",
    "SAVEPOINT",
    "INTERSECT",
    "TIES",
    "NOTNULL",
    "NOT",
    "NO",
    "NULL",
    "LIKE",
    "EXCEPT",
    "TRANSACTION",
    "ACTION",
    "ON",
    "NATURAL",
    "ALTER",
    "RAISE",
    "EXCLUSIVE",
    "EXISTS",
    "CONSTRAINT",
    "INTO",
    "OFFSET",
    "OF",
    "SET",
    "TRIGGER",
    "RANGE",
    "GENERATED",
    "DETACH",
    "HAVING",
    "GLOB",
    "BEGIN",
    "INNER",
    "REFERENCES",
    "UNIQUE",
    "QUERY",
    "WITHOUT",
    "WITH",
    "OUTER",
    "RELEASE",
    "ATTACH",
    "BETWEEN",
    "NOTHING",
    "GROUPS",
    "GROUP",
    "CASCADE",
    "ASC",
    "DEFAULT",
    "CASE",
    "COLLATE",
    "CREATE",
    "CURRENT_DATE",
    "IMMEDIATE",
    "JOIN",
    "INSERT",
    "MATCH",
    "PLAN",
    "ANALYZE",
    "PRAGMA",
    "MATERIALIZED",
    "DEFERRED",
    "DISTINCT",
    "IS",
    "UPDATE",
    "VALUES",
    "VIRTUAL",
    "ALWAYS",
    "WHEN",
    "WHERE",
    "RECURSIVE",
    "ABORT",
    "AFTER",
    "RENAME",
    "AND",
    "DROP",
    "PARTITION",
    "AUTOINCREMENT",
    "TO",
    "IN",
    "CAST",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CROSS",
    "CURRENT_TIMESTAMP",
    "CURRENT_TIME",
    "CURRENT",
    "PRECEDING",
    "FAIL",
    "LAST",
    "FILTER",
    "REPLACE",
    "FIRST",
    "FOLLOWING",
    "FROM",
    "FULL",
    "LIMIT",
    "IF",
    "ORDER",
    "RESTRICT",
    "OTHERS",
    "OVER",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROWS",
    "ROW",
    "UNBOUNDED",
    "UNION",
    "USING",
    "VACUUM",
    "VIEW",
    "WINDOW",
    "DO",
    "BY",
    "INITIALLY",
    "ALL",
    "PRIMARY",
];
