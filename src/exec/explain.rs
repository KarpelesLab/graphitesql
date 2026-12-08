//! Plain `EXPLAIN <statement>`: a bytecode listing in SQLite's result shape.
//!
//! SQLite answers `EXPLAIN` with its VDBE program: one row per opcode with the
//! columns `addr, opcode, p1, p2, p3, p4, p5, comment`. graphitesql does not run
//! SQLite's VDBE, so a byte-identical listing is out of reach in general. What
//! this module guarantees:
//!
//! * **every** statement kind can be explained (it is never executed), with
//!   SQLite's eight columns and value types (`p4`/`comment` are NULL when empty);
//! * the program has SQLite's skeleton — `Init` jumping to the trailer,
//!   the body, `Halt`, then a `Transaction` (for statements touching the
//!   database) and a `Goto 0 1` back to the body;
//! * a `SELECT` that graphite's own VDBE compiles (constant selects and
//!   single-table scans) lists that real program, translated into SQLite's
//!   operand conventions (1-based registers, cursor 0, an `OpenRead` for the
//!   table). For simple shapes (`SELECT 1`, `SELECT a FROM t`) this matches
//!   SQLite exactly; graphite-specific opcodes (`Compare`, `GroupStep`, …) keep
//!   their own names;
//! * `BEGIN`/`COMMIT`/`ROLLBACK` match SQLite's `AutoCommit` programs exactly;
//! * every other statement lists the cursors it opens (`OpenRead` /
//!   `OpenWrite` with the b-tree root) around a `Noop` whose comment names the
//!   operation graphite performs natively.

use super::{Connection, QueryResult, Statement, Value};
use crate::error::Result;
use crate::sql::ast::{InsertSource, Select};
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

/// One listed instruction.
struct Insn {
    opcode: String,
    p1: i64,
    p2: i64,
    p3: i64,
    p4: Option<String>,
    p5: i64,
    comment: Option<String>,
}

fn insn(opcode: &str, p1: i64, p2: i64, p3: i64) -> Insn {
    Insn {
        opcode: opcode.to_string(),
        p1,
        p2,
        p3,
        p4: None,
        p5: 0,
        comment: None,
    }
}

impl Insn {
    fn p4(mut self, p4: impl Into<String>) -> Insn {
        self.p4 = Some(p4.into());
        self
    }
    fn p5(mut self, p5: i64) -> Insn {
        self.p5 = p5;
        self
    }
    fn comment(mut self, c: impl Into<String>) -> Insn {
        self.comment = Some(c.into());
        self
    }
}

/// Split a `Debug` rendering `Name { a: 1, b: Some(x) }` into its top-level
/// `(field, value)` pairs.
fn debug_fields(detail: &str) -> Vec<(String, String)> {
    let Some(open) = detail.find('{') else {
        return Vec::new();
    };
    let inner = detail[open + 1..].trim_end().trim_end_matches('}').trim();
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let mut prev_backslash = false;
    let mut cur = String::new();
    let mut push = |cur: &mut String| {
        if let Some((k, v)) = cur.split_once(':') {
            out.push((k.trim().to_string(), v.trim().to_string()));
        }
        cur.clear();
    };
    for ch in inner.chars() {
        if in_str {
            cur.push(ch);
            if ch == '"' && !prev_backslash {
                in_str = false;
            }
            prev_backslash = ch == '\\' && !prev_backslash;
            continue;
        }
        match ch {
            '"' => {
                in_str = true;
                prev_backslash = false;
                cur.push(ch);
            }
            '(' | '[' | '{' => {
                depth += 1;
                cur.push(ch);
            }
            ')' | ']' | '}' => {
                depth -= 1;
                cur.push(ch);
            }
            ',' if depth == 0 => push(&mut cur),
            _ => cur.push(ch),
        }
    }
    push(&mut cur);
    out
}

/// Field names of graphite VDBE operands that hold a register number.
fn is_register_field(name: &str) -> bool {
    matches!(
        name,
        "dest" | "start" | "src" | "reg" | "lhs" | "rhs" | "key_start" | "row_start" | "arg"
    )
}

/// Undo `Debug` string escaping of a `"…"` value.
fn unquote(v: &str) -> String {
    let inner = v
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .unwrap_or(v);
    inner.replace("\\\"", "\"").replace("\\\\", "\\")
}

/// Translate one graphite VDBE instruction into SQLite's operand conventions.
/// `shift` relocates jump targets (the prologue inserted before the body).
fn translate(opcode: &str, detail: &str, shift: i64) -> Insn {
    let fields = debug_fields(detail);
    let get = |k: &str| fields.iter().find(|(n, _)| n == k).map(|(_, v)| v.as_str());
    let int = |k: &str| get(k).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
    let reg = |k: &str| int(k) + 1;
    let target = |k: &str| int(k) + shift;
    match opcode {
        "Integer" => {
            let (v, d) = (int("value"), reg("dest"));
            insn("Integer", v, d, 0).comment(format!("r[{d}]={v}"))
        }
        "Real" => {
            let d = reg("dest");
            let v = get("value").unwrap_or("0").to_string();
            insn("Real", 0, d, 0)
                .p4(v.clone())
                .comment(format!("r[{d}]={v}"))
        }
        "Str" => {
            let d = reg("dest");
            let v = unquote(get("value").unwrap_or("\"\""));
            insn("String8", 0, d, 0)
                .p4(v.clone())
                .comment(format!("r[{d}]='{v}'"))
        }
        "Null" => {
            let d = reg("dest");
            insn("Null", 0, d, 0).comment(format!("r[{d}]=NULL"))
        }
        "Blob" => {
            let d = reg("dest");
            let len = get("value").map_or(0, |v| v.matches(',').count() as i64 + 1);
            let len = if get("value") == Some("[]") { 0 } else { len };
            insn("Blob", len, d, 0).comment(format!("r[{d}]= (len={len})"))
        }
        "Column" => {
            let (c, d) = (int("col"), reg("dest"));
            insn("Column", 0, c, d).comment(format!("r[{d}]= cursor 0 column {c}"))
        }
        "Rowid" => {
            let d = reg("dest");
            insn("Rowid", 0, d, 0).comment(format!("r[{d}]=rowid"))
        }
        "ResultRow" => {
            let (s, n) = (reg("start"), int("count"));
            let c = if n <= 1 {
                format!("output=r[{s}]")
            } else {
                format!("output=r[{s}..{}]", s + n - 1)
            };
            insn("ResultRow", s, n, 0).comment(c)
        }
        "Copy" => {
            let (s, d) = (reg("src"), reg("dest"));
            insn("Copy", s, d, 0).comment(format!("r[{d}]=r[{s}]"))
        }
        "Rewind" => insn("Rewind", 0, target("target"), 0),
        "Next" => insn("Next", 0, target("target"), 0).p5(1),
        "Goto" => insn("Goto", 0, target("target"), 0),
        "Halt" => insn("Halt", 0, 0, 0),
        _ => {
            // Generic: the integer operands in declaration order (registers made
            // 1-based, jump targets relocated) fill p1..p3; the full operand
            // rendering is the comment.
            let mut ps = Vec::new();
            for (k, v) in &fields {
                let Ok(n) = v.parse::<i64>() else { continue };
                ps.push(if k == "target" {
                    n + shift
                } else if is_register_field(k) {
                    n + 1
                } else {
                    n
                });
            }
            ps.resize(3, 0);
            let comment = detail
                .find('{')
                .map(|i| {
                    detail[i + 1..]
                        .trim()
                        .trim_end_matches('}')
                        .trim()
                        .to_string()
                })
                .filter(|s| !s.is_empty());
            let mut i = insn(opcode, ps[0], ps[1], ps[2]);
            i.comment = comment;
            i
        }
    }
}

impl Connection {
    /// The `EXPLAIN` listing for `stmt` (see the module docs).
    pub(super) fn explain_program(&self, stmt: &Statement) -> Result<QueryResult> {
        let program = match stmt {
            Statement::Begin => autocommit_program(0, 0),
            Statement::Commit => autocommit_program(1, 0),
            Statement::Rollback => autocommit_program(1, 1),
            Statement::Select(sel) => match self.compiled_select_listing(sel) {
                Some(p) => p,
                None => self.generic_program(stmt),
            },
            _ => self.generic_program(stmt),
        };
        Ok(QueryResult {
            columns: ["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"]
                .iter()
                .map(|s| String::from(*s))
                .collect(),
            rows: program
                .into_iter()
                .enumerate()
                .map(|(addr, i)| {
                    alloc::vec![
                        Value::Integer(addr as i64),
                        Value::Text(i.opcode.into()),
                        Value::Integer(i.p1),
                        Value::Integer(i.p2),
                        Value::Integer(i.p3),
                        i.p4.map_or(Value::Null, |s| Value::Text(s.into())),
                        Value::Integer(i.p5),
                        i.comment.map_or(Value::Null, |s| Value::Text(s.into())),
                    ]
                })
                .collect(),
        })
    }

    fn schema_cookie(&self) -> i64 {
        self.backend.source().header().schema_cookie as i64
    }

    /// The `(root page, column count)` of a main-schema table, if it exists.
    fn explain_table(&self, name: &str) -> Option<(i64, i64)> {
        let obj = self.schema.table(name)?;
        let ncols = self
            .table_meta(name, None)
            .map_or(0, |m| m.columns.len() as i64);
        Some((obj.rootpage as i64, ncols))
    }

    /// Translate graphite's compiled VDBE program for `sel`, if it compiles.
    fn compiled_select_listing(&self, sel: &Select) -> Option<Vec<Insn>> {
        let prog = self.compile_select_program(sel).ok()?;
        let rows = prog.explain_rows();
        let mut out = alloc::vec![insn("Init", 0, 0, 0)];
        let mut uses_table = false;
        if let Some(from) = &sel.from {
            let name = &from.first.name;
            let (root, _) = self.explain_table(name)?;
            // SQLite's OpenRead p4 is the number of leading columns the scan
            // reads (one past the highest column index used).
            let used = rows
                .iter()
                .filter(|(_, op, _)| op == "Column")
                .filter_map(|(_, _, d)| {
                    debug_fields(d)
                        .into_iter()
                        .find(|(k, _)| k == "col")
                        .and_then(|(_, v)| v.parse::<i64>().ok())
                })
                .max()
                .map_or(0, |c| c + 1);
            out.push(
                insn("OpenRead", 0, root, 0)
                    .p4(used.to_string())
                    .comment(format!("root={root} iDb=0; {name}")),
            );
            uses_table = true;
        }
        let shift = out.len() as i64;
        for (_, op, detail) in &rows {
            out.push(translate(op, detail, shift));
        }
        if out.last().map(|i| i.opcode.as_str()) != Some("Halt") {
            out.push(insn("Halt", 0, 0, 0));
        }
        Some(self.finish_program(out, uses_table.then_some(false)))
    }

    /// Patch the `Init` jump and append the trailer: a `Transaction` when the
    /// statement touches the database (`Some(write)`), then `Goto 0 1`.
    fn finish_program(&self, mut out: Vec<Insn>, txn: Option<bool>) -> Vec<Insn> {
        let start = out.len() as i64;
        out[0].p2 = start;
        out[0].comment = Some(format!("Start at {start}"));
        if let Some(write) = txn {
            out.push(
                insn("Transaction", 0, write as i64, self.schema_cookie())
                    .p4("0")
                    .p5(1)
                    .comment("usesStmtJournal=0"),
            );
        }
        out.push(insn("Goto", 0, 1, 0));
        out
    }

    /// The generic skeleton: cursors opened on the tables the statement reads
    /// or writes, a `Noop` naming the native operation, `Halt`, the trailer.
    fn generic_program(&self, stmt: &Statement) -> Vec<Insn> {
        let mut out = alloc::vec![insn("Init", 0, 0, 0)];
        let mut cursor = 0i64;
        let mut open = |out: &mut Vec<Insn>, name: &str, write: bool| {
            let (root, ncols) = if super::is_main_schema_table(name) {
                (1, 5)
            } else if let Some(t) = self.explain_table(name) {
                t
            } else {
                return;
            };
            let label = if root == 1 { "sqlite_master" } else { name };
            out.push(
                insn(
                    if write { "OpenWrite" } else { "OpenRead" },
                    cursor,
                    root,
                    0,
                )
                .p4(ncols.to_string())
                .comment(format!("root={root} iDb=0; {label}")),
            );
            cursor += 1;
        };
        let read_from = |out: &mut Vec<Insn>,
                         open: &mut dyn FnMut(&mut Vec<Insn>, &str, bool),
                         sel: &Select| {
            if let Some(from) = &sel.from {
                for t in core::iter::once(&from.first).chain(from.joins.iter().map(|j| &j.table)) {
                    if t.subquery.is_none() && !t.name.is_empty() {
                        open(out, &t.name, false);
                    }
                }
            }
        };
        let (what, txn): (String, Option<bool>) = match stmt {
            Statement::Select(sel) => {
                read_from(&mut out, &mut open, sel);
                ("SELECT".into(), sel.from.as_ref().map(|_| false))
            }
            Statement::Insert(ins) => {
                open(&mut out, &ins.table, true);
                if let InsertSource::Select(sel) = &ins.source {
                    read_from(&mut out, &mut open, sel);
                }
                (format!("INSERT INTO {}", ins.table), Some(true))
            }
            Statement::Update(u) => {
                open(&mut out, &u.table, true);
                (format!("UPDATE {}", u.table), Some(true))
            }
            Statement::Delete(d) => {
                open(&mut out, &d.table, true);
                (format!("DELETE FROM {}", d.table), Some(true))
            }
            Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::CreateView(_)
            | Statement::CreateVirtualTable(_)
            | Statement::CreateTrigger(_)
            | Statement::Drop(_)
            | Statement::Alter(_) => {
                open(&mut out, "sqlite_master", true);
                ("schema change".into(), Some(true))
            }
            Statement::Pragma(p) => (format!("PRAGMA {}", p.name), Some(false)),
            Statement::Savepoint(n) => (format!("SAVEPOINT {n}"), None),
            Statement::Release(n) => (format!("RELEASE {n}"), None),
            Statement::RollbackTo(n) => (format!("ROLLBACK TO {n}"), None),
            Statement::Vacuum { .. } => ("VACUUM".into(), None),
            Statement::Reindex { .. } => ("REINDEX".into(), Some(true)),
            Statement::Analyze(_) => ("ANALYZE".into(), Some(true)),
            Statement::Attach { .. } => ("ATTACH".into(), None),
            Statement::Detach(_) => ("DETACH".into(), None),
            _ => ("statement".into(), None),
        };
        out.push(
            insn("Noop", 0, 0, 0).comment(format!("{what} (executed natively by graphitesql)")),
        );
        out.push(insn("Halt", 0, 0, 0));
        self.finish_program(out, txn)
    }
}

/// SQLite's exact program for `BEGIN` / `COMMIT` / `ROLLBACK`.
fn autocommit_program(p1: i64, p2: i64) -> Vec<Insn> {
    alloc::vec![
        insn("Init", 0, 3, 0).comment("Start at 3"),
        insn("AutoCommit", p1, p2, 0),
        insn("Halt", 0, 0, 0),
        insn("Goto", 0, 1, 0),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_debug_fields() {
        let f = debug_fields("Compare { op: Eq, lhs: 2, la: Some(Blob), s: \"a, b\" }");
        assert_eq!(f.len(), 4);
        assert_eq!(f[1], ("lhs".into(), "2".into()));
        assert_eq!(f[3], ("s".into(), "\"a, b\"".into()));
    }
}
