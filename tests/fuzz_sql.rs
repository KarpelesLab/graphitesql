//! Corruption-robustness ("fuzz-style") tests for the SQL front end (roadmap §6).
//!
//! Feed a large, systematically-generated set of malformed / truncated / edge
//! SQL strings to the parser (via `Connection::query`) and assert each returns
//! `Err` and, crucially, **never panics or overflows the stack**. The deep-
//! nesting cases specifically guard the recursive-descent parser's depth limit:
//! before that limit existed, thousands of `(` or `CASE WHEN` aborted the
//! process with a stack overflow.

#![cfg(feature = "std")]

use graphitesql::Connection;
use std::panic::{AssertUnwindSafe, catch_unwind};

/// Run `sql` and assert it does not panic. Returns whether it parsed/ran `Ok`.
fn run_no_panic(c: &Connection, sql: &str, tag: &str) -> bool {
    let r = catch_unwind(AssertUnwindSafe(|| c.query(sql).is_ok()));
    match r {
        Ok(ok) => ok,
        Err(_) => panic!("parser PANICKED on malformed SQL (tag={tag}, sql={sql:?})"),
    }
}

/// Assert `sql` is rejected with an `Err` and never panics.
fn must_err(c: &Connection, sql: &str, tag: &str) {
    assert!(
        !run_no_panic(c, sql, tag),
        "expected an error for {tag}: {sql:?}"
    );
}

#[test]
fn malformed_sql_strings_error_not_panic() {
    let c = Connection::open_memory().unwrap();
    c.query("CREATE TABLE t(a, b, c)").ok();

    // Clearly malformed: unterminated literals/comments, unbalanced parens,
    // dangling operators, truncated clauses. Each MUST be rejected.
    let bad = [
        "SELECT",
        "SELECT * FROM",
        "FROM t",
        "WHERE",
        "(",
        ")",
        "()",
        "SELECT (",
        "SELECT )",
        "SELECT 'unterminated",
        "SELECT \"unterminated",
        "SELECT [unterminated",
        "SELECT x'deadbeef",
        "SELECT x'gg'",
        "SELECT x'",
        "/* unterminated comment",
        "SELECT 1.2.3",
        "SELECT 1e",
        "SELECT .e",
        "SELECT 1 +",
        "SELECT + ",
        "SELECT * FROM t WHERE",
        "SELECT * FROM t GROUP BY",
        "SELECT * FROM t ORDER BY",
        "SELECT * FROM t LIMIT",
        "INSERT INTO",
        "INSERT INTO t VALUES",
        "INSERT INTO t VALUES (",
        "UPDATE",
        "DELETE FROM",
        "CREATE TABLE",
        "CREATE TABLE t(",
        "CREATE INDEX",
        "SELECT CAST",
        "SELECT CAST(1 AS",
        "SELECT \\",
        "SELECT 'a''b",
        "WITH",
        "WITH x AS",
        "SELECT * FROM (SELECT",
        "SELECT COUNT(",
        "SELECT 1 BETWEEN",
        "SELECT 1 IN",
        "SELECT 1 IN (",
        "SELECT CASE",
        "SELECT CASE WHEN",
        "SELECT 1 COLLATE",
        "PRAGMA",
        "EXPLAIN",
        "EXPLAIN QUERY PLAN",
        "SAVEPOINT",
        "ATTACH",
        "DETACH",
    ];
    for (i, s) in bad.iter().enumerate() {
        must_err(&c, s, &format!("bad-{i}"));
    }

    // Edge cases that may legitimately parse or error depending on context; we
    // only require they not panic (some are valid, e.g. `SELECT *`).
    let edge = [
        "",
        " ",
        ";",
        ";;;",
        "SELECT ",
        "SELECT *",
        "SELECT `unterminated",
        "SELECT 0x",
        "SELECT 0xZZ",
        "SELECT 1e999999999",
        "SELECT 99999999999999999999999999999999999999",
        "SELECT -99999999999999999999999999999999999999",
        "SELECT $",
        "SELECT :",
        "SELECT @",
        "SELECT #",
        "SELECT \0",
        "\u{0}\u{1}\u{2}",
        "VALUES",
        "BEGIN BEGIN",
        // an unterminated block comment is whitespace (tokenize.c CC_SLASH),
        // so this is a complete `SELECT 1` — valid, like sqlite
        "SELECT 1 /* nested",
    ];
    for (i, s) in edge.iter().enumerate() {
        run_no_panic(&c, s, &format!("edge-{i}"));
    }
}

#[test]
fn deeply_nested_input_is_rejected_not_overflowed() {
    let c = Connection::open_memory().unwrap();
    // Nesting up to and far beyond SQLite's limits (expression height 1000,
    // parser stack 2500). Within the limits a statement may succeed (as in
    // SQLite) or fail cleanly once the native-stack budget is spent; beyond
    // them it MUST be rejected — and never overflow the (2 MiB, default)
    // test-thread stack.
    for depth in [50usize, 200, 1000, 5000, 20000] {
        let check = |sql: &str, what: &str| {
            if depth >= 5000 {
                must_err(&c, sql, &format!("{what}-{depth}"));
            } else {
                let _ = c.query(sql);
            }
        };
        check(
            &format!("SELECT {}1{}", "(".repeat(depth), ")".repeat(depth)),
            "paren",
        );
        check(&format!("SELECT {}1", "NOT ".repeat(depth)), "not");
        check(&format!("SELECT {}1", "-".repeat(depth)), "neg");
        check(&format!("SELECT {}1", "1+".repeat(depth)), "plus");
        check(
            &format!("SELECT {}1{}", "abs(".repeat(depth), ")".repeat(depth)),
            "func",
        );
        check(
            &format!("SELECT {}1 END", "CASE WHEN 1 THEN ".repeat(depth)),
            "case",
        );
        // Deeply nested sub-selects (the heaviest path for the later phases).
        let mut sub = String::from("SELECT 1");
        for _ in 0..depth {
            sub = format!("SELECT * FROM ({sub})");
        }
        check(&sub, "subq");
        check(
            &format!("SELECT {}1{}", "(SELECT ".repeat(depth), ")".repeat(depth)),
            "scalar",
        );
    }
}

#[test]
fn truncations_and_byte_soup_never_panic() {
    let c = Connection::open_memory().unwrap();
    c.query("CREATE TABLE t(a, b, c)").ok();

    // Truncate a long valid statement at every byte boundary.
    let long = "SELECT a, b, c, COUNT(*), SUM(a+b*c) FROM t \
        WHERE a > 1 AND b IN (1,2,3) GROUP BY a HAVING COUNT(*) > 0 \
        ORDER BY a DESC LIMIT 10 OFFSET 5";
    for i in 0..long.len() {
        run_no_panic(&c, &long[..i], &format!("trunc-{i}"));
    }

    // Deterministic ASCII soup (printable range plus SQL punctuation).
    let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
    for trial in 0..3000 {
        let len = (state as usize % 80) + 1;
        let mut s = String::new();
        for _ in 0..len {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            let ch = (b' ' as u64 + (state >> 40) % 95) as u8 as char;
            s.push(ch);
        }
        run_no_panic(&c, &s, &format!("rand-{trial}"));
    }

    // Multibyte/UTF-8 input truncated at every char boundary.
    let uni = "SELECT 'café résumé 日本語 emoji 😀 more'";
    for i in 0..uni.len() {
        if uni.is_char_boundary(i) {
            run_no_panic(&c, &uni[..i], &format!("uni-{i}"));
        }
    }
}

// ---------------------------------------------------------------------------
// Differential random-SQL fuzzer (graphitesql CLI vs the `sqlite3` oracle).
//
// Each iteration generates a self-contained script from a seed — a random
// schema (rowid / WITHOUT ROWID tables, plain / partial / expression indexes),
// random rows, then a mix of SELECTs (joins, sub-queries, aggregates, windows,
// compounds, CTEs) and DML — and runs it through both shells. stdout and stderr
// must match byte for byte; a panic, a crash, a hang or a diverging
// `PRAGMA integrity_check` is a finding. A finding is minimized (statement-level
// delta debugging) before it is reported.
//
// Knobs (all optional):
// - `GSQL_FUZZ_SEED`    — first seed (default 1)
// - `GSQL_FUZZ_ITERS`   — number of seeds to run (default 24)
// - `GSQL_FUZZ_THREADS` — worker threads (default 4)
// - `GSQL_FUZZ_OUT`     — directory to write minimized findings to; when set,
//                         findings are recorded instead of failing the test
// - `GSQL_FUZZ_BIN`     — the graphitesql shell to test (default: this
//                         build's), e.g. a copy that a rebuild cannot replace
// ---------------------------------------------------------------------------

use std::io::{Read as _, Write as _};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// xorshift64* — deterministic, dependency-free.
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1)
    }
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn chance(&mut self, pct: u64) -> bool {
        self.next() % 100 < pct
    }
    fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }
}

#[derive(Clone)]
struct Table {
    name: String,
    cols: Vec<String>,
    /// The first column is an INTEGER PRIMARY KEY.
    ipk: bool,
}

struct Gen {
    rng: Rng,
    tables: Vec<Table>,
}

const LITERALS: &[&str] = &[
    "NULL",
    "0",
    "1",
    "2",
    "3",
    "-1",
    "7",
    "10",
    "100",
    "-0.0",
    "0.5",
    "1.5",
    "2.0",
    "-2.5",
    "1e3",
    "9223372036854775807",
    "-9223372036854775808",
    "4294967296",
    "''",
    "'a'",
    "'b'",
    "'A'",
    "'abc'",
    "'ab%'",
    "' 1'",
    "'10'",
    "'1.5'",
    "'x y'",
    "x''",
    "x'00'",
    "x'4142'",
    "x'ff'",
];

const TYPES: &[&str] = &[
    "INTEGER",
    "INT",
    "TEXT",
    "REAL",
    "BLOB",
    "NUMERIC",
    "",
    "VARCHAR(5)",
];

impl Gen {
    fn lit(&mut self) -> String {
        if self.rng.chance(20) {
            return (self.rng.below(21) as i64 - 5).to_string();
        }
        self.rng.pick(LITERALS).to_string()
    }

    /// A literal for column `i` of `t`. The largest rowid is never stored:
    /// once it is, SQLite picks new rowids at random.
    fn col_lit(&mut self, t: &Table, i: usize) -> String {
        let v = self.lit();
        if i == 0 && t.ipk && v == "9223372036854775807" {
            "7".into()
        } else {
            v
        }
    }

    /// A column reference visible in `scope` (table aliases).
    fn colref(&mut self, scope: &[(String, usize)]) -> String {
        if scope.is_empty() {
            return self.lit();
        }
        let (alias, ti) = scope[self.rng.below(scope.len())].clone();
        let t = &self.tables[ti];
        let c = t.cols[self.rng.below(t.cols.len())].clone();
        if scope.len() > 1 || self.rng.chance(30) {
            format!("{alias}.{c}")
        } else {
            c
        }
    }

    fn expr(&mut self, scope: &[(String, usize)], depth: u32) -> String {
        if depth == 0 || self.rng.chance(25) {
            return if self.rng.chance(65) {
                self.colref(scope)
            } else {
                self.lit()
            };
        }
        let d = depth - 1;
        match self.rng.below(22) {
            0..=4 => {
                let op = *self.rng.pick(&[
                    "+", "-", "*", "/", "%", "||", "=", "<>", "<", "<=", ">", ">=", "==", "!=",
                    "AND", "OR", "IS", "IS NOT", "&", "|", "<<", ">>",
                ]);
                format!("({} {op} {})", self.expr(scope, d), self.expr(scope, d))
            }
            5 => format!(
                "({} {}BETWEEN {} AND {})",
                self.expr(scope, d),
                if self.rng.chance(30) { "NOT " } else { "" },
                self.expr(scope, d),
                self.expr(scope, d)
            ),
            6 => {
                let n = 1 + self.rng.below(4);
                let items: Vec<String> = (0..n).map(|_| self.expr(scope, 0)).collect();
                format!(
                    "({} {}IN ({}))",
                    self.expr(scope, d),
                    if self.rng.chance(30) { "NOT " } else { "" },
                    items.join(", ")
                )
            }
            7 => {
                let sub = self.select(d.min(1), scope, true);
                format!(
                    "({} {}IN ({sub}))",
                    self.expr(scope, d),
                    if self.rng.chance(30) { "NOT " } else { "" }
                )
            }
            8 => {
                let sub = self.select(d.min(1), scope, false);
                format!(
                    "({}EXISTS ({sub}))",
                    if self.rng.chance(30) { "NOT " } else { "" }
                )
            }
            9 => {
                let sub = self.select(d.min(1), scope, true);
                format!("({sub})")
            }
            10 => {
                let n = 1 + self.rng.below(3);
                let mut s = String::from("CASE");
                if self.rng.chance(40) {
                    s += &format!(" {}", self.expr(scope, d));
                }
                for _ in 0..n {
                    s += &format!(" WHEN {} THEN {}", self.expr(scope, d), self.expr(scope, d));
                }
                if self.rng.chance(60) {
                    s += &format!(" ELSE {}", self.expr(scope, d));
                }
                s + " END"
            }
            11 => format!(
                "CAST({} AS {})",
                self.expr(scope, d),
                self.rng
                    .pick(&["INTEGER", "TEXT", "REAL", "BLOB", "NUMERIC"])
            ),
            12 => format!(
                "({} {}LIKE {})",
                self.expr(scope, d),
                if self.rng.chance(30) { "NOT " } else { "" },
                self.rng
                    .pick(&["'a%'", "'%b%'", "'_'", "'A'", "'1%'", "'%'"])
            ),
            13 => format!(
                "({} GLOB {})",
                self.expr(scope, d),
                self.rng.pick(&["'a*'", "'*b*'", "'?'", "'[a-c]*'"])
            ),
            14 => format!(
                "({} IS {}NULL)",
                self.expr(scope, d),
                if self.rng.chance(50) { "NOT " } else { "" }
            ),
            15 => format!(
                "{}({})",
                self.rng.pick(&["-", "+", "NOT ", "~"]),
                self.expr(scope, d)
            ),
            16 => format!(
                "({} COLLATE {})",
                self.expr(scope, d),
                self.rng.pick(&["NOCASE", "BINARY", "RTRIM"])
            ),
            _ => {
                let f1 = [
                    "abs",
                    "length",
                    "lower",
                    "upper",
                    "typeof",
                    "hex",
                    "quote",
                    "trim",
                    "unicode",
                    "zeroblob",
                    "round",
                    "sign",
                    "octet_length",
                    "likely",
                ];
                let f2 = [
                    "coalesce", "ifnull", "nullif", "instr", "max", "min", "substr", "round",
                    "ltrim", "printf",
                ];
                let f3 = ["substr", "replace", "iif", "coalesce"];
                match self.rng.below(3) {
                    0 => format!("{}({})", self.rng.pick(&f1), self.expr(scope, d)),
                    1 => {
                        let f = *self.rng.pick(&f2);
                        let a = if f == "printf" {
                            self.rng
                                .pick(&["'%d'", "'%s'", "'%.2f'", "'%x'"])
                                .to_string()
                        } else {
                            self.expr(scope, d)
                        };
                        format!("{f}({a}, {})", self.expr(scope, d))
                    }
                    _ => format!(
                        "{}({}, {}, {})",
                        self.rng.pick(&f3),
                        self.expr(scope, d),
                        self.expr(scope, d),
                        self.expr(scope, d)
                    ),
                }
            }
        }
    }

    fn agg(&mut self, scope: &[(String, usize)]) -> String {
        let e = self.expr(scope, 1);
        match self.rng.below(9) {
            0 => "count(*)".into(),
            1 => format!(
                "count({}{e})",
                if self.rng.chance(20) { "DISTINCT " } else { "" }
            ),
            2 => format!("sum({e})"),
            3 => format!("total({e})"),
            4 => format!("avg({e})"),
            5 => format!("min({e})"),
            6 => format!("max({e})"),
            7 => format!("group_concat({e}, ',')"),
            _ => format!("count({e})"),
        }
    }

    fn window(&mut self, scope: &[(String, usize)]) -> String {
        let f = match self.rng.below(7) {
            0 => "row_number()".to_string(),
            1 => "rank()".to_string(),
            2 => "dense_rank()".to_string(),
            3 => format!("sum({})", self.colref(scope)),
            4 => format!("count({})", self.colref(scope)),
            5 => format!("lag({})", self.colref(scope)),
            _ => format!("max({})", self.colref(scope)),
        };
        let mut over = String::new();
        if self.rng.chance(50) {
            over += &format!("PARTITION BY {} ", self.colref(scope));
        }
        // A total order over the window keeps the result deterministic.
        let keys: Vec<String> = scope
            .iter()
            .flat_map(|(a, ti)| {
                let t = &self.tables[*ti];
                t.cols
                    .iter()
                    .map(move |c| format!("{a}.{c}"))
                    .collect::<Vec<_>>()
            })
            .collect();
        over += &format!("ORDER BY {}", keys.join(", "));
        format!("{f} OVER ({over})")
    }

    /// A SELECT. `one_col` forces a single result column (for IN / scalar
    /// sub-queries). `outer` is visible for correlation.
    fn select(&mut self, depth: u32, outer: &[(String, usize)], one_col: bool) -> String {
        let nfrom = 1 + self.rng.below(if depth > 0 { 3 } else { 2 });
        let mut scope: Vec<(String, usize)> = Vec::new();
        let mut from = String::new();
        let base = outer.len();
        for i in 0..nfrom {
            let ti = self.rng.below(self.tables.len());
            let alias = format!("a{}", base + i);
            if i == 0 {
                from += &format!("{} AS {alias}", self.tables[ti].name);
            } else {
                let kind = *self.rng.pick(&[",", " JOIN", " LEFT JOIN", " CROSS JOIN"]);
                from += &format!("{kind} {} AS {alias}", self.tables[ti].name);
                scope.push((alias.clone(), ti));
                if kind != "," && kind != " CROSS JOIN" {
                    let on = self.expr(&scope, 1);
                    from += &format!(" ON {on}");
                }
                continue;
            }
            scope.push((alias, ti));
        }
        let mut full = outer.to_vec();
        full.extend(scope.iter().cloned());
        let grouped = !one_col && self.rng.chance(25);
        let mut cols = Vec::new();
        let ncols = if one_col { 1 } else { 1 + self.rng.below(3) };
        let mut group_keys = Vec::new();
        if grouped {
            for _ in 0..1 + self.rng.below(2) {
                group_keys.push(self.colref(&scope));
            }
            cols.extend(group_keys.iter().cloned());
            for _ in 0..ncols {
                let a = self.agg(&full);
                cols.push(a);
            }
        } else {
            for _ in 0..ncols {
                if !one_col && self.rng.chance(10) {
                    let w = self.window(&scope);
                    cols.push(w);
                } else if one_col && self.rng.chance(20) {
                    let a = self.agg(&full);
                    cols.push(a);
                } else {
                    let e = self.expr(&full, 2);
                    cols.push(e);
                }
            }
        }
        let mut s = format!(
            "SELECT {}{} FROM {from}",
            if self.rng.chance(15) { "DISTINCT " } else { "" },
            cols.join(", ")
        );
        if self.rng.chance(70) {
            let w = self.expr(&full, 3);
            s += &format!(" WHERE {w}");
        }
        if grouped {
            s += &format!(" GROUP BY {}", group_keys.join(", "));
            if self.rng.chance(30) {
                let h = self.agg(&full);
                s += &format!(" HAVING {h} > {}", self.lit());
            }
        }
        if !one_col && depth > 0 && self.rng.chance(15) {
            // A compound with a same-arity arm.
            let n = cols.len();
            let mut arm = Vec::new();
            for _ in 0..n {
                arm.push(self.lit());
            }
            let op = *self
                .rng
                .pick(&["UNION", "UNION ALL", "INTERSECT", "EXCEPT"]);
            s += &format!(" {op} SELECT {}", arm.join(", "));
            // Compound ORDER BY must use result-column numbers.
            let ks: Vec<String> = (1..=n).map(|i| i.to_string()).collect();
            s += &format!(" ORDER BY {}", ks.join(", "));
        } else if !one_col {
            // ORDER BY every result column, so the output is deterministic
            // unless the plans genuinely disagree.
            let ks: Vec<String> = (1..=cols.len())
                .map(|i| format!("{i}{}", if self.rng.chance(30) { " DESC" } else { "" }))
                .collect();
            s += &format!(" ORDER BY {}", ks.join(", "));
        }
        if self.rng.chance(20) {
            s += &format!(" LIMIT {}", self.rng.below(6));
            if self.rng.chance(40) {
                s += &format!(" OFFSET {}", self.rng.below(4));
            }
        }
        s
    }

    fn schema(&mut self) -> Vec<String> {
        let mut out = Vec::new();
        let nt = 1 + self.rng.below(3);
        for ti in 0..nt {
            let name = format!("t{ti}");
            let nc = 2 + self.rng.below(3);
            let cols: Vec<String> = (0..nc).map(|i| format!("c{i}")).collect();
            let mut defs = Vec::new();
            let without_rowid = self.rng.chance(20);
            let ipk = !without_rowid && self.rng.chance(40);
            for (i, c) in cols.iter().enumerate() {
                let mut d = format!("{c} {}", self.rng.pick(TYPES));
                if i == 0 && ipk {
                    d = format!("{c} INTEGER PRIMARY KEY");
                } else if self.rng.chance(10) {
                    d += " UNIQUE";
                } else if self.rng.chance(10) {
                    d += &format!(" DEFAULT {}", self.lit());
                } else if self.rng.chance(8) {
                    d += " COLLATE NOCASE";
                }
                defs.push(d);
            }
            if without_rowid {
                defs.push("PRIMARY KEY(c0)".into());
            }
            out.push(format!(
                "CREATE TABLE {name}({}){};",
                defs.join(", "),
                if without_rowid { " WITHOUT ROWID" } else { "" }
            ));
            self.tables.push(Table { name, cols, ipk });
        }
        for ti in 0..nt {
            for k in 0..self.rng.below(3) {
                let t = self.tables[ti].clone();
                let n = 1 + self.rng.below(2);
                let mut keys = Vec::new();
                for _ in 0..n {
                    let c = self.rng.pick(&t.cols).clone();
                    let key = if self.rng.chance(15) {
                        format!("({c} + 1)")
                    } else {
                        c
                    };
                    keys.push(format!(
                        "{key}{}",
                        if self.rng.chance(25) { " DESC" } else { "" }
                    ));
                }
                let mut s = format!(
                    "CREATE {}INDEX i{ti}_{k} ON {}({})",
                    if self.rng.chance(10) { "UNIQUE " } else { "" },
                    t.name,
                    keys.join(", ")
                );
                if self.rng.chance(15) {
                    let scope = vec![(t.name.clone(), ti)];
                    let w = format!("{} IS NOT NULL", self.colref(&scope));
                    s += &format!(" WHERE {w}");
                }
                out.push(s + ";");
            }
        }
        for ti in 0..nt {
            let t = self.tables[ti].clone();
            for _ in 0..self.rng.below(14) {
                let vals: Vec<String> = (0..t.cols.len()).map(|i| self.col_lit(&t, i)).collect();
                out.push(format!(
                    "INSERT {}INTO {} VALUES ({});",
                    if self.rng.chance(30) {
                        "OR IGNORE "
                    } else {
                        ""
                    },
                    t.name,
                    vals.join(", ")
                ));
            }
        }
        out
    }

    fn statement(&mut self) -> String {
        let ti = self.rng.below(self.tables.len());
        let t = self.tables[ti].clone();
        let scope = vec![(t.name.clone(), ti)];
        match self.rng.below(20) {
            0 => {
                let c = self.rng.pick(&t.cols).clone();
                let e = self.expr(&scope, 2);
                let w = self.expr(&scope, 2);
                format!(
                    "UPDATE {}{} SET {c} = {e} WHERE {w};",
                    if self.rng.chance(30) {
                        "OR IGNORE "
                    } else {
                        ""
                    },
                    t.name
                )
            }
            1 => {
                let w = self.expr(&scope, 2);
                format!("DELETE FROM {} WHERE {w};", t.name)
            }
            2 => {
                let vals: Vec<String> = (0..t.cols.len()).map(|i| self.col_lit(&t, i)).collect();
                format!(
                    "INSERT OR {} INTO {} VALUES ({});",
                    self.rng.pick(&["REPLACE", "IGNORE", "ABORT"]),
                    t.name,
                    vals.join(", ")
                )
            }
            3 => {
                let n = t.cols.len();
                let mut sel = self.select(0, &[], false);
                // Make the arity match: wrap and pad/trim via a sub-select.
                let pads: Vec<String> = (0..n).map(|i| self.col_lit(&t, i)).collect();
                sel = format!("SELECT {} FROM ({sel}) LIMIT 3", pads.join(", "));
                format!("INSERT OR IGNORE INTO {} {sel};", t.name)
            }
            4 => {
                let c = self.rng.pick(&t.cols).clone();
                format!(
                    "CREATE INDEX IF NOT EXISTS ix{}_{c} ON {}({c});",
                    t.name, t.name
                )
            }
            5 => (*self.rng.pick(&[
                "ANALYZE;",
                "VACUUM;",
                "PRAGMA integrity_check;",
                "BEGIN; SAVEPOINT s1;",
                "ROLLBACK TO s1; COMMIT;",
            ]))
            .to_string(),
            6 => {
                let sel = self.select(1, &[], false);
                format!("WITH w AS ({sel}) SELECT count(*) FROM w;")
            }
            _ => {
                let sel = self.select(2, &[], false);
                format!("{sel};")
            }
        }
    }
}

fn gen_script(seed: u64) -> Vec<String> {
    let mut g = Gen {
        rng: Rng::new(seed),
        tables: Vec::new(),
    };
    let mut out = g.schema();
    let n = 10 + g.rng.below(30);
    for _ in 0..n {
        out.push(g.statement());
    }
    out.push("PRAGMA integrity_check;".into());
    out
}

/// Run `bin` on `script` with an in-memory database; returns
/// (stdout, stderr, exit status code or None if killed by a signal / timeout).
fn run_shell(bin: &str, script: &str, timeout: Duration) -> (String, String, Option<i32>, bool) {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn shell");
    let mut stdin = child.stdin.take().unwrap();
    let input = script.to_string();
    let w = std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let ro = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = so.read_to_end(&mut v);
        v
    });
    let re = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = se.read_to_end(&mut v);
        v
    });
    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            timed_out = true;
            break child.wait().unwrap();
        }
        std::thread::sleep(Duration::from_millis(2));
    };
    let _ = w.join();
    let o = ro.join().unwrap();
    let e = re.join().unwrap();
    (
        String::from_utf8_lossy(&o).into_owned(),
        String::from_utf8_lossy(&e).into_owned(),
        status.code(),
        timed_out,
    )
}

/// Known, accepted divergences in error text, normalized away so they do not
/// drown the campaign:
/// - "misuse of aggregate: f()" for an aggregate that the name resolver moved
///   to an outer query: SQLite keeps coding after the error and reports the
///   *last* such aggregate (`sqlite3ErrorMsg` overwrites), graphitesql stops
///   at the first. The name and the caret context lines are dropped.
fn normalize_stderr(s: &str) -> String {
    let mut out = String::new();
    let mut skip = 0;
    for line in s.lines() {
        if skip > 0 && line.starts_with(' ') {
            skip -= 1;
            continue;
        }
        skip = 0;
        if let Some(i) = line.find("misuse of aggregate: ") {
            out.push_str(&line[..i]);
            out.push_str("misuse of aggregate: ?()\n");
            skip = 2;
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

/// Classify one run of `stmts`; `None` means both shells agree.
fn divergence(stmts: &[String]) -> Option<String> {
    let script = stmts.join("\n") + "\n";
    let t0 = Instant::now();
    let (so, se, sc, st) = run_shell("sqlite3", &script, Duration::from_secs(5));
    let oracle_time = t0.elapsed();
    if st || oracle_time > Duration::from_secs(2) {
        // Too heavy for the oracle itself (a deep correlated nest): not a
        // useful case, and timing it against graphitesql would only measure
        // the constant factor.
        return None;
    }
    let bin = std::env::var("GSQL_FUZZ_BIN")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_graphitesql").to_string());
    // A hang is graphitesql taking far longer than the oracle did.
    let (go, ge, gc, gt) = run_shell(&bin, &script, Duration::from_secs(30) + oracle_time * 20);
    if gt {
        return Some("hang".into());
    }
    if ge.contains("panicked at") || gc.is_none() || gc == Some(101) {
        return Some("crash".into());
    }
    if so != go {
        let mut a: Vec<&str> = so.lines().collect();
        let mut b: Vec<&str> = go.lines().collect();
        a.sort_unstable();
        b.sort_unstable();
        return Some(if a == b { "order" } else { "stdout" }.into());
    }
    if normalize_stderr(&se) != normalize_stderr(&ge) {
        return Some("stderr".into());
    }
    if sc != gc {
        return Some("exit-code".into());
    }
    None
}

/// Statement-level delta debugging: drop chunks of statements while the same
/// kind of divergence persists.
fn minimize(mut stmts: Vec<String>, kind: &str) -> Vec<String> {
    let mut chunk = stmts.len() / 2;
    while chunk >= 1 {
        let mut i = 0;
        let mut progressed = false;
        while i < stmts.len() {
            let end = (i + chunk).min(stmts.len());
            let mut cand = stmts.clone();
            cand.drain(i..end);
            if !cand.is_empty() && divergence(&cand).as_deref() == Some(kind) {
                stmts = cand;
                progressed = true;
            } else {
                i += chunk;
            }
        }
        if !progressed {
            chunk /= 2;
        }
    }
    stmts
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

#[test]
fn differential_random_sql_vs_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let first = env_u64("GSQL_FUZZ_SEED", 1);
    let iters = env_u64("GSQL_FUZZ_ITERS", 24);
    let threads = env_u64("GSQL_FUZZ_THREADS", 4).max(1);
    let out_dir = std::env::var("GSQL_FUZZ_OUT").ok();
    let next = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(first));
    let findings = std::sync::Arc::new(std::sync::Mutex::new(Vec::<(u64, String, String)>::new()));
    let mut hs = Vec::new();
    for _ in 0..threads {
        let next = next.clone();
        let findings = findings.clone();
        let out_dir = out_dir.clone();
        hs.push(std::thread::spawn(move || {
            loop {
                let seed = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if seed >= first + iters {
                    break;
                }
                let stmts = gen_script(seed);
                if let Some(kind) = divergence(&stmts) {
                    let min = minimize(stmts, &kind);
                    let script = min.join("\n") + "\n";
                    if let Some(d) = &out_dir {
                        let _ = std::fs::create_dir_all(d);
                        let _ = std::fs::write(format!("{d}/{kind}-{seed}.sql"), &script);
                    }
                    eprintln!("FINDING seed={seed} kind={kind}\n{script}");
                    findings.lock().unwrap().push((seed, kind, script));
                }
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    let f = findings.lock().unwrap();
    if out_dir.is_none() {
        assert!(
            f.is_empty(),
            "{} differential finding(s); first: seed={} kind={}\n{}",
            f.len(),
            f[0].0,
            f[0].1,
            f[0].2
        );
    }
}
