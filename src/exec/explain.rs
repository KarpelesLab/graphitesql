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
//! * DML and DDL whose program SQLite derives from the schema alone match it
//!   exactly, operands and comments included (checked against the real
//!   `sqlite3`'s `bytecode()` function) — on a rowid table in `main` without
//!   triggers, `CHECK`/`NOT NULL`/`UNIQUE`/foreign-key enforcement,
//!   generated columns, `AUTOINCREMENT` or `STRICT` typing:
//!   - `INSERT INTO t [(cols)] VALUES (…)` — one row of literals (numbers,
//!     strings, `NULL`, `TRUE`/`FALSE`), on a table without indexes or column
//!     defaults, an `INTEGER PRIMARY KEY` value being an integer literal;
//!   - `DELETE FROM t WHERE rowid = N` (or the `INTEGER PRIMARY KEY` column)
//!     on a table without indexes, and an unconditional `DELETE FROM t`;
//!   - `UPDATE t SET c = <literal>, … WHERE rowid = N` on a table without
//!     indexes or column defaults, not assigning the `INTEGER PRIMARY KEY`;
//!   - `CREATE TABLE` (with or without `IF NOT EXISTS`) in `main` whose
//!     constraints create no automatic index (no `UNIQUE` or non-`INTEGER`
//!     `PRIMARY KEY`) and no `AUTOINCREMENT`, `WITHOUT ROWID` or `AS SELECT`;
//! * every other statement lists the cursors it opens (`OpenRead` /
//!   `OpenWrite` with the b-tree root) around a `Noop` whose comment names the
//!   operation graphite performs natively.

use super::eval::Affinity;
use super::{Connection, QueryResult, Statement, TableMeta, Value};
use crate::error::Result;
use crate::schema::ObjectType;
use crate::sql::ast::{
    BinaryOp, ColumnConstraint, CreateTable, Delete, Expr, Insert, InsertSource, Literal,
    OnConflict, Select, TableConstraint, UnaryOp, Update,
};
use alloc::format;
use alloc::rc::Rc;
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
        "Integer" => int_insn(int("value"), reg("dest")),
        "Real" => {
            let v = get("value")
                .and_then(|v| v.parse::<f64>().ok())
                .unwrap_or(0.0);
            real_insn(v, reg("dest"))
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

/// `Integer` (a 32-bit value) or `Int64` — SQLite 3.55 keeps a 64-bit operand
/// inline, its low half in `p1` and its high half in `p3`.
fn int_insn(v: i64, dest: i64) -> Insn {
    if let Ok(small) = i32::try_from(v) {
        insn("Integer", small as i64, dest, 0).comment(format!("r[{dest}]={v}"))
    } else {
        insn("Int64", v as i32 as i64, dest, (v >> 32) as i32 as i64)
            .comment(format!("r[{dest}]={v}"))
    }
}

/// `Real`, the value's bits inline (low half `p1`, high half `p3`) and the
/// comment in SQLite's `%.16g`.
fn real_insn(v: f64, dest: i64) -> Insn {
    let bits = v.to_bits() as i64;
    let text = match super::datetime::printf(&[Value::Text("%.16g".into()), Value::Real(v)]) {
        Value::Text(t) => t.to_string(),
        _ => String::new(),
    };
    insn("Real", bits as i32 as i64, dest, (bits >> 32) as i32 as i64)
        .comment(format!("r[{dest}]={text}"))
}

/// The instruction loading literal `e` into register `dest`, if `e` is a
/// literal SQLite codes inline (`sqlite3ExprCodeTarget`).
fn literal_insn(e: &Expr, dest: i64) -> Option<Insn> {
    match e {
        Expr::Literal(Literal::Integer(v)) => Some(int_insn(*v, dest)),
        Expr::Literal(Literal::Boolean(b)) => Some(int_insn(*b as i64, dest)),
        Expr::Literal(Literal::Real(v)) => Some(real_insn(*v, dest)),
        Expr::Literal(Literal::Null) => {
            Some(insn("Null", 0, dest, 0).comment(format!("r[{dest}]=NULL")))
        }
        Expr::Literal(Literal::Str(t)) if !t.contains('\0') => Some(
            insn("String8", 0, dest, 0)
                .p4(t.clone())
                .comment(format!("r[{dest}]='{t}'")),
        ),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
        } => match &**expr {
            Expr::Literal(Literal::Integer(v)) => Some(int_insn(v.wrapping_neg(), dest)),
            Expr::Literal(Literal::Real(v)) => Some(real_insn(-v, dest)),
            _ => None,
        },
        _ => None,
    }
}

/// An integer literal's value (for a rowid key).
fn int_literal(e: &Expr) -> Option<i64> {
    match e {
        Expr::Literal(Literal::Integer(v)) => Some(*v),
        Expr::Unary {
            op: UnaryOp::Negate,
            expr,
        } => match &**expr {
            Expr::Literal(Literal::Integer(v)) => Some(v.wrapping_neg()),
            _ => None,
        },
        _ => None,
    }
}

/// `MakeRecord`'s affinity string: one letter per column (`A` BLOB … `E`
/// REAL), trailing BLOBs dropped (`sqlite3TableAffinity`).
fn affinity_string(meta: &TableMeta) -> Option<String> {
    let mut s: String = meta
        .columns
        .iter()
        .map(|c| match c.affinity {
            Affinity::Blob => 'A',
            Affinity::Text => 'B',
            Affinity::Numeric => 'C',
            Affinity::Integer => 'D',
            Affinity::Real => 'E',
        })
        .collect();
    while s.ends_with('A') {
        s.pop();
    }
    (!s.is_empty()).then_some(s)
}

/// SQLite's `MakeRecord` comment.
fn mkrec_comment(dest: i64, start: i64, n: i64) -> String {
    if n == 1 {
        format!("r[{dest}]=mkrec(r[{start}])")
    } else {
        format!("r[{dest}]=mkrec(r[{start}..{}])", start + n - 1)
    }
}

impl Connection {
    /// The `EXPLAIN` listing for `stmt` (see the module docs); `sql` is the
    /// text of the whole `EXPLAIN …` statement.
    pub(super) fn explain_program(&self, stmt: &Statement, sql: &str) -> Result<QueryResult> {
        let exact = match stmt {
            Statement::Begin(_) => Some(autocommit_program(0, 0)),
            Statement::Commit => Some(autocommit_program(1, 0)),
            Statement::Rollback => Some(autocommit_program(1, 1)),
            Statement::Select(sel) => self.compiled_select_listing(sel),
            Statement::Insert(ins) => self.insert_listing(ins),
            Statement::Delete(d) => self.delete_listing(d),
            Statement::Update(u) => self.update_listing(u),
            Statement::CreateTable(ct) => self.create_table_listing(ct, sql),
            _ => None,
        };
        let program = match exact {
            Some(p) => p,
            None => self.generic_program(stmt),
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

    /// The metadata of a plain `main` rowid table whose DML SQLite codes
    /// without constraint, trigger or foreign-key logic (see the module docs);
    /// `None` otherwise.
    fn plain_dml_table(
        &self,
        schema: &Option<String>,
        name: &str,
    ) -> Option<(Rc<TableMeta>, String)> {
        if schema
            .as_deref()
            .is_some_and(|s| !s.eq_ignore_ascii_case("main"))
            || self
                .temp_db
                .as_ref()
                .is_some_and(|t| t.schema.table(name).is_some())
            || self.foreign_keys
        {
            return None;
        }
        let obj = self
            .schema
            .objects()
            .iter()
            .find(|o| o.obj_type == ObjectType::Table && o.name.eq_ignore_ascii_case(name))?;
        let tname = obj.name.clone();
        let sql = obj.sql.as_deref()?;
        if sql
            .trim_start()
            .get(..14)
            .is_some_and(|p| p.eq_ignore_ascii_case("create virtual"))
        {
            return None;
        }
        let meta = self.table_meta(&tname, None).ok()?;
        let has_triggers =
            self.schema.objects().iter().any(|o| {
                o.obj_type == ObjectType::Trigger && o.tbl_name.eq_ignore_ascii_case(&tname)
            });
        let plain = !meta.without_rowid
            && !has_triggers
            && !meta.autoincrement
            && meta.strict_types.is_none()
            && meta.checks.is_empty()
            && meta
                .unique
                .iter()
                .all(|(cols, ..)| meta.ipk.is_some_and(|i| cols.as_slice() == [i]))
            && meta
                .not_null
                .iter()
                .enumerate()
                .all(|(i, n)| n.is_none() || meta.ipk == Some(i))
            && meta.generated.iter().all(Option::is_none)
            && meta.ipk_on_conflict == OnConflict::Abort;
        plain.then_some((meta, tname))
    }

    /// Whether `table` has any index.
    fn has_index(&self, table: &str) -> bool {
        self.schema.indexes_on(table).next().is_some()
    }

    fn open_write(meta: &TableMeta, name: &str, cursor: i64) -> Insn {
        let root = meta.root as i64;
        insn("OpenWrite", cursor, root, 0)
            .p4(meta.columns.len().to_string())
            .comment(format!("root={root} iDb=0; {name}"))
    }

    /// `rowid = N` / `N = rowid` (or the `INTEGER PRIMARY KEY` column) with an
    /// integer literal `N`.
    fn rowid_eq(meta: &TableMeta, e: &Expr) -> Option<i64> {
        let Expr::Binary {
            op: BinaryOp::Eq,
            left,
            right,
        } = e
        else {
            return None;
        };
        let is_key = |e: &Expr| match e {
            Expr::Column {
                table: None,
                column,
                ..
            } => {
                ["rowid", "oid", "_rowid_"]
                    .iter()
                    .any(|r| column.eq_ignore_ascii_case(r))
                    && !meta
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(column))
                    || meta
                        .ipk
                        .is_some_and(|i| meta.columns[i].name.eq_ignore_ascii_case(column))
            }
            _ => false,
        };
        if is_key(left) {
            int_literal(right)
        } else if is_key(right) {
            int_literal(left)
        } else {
            None
        }
    }

    /// Append the trailer — `Transaction`, the factored constants `init`, and
    /// `Goto 0 1` — and patch the `Init` jump.
    fn finish_with(&self, mut out: Vec<Insn>, init: Vec<Insn>, stmt_journal: bool) -> Vec<Insn> {
        let start = out.len() as i64;
        out[0].p2 = start;
        out[0].comment = Some(format!("Start at {start}"));
        out.push(
            insn("Transaction", 0, 1, self.schema_cookie())
                .p4("0")
                .p5(1)
                .comment(format!("usesStmtJournal={}", stmt_journal as i64)),
        );
        out.extend(init);
        out.push(insn("Goto", 0, 1, 0));
        out
    }

    /// `INSERT INTO t [(cols)] VALUES (literals)` (`sqlite3Insert`).
    fn insert_listing(&self, ins: &Insert) -> Option<Vec<Insn>> {
        if !ins.ctes.is_empty()
            || !ins.upsert.is_empty()
            || !ins.returning.is_empty()
            || ins.on_conflict_explicit
        {
            return None;
        }
        let InsertSource::Values(rows) = &ins.source else {
            return None;
        };
        let [row] = rows.as_slice() else {
            return None;
        };
        let (meta, tname) = self.plain_dml_table(&ins.schema, &ins.table)?;
        if self.has_index(&tname) || meta.defaults.iter().any(Option::is_some) {
            return None;
        }
        let n = meta.columns.len();
        // The VALUES item each table column receives.
        let mut source: Vec<Option<&Expr>> = alloc::vec![None; n];
        if ins.columns.is_empty() {
            if row.len() != n {
                return None;
            }
            for (i, e) in row.iter().enumerate() {
                source[i] = Some(e);
            }
        } else {
            if row.len() != ins.columns.len() {
                return None;
            }
            for (name, e) in ins.columns.iter().zip(row) {
                let i = meta
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(name))?;
                if source[i].replace(e).is_some() {
                    return None;
                }
            }
        }
        let n = n as i64;
        let rec = n + 2;
        let mut out = alloc::vec![insn("Init", 0, 0, 0), Self::open_write(&meta, &tname, 0)];
        let mut init = Vec::new();
        for (i, src) in source.iter().enumerate() {
            let reg = 2 + i as i64;
            if meta.ipk == Some(i) {
                out.push(insn("SoftNull", reg, 0, 0).comment(format!("r[{reg}]=NULL")));
            } else if let Some(e) = src {
                out.push(literal_insn(e, reg)?);
            } else {
                init.push(insn("Null", 0, reg, 0).comment(format!("r[{reg}]=NULL")));
            }
        }
        let explicit_key = meta.ipk.and_then(|i| source[i]);
        let p5 = if let Some(key) = explicit_key {
            int_literal(key)?;
            out.push(literal_insn(key, 1)?);
            let at = out.len() as i64;
            out.push(
                insn("NotNull", 1, at + 2, 0).comment(format!("if r[1]!=NULL goto {}", at + 2)),
            );
            out.push(insn("NewRowid", 0, 1, 0).comment("r[1]=rowid"));
            out.push(insn("MustBeInt", 1, 0, 0));
            out.push(insn("Noop", 0, 0, 0).comment("uniqueness check for ROWID"));
            let at = out.len() as i64;
            out.push(insn("NotExists", 0, at + 2, 1).comment("intkey=r[1]"));
            let ipk = meta.ipk.expect("explicit key implies an IPK");
            out.push(
                insn("Halt", 1555, 2, 0)
                    .p4(format!("{}.{}", tname, meta.columns[ipk].name))
                    .p5(2),
            );
            49
        } else {
            out.push(insn("NewRowid", 0, 1, 0).comment("r[1]=rowid"));
            57
        };
        let mut mk = insn("MakeRecord", 2, n, rec).comment(mkrec_comment(rec, 2, n));
        mk.p4 = affinity_string(&meta);
        out.push(mk);
        out.push(
            insn("Insert", 0, rec, 1)
                .p4(tname.clone())
                .p5(p5)
                .comment(format!("intkey=r[1] data=r[{rec}]")),
        );
        out.push(insn("Halt", 0, 0, 0));
        Some(self.finish_with(out, init, false))
    }

    /// `DELETE FROM t` (the truncate optimization) or `DELETE FROM t WHERE
    /// rowid = N` (`sqlite3DeleteFrom`).
    fn delete_listing(&self, d: &Delete) -> Option<Vec<Insn>> {
        if !d.ctes.is_empty()
            || !d.returning.is_empty()
            || d.limit.is_some()
            || !d.order_by.is_empty()
            || d.alias.is_some()
            || d.index_hint.is_some()
        {
            return None;
        }
        let (meta, tname) = self.plain_dml_table(&d.schema, &d.table)?;
        let mut out = alloc::vec![insn("Init", 0, 0, 0)];
        match &d.where_clause {
            None => {
                out.push(insn("Clear", meta.root as i64, 0, -1).p4(tname.clone()));
                let mut roots: Vec<i64> = self
                    .schema
                    .indexes_on(&tname)
                    .map(|o| o.rootpage as i64)
                    .collect();
                roots.reverse();
                for r in roots {
                    out.push(insn("Clear", r, 0, 0));
                }
            }
            Some(w) => {
                let key = Self::rowid_eq(&meta, w)?;
                if self.has_index(&tname) {
                    return None;
                }
                out.push(insn("Null", 0, 1, 0).comment("r[1]=NULL"));
                out.push(Self::open_write(&meta, &tname, 0));
                out.push(int_insn(key, 2));
                out.push(insn("SeekRowid", 0, 7, 2).comment("intkey=r[2]"));
                out.push(insn("Rowid", 0, 3, 0).comment(format!("r[3]={}.rowid", tname)));
                out.push(insn("Delete", 0, 1, 0).p4(tname.clone()));
            }
        }
        out.push(insn("Halt", 0, 0, 0));
        Some(self.finish_with(out, Vec::new(), false))
    }

    /// `UPDATE t SET c = <literal>, … WHERE rowid = N` (`sqlite3Update`, the
    /// one-pass rowid form).
    fn update_listing(&self, u: &Update) -> Option<Vec<Insn>> {
        if !u.ctes.is_empty()
            || !u.returning.is_empty()
            || u.limit.is_some()
            || !u.order_by.is_empty()
            || u.alias.is_some()
            || u.index_hint.is_some()
            || u.from.is_some()
            || !u.row_assignments.is_empty()
            || u.on_conflict_explicit
        {
            return None;
        }
        let (meta, tname) = self.plain_dml_table(&u.schema, &u.table)?;
        if self.has_index(&tname) || meta.defaults.iter().any(Option::is_some) {
            return None;
        }
        let key = Self::rowid_eq(&meta, u.where_clause.as_ref()?)?;
        let n = meta.columns.len();
        let mut set: Vec<Option<&Expr>> = alloc::vec![None; n];
        for (name, e) in &u.assignments {
            let i = meta
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(name))?;
            if meta.ipk == Some(i) || set[i].replace(e).is_some() {
                return None;
            }
        }
        let n = n as i64;
        let key_reg = n + 3;
        let mut body = Vec::new();
        for (i, e) in set.iter().enumerate() {
            let reg = 3 + i as i64;
            if meta.ipk == Some(i) {
                body.push(insn("Null", 0, reg, 0).comment(format!("r[{reg}]=NULL")));
            } else if let Some(e) = e {
                body.push(literal_insn(e, reg)?);
            } else {
                body.push(
                    insn("Column", 0, i as i64, reg)
                        .comment(format!("r[{reg}]= cursor 0 column {i}")),
                );
                if meta.columns[i].affinity == Affinity::Real {
                    body.push(insn("RealAffinity", reg, 0, 0));
                }
            }
        }
        let halt = 8 + body.len() as i64 + 3;
        let mut out = alloc::vec![
            insn("Init", 0, 0, 0),
            insn("Null", 0, 1, 2).comment("r[1..2]=NULL"),
            insn("Noop", 1, 0, 1),
            Self::open_write(&meta, &tname, 0),
            int_insn(key, key_reg),
            insn("SeekRowid", 0, 7, key_reg).comment(format!("intkey=r[{key_reg}]")),
            insn("Rowid", 0, 2, 0).comment("r[2]= rowid of 0"),
            insn("IsNull", 2, halt, 0).comment(format!("if r[2]==NULL goto {halt}")),
        ];
        out.extend(body);
        let mut mk = insn("MakeRecord", 3, n, 1).comment(mkrec_comment(1, 3, n));
        mk.p4 = affinity_string(&meta);
        out.push(mk);
        out.push(insn("Delete", 0, 68, 2).p4(tname.clone()));
        out.push(
            insn("Insert", 0, 1, 2)
                .p4(tname.clone())
                .p5(5)
                .comment("intkey=r[2] data=r[1]"),
        );
        out.push(insn("Halt", 0, 0, 0));
        Some(self.finish_with(out, Vec::new(), false))
    }

    /// `CREATE TABLE` whose constraints create no automatic index
    /// (`sqlite3StartTable` + `sqlite3EndTable`).
    fn create_table_listing(&self, ct: &CreateTable, sql: &str) -> Option<Vec<Insn>> {
        if ct
            .schema
            .as_deref()
            .is_some_and(|s| !s.eq_ignore_ascii_case("main"))
            || ct.without_rowid
            || ct.as_select.is_some()
            || ct.bad_table_option.is_some()
            || self
                .schema
                .objects()
                .iter()
                .any(|o| o.name.eq_ignore_ascii_case(&ct.name))
        {
            return None;
        }
        let is_integer = |c: &crate::sql::ast::ColumnDef| {
            c.type_name
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("integer"))
        };
        let mut pks = 0;
        for c in &ct.columns {
            for k in &c.constraints {
                match k {
                    ColumnConstraint::Unique(_) => return None,
                    ColumnConstraint::PrimaryKey {
                        descending,
                        autoincrement,
                        ..
                    } => {
                        if !is_integer(c) || *descending || *autoincrement {
                            return None;
                        }
                        pks += 1;
                    }
                    _ => {}
                }
            }
        }
        for k in &ct.constraints {
            match k {
                TableConstraint::Unique(..) => return None,
                TableConstraint::PrimaryKey(cols, _) => {
                    let [(name, false)] = cols.as_slice() else {
                        return None;
                    };
                    if !ct
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(name) && is_integer(c))
                    {
                        return None;
                    }
                    pks += 1;
                }
                _ => {}
            }
        }
        if pks > 1 {
            return None;
        }
        // The stored text: the statement after `EXPLAIN`, normalized like the
        // executed `CREATE TABLE` (`CREATE TABLE <name>…`).
        let toks = crate::sql::token::tokenize(sql).ok()?;
        let inner = sql[toks.get(1)?.start..].trim_end();
        let text = super::canonical_schema_sql("CREATE TABLE ", inner);
        let cookie = self.schema_cookie();
        let enc = match self.backend.source().header().text_encoding {
            crate::format::TextEncoding::Utf8 => 1,
            crate::format::TextEncoding::Utf16Le => 2,
            crate::format::TextEncoding::Utf16Be => 3,
        };
        let name = ct.name.clone();
        // The placeholder record's 6 bytes; SQLite displays them as text,
        // which stops at the first NUL.
        let blob = String::from("\u{6}");
        let out = alloc::vec![
            insn("Init", 0, 0, 0),
            insn("ReadCookie", 0, 3, 2),
            insn("If", 3, 5, 0),
            insn("SetCookie", 0, 2, 4),
            insn("SetCookie", 0, 5, enc),
            insn("CreateBtree", 0, 2, 1).comment("r[2]=root iDb=0 flags=1"),
            insn("OpenWrite", 0, 1, 0).p4("5").comment("root=1 iDb=0"),
            insn("NewRowid", 0, 1, 0).comment("r[1]=rowid"),
            insn("Blob", 6, 3, 0)
                .p4(blob.clone())
                .comment(format!("r[3]={blob} (len=6)")),
            insn("Insert", 0, 3, 1)
                .p5(8)
                .comment("intkey=r[1] data=r[3]"),
            insn("Close", 0, 0, 0),
            insn("Close", 0, 0, 0),
            insn("Null", 0, 4, 5).comment("r[4..5]=NULL"),
            insn("Noop", 2, 0, 4),
            insn("OpenWrite", 1, 1, 0)
                .p4("5")
                .comment("root=1 iDb=0; sqlite_master"),
            insn("SeekRowid", 1, 17, 1).comment("intkey=r[1]"),
            insn("Rowid", 1, 5, 0).comment("r[5]= rowid of 1"),
            insn("IsNull", 5, 26, 0).comment("if r[5]==NULL goto 26"),
            insn("String8", 0, 6, 0).p4("table").comment("r[6]='table'"),
            insn("String8", 0, 7, 0)
                .p4(name.clone())
                .comment(format!("r[7]='{name}'")),
            insn("String8", 0, 8, 0)
                .p4(name.clone())
                .comment(format!("r[8]='{name}'")),
            insn("Copy", 2, 9, 0).comment("r[9]=r[2]"),
            insn("String8", 0, 10, 0)
                .p4(text.clone())
                .comment(format!("r[10]='{text}'")),
            insn("MakeRecord", 6, 5, 4)
                .p4("BBBDB")
                .comment("r[4]=mkrec(r[6..10])"),
            insn("Delete", 1, 68, 5),
            insn("Insert", 1, 4, 5).comment("intkey=r[5] data=r[4]"),
            insn("SetCookie", 0, 1, cookie + 1),
            insn("ParseSchema", 0, 0, 0).p4(format!(
                "tbl_name='{}' AND type!='trigger'",
                name.replace('\'', "''")
            )),
            insn("Halt", 0, 0, 0),
        ];
        Some(self.finish_with(out, Vec::new(), true))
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
        // SQLite codes a negated integer literal as one `Integer -N`; graphite
        // loads `N` and negates it. Fold the pair when no jump could target
        // the removed instruction (a straight-line program).
        let straight = !rows.iter().any(|(_, _, d)| d.contains("target"));
        let mut skip = false;
        for (i, (_, op, detail)) in rows.iter().enumerate() {
            if core::mem::take(&mut skip) {
                continue;
            }
            if straight
                && op == "Integer"
                && let Some((_, "Negate", next)) =
                    rows.get(i + 1).map(|(a, o, d)| (a, o.as_str(), d))
            {
                let f = debug_fields(detail);
                let g = debug_fields(next);
                let field = |v: &[(String, String)], k: &str| {
                    v.iter()
                        .find(|(n, _)| n == k)
                        .and_then(|(_, x)| x.parse::<i64>().ok())
                };
                if let (Some(v), Some(d), Some(r), Some(e)) = (
                    field(&f, "value"),
                    field(&f, "dest"),
                    field(&g, "reg"),
                    field(&g, "dest"),
                ) && d == r
                {
                    out.push(int_insn(v.wrapping_neg(), e + 1));
                    skip = true;
                    continue;
                }
            }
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
