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
// - `GSQL_FUZZ_ITERS`   — number of seeds to run (default 24; unbounded when
//                         only `GSQL_FUZZ_SECS` is set)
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
                    "json_quote",
                    "json_type",
                    "json_valid",
                    "date",
                    "julianday",
                    "unhex",
                    "ceil",
                    "trunc",
                    "char",
                ];
                let f2 = [
                    "coalesce",
                    "ifnull",
                    "nullif",
                    "instr",
                    "max",
                    "min",
                    "substr",
                    "round",
                    "ltrim",
                    "printf",
                    "concat_ws",
                    "strftime",
                    "format",
                    "glob",
                    "log",
                    "mod",
                    "json_extract",
                    "concat",
                    "->>",
                ];
                let f3 = ["substr", "replace", "iif", "coalesce"];
                match self.rng.below(3) {
                    0 => format!("{}({})", self.rng.pick(&f1), self.expr(scope, d)),
                    1 => {
                        let f = *self.rng.pick(&f2);
                        if f == "->>" {
                            let p = *self.rng.pick(&["'$'", "'$.a'", "'$[0]'", "0", "'a'"]);
                            return format!("({} ->> {p})", self.expr(scope, d));
                        }
                        let a = if f == "printf" || f == "format" {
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
                let kind = *self.rng.pick(&[
                    ",",
                    " JOIN",
                    " LEFT JOIN",
                    " CROSS JOIN",
                    " JOIN",
                    " LEFT JOIN",
                    " RIGHT JOIN",
                    " FULL JOIN",
                    " NATURAL JOIN",
                    " JOIN#USING",
                ]);
                if let Some(k) = kind.strip_suffix("#USING") {
                    // USING a column the two tables share (every table has
                    // `c0` and `c1`).
                    let c = self.rng.pick(&["c0", "c1"]);
                    from += &format!("{k} {} AS {alias} USING ({c})", self.tables[ti].name);
                    scope.push((alias.clone(), ti));
                    continue;
                }
                from += &format!("{kind} {} AS {alias}", self.tables[ti].name);
                scope.push((alias.clone(), ti));
                if kind != "," && kind != " CROSS JOIN" && kind != " NATURAL JOIN" {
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

/// Classify one run of `stmts`; `None` means both shells agree.
fn divergence(stmts: &[String]) -> Option<String> {
    match verdict(stmts) {
        Verdict::Diff(k) => Some(k),
        _ => None,
    }
}

/// The outcome of one differential run.
enum Verdict {
    /// Both shells agree.
    Same,
    /// Too heavy for the oracle, or nondeterministic in it: not compared.
    Heavy,
    /// A divergence of this kind.
    Diff(String),
}

/// Run `stmts` through both shells and compare.
fn verdict(stmts: &[String]) -> Verdict {
    let script = stmts.join("\n") + "\n";
    let t0 = Instant::now();
    let (so, se, sc, st) = run_shell("sqlite3", &script, Duration::from_secs(5));
    let oracle_time = t0.elapsed();
    if st || oracle_time > Duration::from_secs(2) {
        // Too heavy for the oracle itself (a deep correlated nest): not a
        // useful case, and timing it against graphitesql would only measure
        // the constant factor.
        return Verdict::Heavy;
    }
    let bin = std::env::var("GSQL_FUZZ_BIN")
        .unwrap_or_else(|_| env!("CARGO_BIN_EXE_graphitesql").to_string());
    // A hang is graphitesql taking far longer than the oracle did.
    let (go, ge, gc, gt) = run_shell(&bin, &script, Duration::from_secs(30) + oracle_time * 20);
    if gt {
        return Verdict::Diff("hang".into());
    }
    if ge.contains("panicked at") || gc.is_none() || gc == Some(101) {
        return Verdict::Diff("crash".into());
    }
    if so != go || se != ge {
        // A script SQLite itself answers differently from run to run (once
        // a rowid reaches the largest integer, SQLite picks new rowids at
        // random; `random()`, `randomblob()`) is not a finding.
        let (so2, se2, _, st2) = run_shell("sqlite3", &script, Duration::from_secs(5));
        if st2 || so2 != so || se2 != se {
            return Verdict::Heavy;
        }
    }
    if so != go {
        let mut a: Vec<&str> = so.lines().collect();
        let mut b: Vec<&str> = go.lines().collect();
        a.sort_unstable();
        b.sort_unstable();
        return Verdict::Diff(if a == b { "order" } else { "stdout" }.into());
    }
    if se != ge {
        return Verdict::Diff("stderr".into());
    }
    if sc != gc {
        return Verdict::Diff("exit-code".into());
    }
    Verdict::Same
}

/// Statement-level delta debugging: drop chunks of statements while the same
/// kind of divergence persists. Reduction stops (keeping what it has) once
/// `deadline` passes: each check of a hang costs the full hang timeout, so an
/// unbounded reduction could outlast the campaign's time limit by hours.
fn minimize(mut stmts: Vec<String>, kind: &str, deadline: Instant) -> Vec<String> {
    let mut chunk = stmts.len() / 2;
    while chunk >= 1 {
        let mut i = 0;
        let mut progressed = false;
        while i < stmts.len() {
            if Instant::now() >= deadline {
                return stmts;
            }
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
    reduce_exprs(stmts, kind, deadline)
}

/// Smaller spellings of statement `s`: each parenthesized span made
/// `NULL` or `1`, each top-level clause dropped, each list item dropped.
fn shrink_candidates(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut spans = paren_spans(s);
    spans.sort_by_key(|&(a, b)| std::cmp::Reverse(b - a));
    for &(a, b) in &spans {
        for with in ["NULL", "1"] {
            if &s[a..b] != with {
                out.push(format!("{}{with}{}", &s[..a], &s[b..]));
            }
        }
        // Drop one item of a parenthesized list.
        let inner = &s[a + 1..b - 1];
        let commas = top_level(inner, ",");
        let mut bounds = vec![0];
        bounds.extend(commas.iter().copied());
        bounds.push(inner.len());
        if !commas.is_empty() {
            for k in 0..bounds.len() - 1 {
                let (x, y) = if k == 0 {
                    (0, bounds[1] + 1)
                } else {
                    (bounds[k], bounds[k + 1])
                };
                out.push(format!(
                    "{}{}{}",
                    &s[..a + 1],
                    {
                        let mut t = inner.to_string();
                        t.replace_range(x..y.min(inner.len()), "");
                        t
                    },
                    &s[b - 1..]
                ));
            }
        }
    }
    const CLAUSES: &[&str] = &[
        " WHERE ",
        " GROUP BY ",
        " HAVING ",
        " ORDER BY ",
        " LIMIT ",
        " OFFSET ",
        " ON ",
        " UNION ",
        " INTERSECT ",
        " EXCEPT ",
        " RETURNING ",
    ];
    let mut cuts: Vec<usize> = CLAUSES.iter().flat_map(|k| top_level(s, k)).collect();
    cuts.sort_unstable();
    let end = s.trim_end_matches(';').len();
    for (i, &c) in cuts.iter().enumerate() {
        let next = cuts.get(i + 1).copied().unwrap_or(end);
        out.push(format!("{}{}", &s[..c], &s[next..]));
    }
    out
}

/// Expression-level reduction of each statement, while the same kind of
/// divergence persists (bounded: a finding's reduction stays cheap).
fn reduce_exprs(mut stmts: Vec<String>, kind: &str, deadline: Instant) -> Vec<String> {
    let mut budget = 200;
    for i in 0..stmts.len() {
        'again: loop {
            for cand in shrink_candidates(&stmts[i]) {
                if budget == 0 || Instant::now() >= deadline {
                    return stmts;
                }
                budget -= 1;
                let mut next = stmts.clone();
                next[i] = cand;
                if divergence(&next).as_deref() == Some(kind) {
                    stmts = next;
                    continue 'again;
                }
            }
            break;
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

// ---------------------------------------------------------------------------
// Coverage guidance (the `fuzzcov` feature).
//
// Every candidate that both shells agree on is also run in-process, between
// `fuzzcov::reset()` and `fuzzcov::snapshot()` (the counters are per-thread),
// and a candidate that hits a counter no candidate hit before joins the
// corpus, weighted by how many it hit first. A quarter of the candidates
// are fresh random scripts, the rest mutants of corpus entries (the better
// of two picked at random): statements replaced, inserted, deleted or
// spliced in from another entry; clause tails (`WHERE …`, `ORDER BY …`)
// spliced between statements; parenthesized sub-expressions swapped;
// literals, operators, functions and keywords changed. Every candidate is
// still checked differentially against `sqlite3`.
//
// Without the feature there is no coverage: nothing is ever new, the corpus
// stays empty, and every candidate is a fresh random script.
//
// Extra knobs:
// - `GSQL_FUZZ_SECS`  — stop after this many seconds (default: no limit)
// - `GSQL_FUZZ_COV`   — also measure (and print) coverage in the plain
//                       random mode, for comparison
// ---------------------------------------------------------------------------

/// The counters any input hit.
struct Virgin(Vec<u8>);

impl Virgin {
    fn new() -> Self {
        Virgin(Vec::new())
    }
    /// Merge one input's counters: how many it hit first. (Hit counts are
    /// not compared, as AFL's buckets do: here they follow the data sizes
    /// more than the paths.)
    fn merge(&mut self, map: &[u8]) -> u32 {
        if self.0.len() < map.len() {
            self.0.resize(map.len(), 0);
        }
        let mut first = 0;
        for (v, &m) in self.0.iter_mut().zip(map) {
            if m != 0 && *v == 0 {
                *v = 1;
                first += 1;
            }
        }
        first
    }
    /// The number of counters hit at least once.
    fn hit(&self) -> usize {
        self.0.iter().filter(|&&v| v != 0).count()
    }
}

/// Run `stmts` in-process and return the counters they lit (empty without
/// the `fuzzcov` feature).
#[cfg(feature = "fuzzcov")]
fn coverage(stmts: &[String]) -> Vec<u8> {
    graphitesql::fuzzcov::enable(true);
    graphitesql::fuzzcov::reset();
    let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let Ok(mut c) = Connection::open_memory() else {
            return;
        };
        for s in stmts {
            let _ = c.execute_batch(s);
        }
    }));
    graphitesql::fuzzcov::snapshot()
}

#[cfg(not(feature = "fuzzcov"))]
fn coverage(_: &[String]) -> Vec<u8> {
    Vec::new()
}

/// A corpus entry: a script, its schema prefix and the tables it made.
#[derive(Clone)]
struct Entry {
    stmts: Vec<String>,
    n_schema: usize,
    tables: Vec<Table>,
    /// The counters the entry hit first (its selection weight).
    energy: u32,
}

fn gen_entry(seed: u64) -> Entry {
    let mut g = Gen {
        rng: Rng::new(seed),
        tables: Vec::new(),
    };
    let mut stmts = g.schema();
    let n_schema = stmts.len();
    let n = 10 + g.rng.below(30);
    for _ in 0..n {
        // Mostly the core statements, some of the mutators' extra ones
        // (triggers, upserts, RETURNING, views, frames, …).
        let s = if g.rng.chance(15) {
            extra_statement(&mut g)
        } else {
            g.statement()
        };
        stmts.push(s);
    }
    stmts.push("PRAGMA integrity_check;".into());
    Entry {
        stmts,
        n_schema,
        tables: g.tables,
        energy: 0,
    }
}

/// Byte ranges of the literals in `s` (numbers, strings, blobs, NULL).
fn literal_spans(s: &str) -> Vec<(usize, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c == b'\'' || ((c == b'x' || c == b'X') && b.get(i + 1) == Some(&b'\'')) {
            let st = i;
            i += if c == b'\'' { 1 } else { 2 };
            while i < b.len() {
                if b[i] == b'\'' {
                    if b.get(i + 1) == Some(&b'\'') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            out.push((st, i.min(b.len())));
        } else if c.is_ascii_alphabetic() || c == b'_' {
            let st = i;
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            if s[st..i].eq_ignore_ascii_case("NULL") {
                out.push((st, i));
            }
        } else if c.is_ascii_digit() {
            let st = i;
            while i < b.len()
                && (b[i].is_ascii_alphanumeric()
                    || b[i] == b'.'
                    || ((b[i] == b'-' || b[i] == b'+') && matches!(b[i - 1], b'e' | b'E')))
            {
                i += 1;
            }
            out.push((st, i));
        } else {
            i += 1;
        }
    }
    out
}

/// Balanced `( … )` spans of `s`, outside string literals.
fn paren_spans(s: &str) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut stack = Vec::new();
    let mut in_str = false;
    for (i, c) in s.bytes().enumerate() {
        match c {
            b'\'' => in_str = !in_str,
            b'(' if !in_str => stack.push(i),
            b')' if !in_str => {
                if let Some(st) = stack.pop() {
                    out.push((st, i + 1));
                }
            }
            _ => {}
        }
    }
    out
}

/// Offsets of `kw` in `s` at parenthesis depth 0, outside string literals.
fn top_level(s: &str, kw: &str) -> Vec<usize> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut in_str = false;
    let b = s.as_bytes();
    for i in 0..b.len() {
        match b[i] {
            b'\'' => in_str = !in_str,
            b'(' if !in_str => depth += 1,
            b')' if !in_str => depth -= 1,
            _ if !in_str && depth == 0 && s[i..].starts_with(kw) => out.push(i),
            _ => {}
        }
    }
    out
}

/// Interchangeable spellings: a mutation replaces one occurrence of a
/// group member with another member of its group.
const GROUPS: &[&[&str]] = &[
    &[
        " JOIN ",
        " LEFT JOIN ",
        " CROSS JOIN ",
        " RIGHT JOIN ",
        " FULL JOIN ",
        " INNER JOIN ",
        ", ",
    ],
    &[" UNION ", " UNION ALL ", " INTERSECT ", " EXCEPT "],
    &[" AND ", " OR "],
    &[" IS NULL", " IS NOT NULL", " NOTNULL", " ISNULL"],
    &[
        " + ", " - ", " * ", " / ", " % ", " || ", " & ", " | ", " << ", " >> ",
    ],
    &[
        " = ", " <> ", " < ", " <= ", " > ", " >= ", " == ", " != ", " IS ", " IS NOT ",
    ],
    &[" LIKE ", " NOT LIKE ", " GLOB ", " NOT GLOB "],
    &[" IN (", " NOT IN ("],
    &["EXISTS (", "NOT EXISTS ("],
    &["NOCASE", "BINARY", "RTRIM"],
    &[
        " AS INTEGER)",
        " AS TEXT)",
        " AS REAL)",
        " AS BLOB)",
        " AS NUMERIC)",
    ],
    &[
        "OR REPLACE",
        "OR IGNORE",
        "OR ABORT",
        "OR FAIL",
        "OR ROLLBACK",
    ],
    &[" DESC", " ASC", " DESC NULLS FIRST", " ASC NULLS LAST"],
    &["SELECT ", "SELECT DISTINCT ", "SELECT ALL "],
    &[
        "count(",
        "sum(",
        "total(",
        "avg(",
        "min(",
        "max(",
        "group_concat(",
    ],
    &[
        "row_number()",
        "rank()",
        "dense_rank()",
        "percent_rank()",
        "cume_dist()",
    ],
    &[
        "lag(",
        "lead(",
        "first_value(",
        "last_value(",
        "ntile(",
        "sum(",
        "count(",
    ],
    &[
        "abs(",
        "length(",
        "lower(",
        "upper(",
        "typeof(",
        "hex(",
        "quote(",
        "trim(",
        "unicode(",
        "round(",
        "sign(",
        "octet_length(",
        "likely(",
        "unlikely(",
        "char(",
        "ceil(",
        "floor(",
        "trunc(",
        "exp(",
        "ln(",
        "sqrt(",
        "json_quote(",
        "date(",
        "julianday(",
        "unhex(",
        "-(",
        "+(",
        "~(",
        "NOT (",
    ],
    &[
        "coalesce(",
        "ifnull(",
        "nullif(",
        "instr(",
        "max(",
        "min(",
        "ltrim(",
        "rtrim(",
        "round(",
        "printf(",
        "format(",
        "pow(",
        "atan2(",
        "log(",
        "mod(",
        "concat(",
        "json_array(",
        "glob(",
        "like(",
    ],
    &[
        "substr(",
        "replace(",
        "iif(",
        "coalesce(",
        "concat_ws(",
        "substring(",
    ],
    &[
        "'%d'", "'%s'", "'%.2f'", "'%x'", "'%q'", "'%Q'", "'%5.1e'", "'%-3d|'", "'%c'", "'%g'",
    ],
    &[" LIMIT ", " LIMIT -1 OFFSET "],
];

/// Statement shapes the plain generator never writes, instantiated over an
/// entry's tables.
fn extra_statement(g: &mut Gen) -> String {
    let ti = g.rng.below(g.tables.len());
    let t = g.tables[ti].clone();
    let scope = vec![(t.name.clone(), ti)];
    let c = g.rng.pick(&t.cols).clone();
    let e = g.expr(&scope, 2);
    let w = g.expr(&scope, 2);
    let vals: Vec<String> = (0..t.cols.len()).map(|i| g.col_lit(&t, i)).collect();
    let vals = vals.join(", ");
    let n = g.rng.below(1000);
    match g.rng.below(20) {
        14 => {
            // UPDATE … FROM another table.
            let ti2 = g.rng.below(g.tables.len());
            let t2 = g.tables[ti2].clone();
            let scope2 = vec![(t.name.clone(), ti), ("u".to_string(), ti2)];
            let e2 = g.expr(&scope2, 2);
            let w2 = g.expr(&scope2, 2);
            format!(
                "UPDATE {} SET {c} = {e2} FROM {} AS u WHERE {w2};",
                t.name, t2.name
            )
        }
        15 => format!(
            "SELECT v.column1, {e} FROM (VALUES (1), (NULL), ('a'), (2.5)) AS v LEFT JOIN {} ON v.column1 = {}.{c} ORDER BY 1, 2;",
            t.name, t.name
        ),
        16 => format!(
            "SELECT s.value, count({}.{c}) FROM generate_series(0, {}) AS s LEFT JOIN {} ON {}.{c} = s.value GROUP BY 1 ORDER BY 1;",
            t.name,
            g.rng.below(6),
            t.name,
            t.name
        ),
        17 => format!(
            "SELECT j.key, j.type, j.atom FROM {}, json_each(json_array({}.{c}, {e})) AS j WHERE {w} ORDER BY 1, 2, 3;",
            t.name, t.name
        ),
        18 => format!(
            "WITH c(x) AS MATERIALIZED (SELECT {c} FROM {} WHERE {w}) SELECT x, count(*) FROM c JOIN {} ON x IS {}.{c} GROUP BY 1 ORDER BY 1;",
            t.name, t.name, t.name
        ),
        19 => format!(
            "SELECT {e} FROM {} WHERE {w} UNION SELECT {c} FROM {} EXCEPT SELECT NULL ORDER BY 1;",
            t.name, t.name
        ),
        0 => format!(
            "CREATE TRIGGER tr{n} {} {} ON {} BEGIN UPDATE {} SET {c} = {e} WHERE {w}; END;",
            g.rng.pick(&["AFTER", "BEFORE"]),
            g.rng.pick(&["INSERT", "DELETE", "UPDATE"]),
            t.name,
            t.name
        ),
        1 => format!(
            "INSERT INTO {} VALUES ({vals}) ON CONFLICT DO NOTHING;",
            t.name
        ),
        2 => format!(
            "INSERT INTO {} VALUES ({vals}) ON CONFLICT({}) DO UPDATE SET {c} = {e} WHERE {w};",
            t.name, t.cols[0]
        ),
        3 => format!("INSERT INTO {} VALUES ({vals}) RETURNING {e};", t.name),
        4 => format!("UPDATE {} SET {c} = {e} WHERE {w} RETURNING {c};", t.name),
        5 => format!(
            "ALTER TABLE {} ADD COLUMN x{n} DEFAULT {};",
            t.name,
            g.lit()
        ),
        6 => format!(
            "CREATE VIEW IF NOT EXISTS v{n} AS SELECT {e} AS e, {w} AS w FROM {};",
            t.name
        ),
        7 => {
            let k = g.rng.below(30);
            format!(
                "WITH RECURSIVE r(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM r WHERE x < {k}) \
                 SELECT x, {} FROM r ORDER BY 1;",
                g.rng.pick(&[
                    "x * x",
                    "x % 7",
                    "printf('%d', x)",
                    "x / 3.0",
                    "char(64 + x)",
                    "hex(x)",
                    "sum(x) OVER (ORDER BY x)",
                ])
            )
        }
        8 => format!(
            "SELECT json_object('a', {e}, 'b', {w}), json_array({e}, {w}) FROM {} ORDER BY 1, 2;",
            t.name
        ),
        9 => format!(
            "SELECT {e}, {} OVER (ORDER BY {} ROWS BETWEEN {} AND {}) FROM {} ORDER BY 1, 2;",
            g.rng.pick(&[
                "sum(c0)",
                "count(*)",
                "max(c1)",
                "group_concat(c0)",
                "avg(c1)"
            ]),
            t.cols.join(", "),
            g.rng
                .pick(&["UNBOUNDED PRECEDING", "1 PRECEDING", "CURRENT ROW"]),
            g.rng
                .pick(&["CURRENT ROW", "1 FOLLOWING", "UNBOUNDED FOLLOWING"]),
            t.name
        ),
        10 => format!(
            "CREATE {}INDEX IF NOT EXISTS ix{n} ON {}({e}) WHERE {w};",
            if g.rng.chance(20) { "UNIQUE " } else { "" },
            t.name
        ),
        11 => (*g.rng.pick(&[
            "REINDEX;",
            "PRAGMA optimize;",
            "PRAGMA quick_check;",
            "DROP INDEX IF EXISTS i0_0;",
            "PRAGMA foreign_key_check;",
            "SELECT count(*) FROM sqlite_schema;",
        ]))
        .to_string(),
        12 => format!(
            "SELECT {e}, count(*) FROM {} GROUP BY 1 HAVING {w} ORDER BY 1;",
            t.name
        ),
        _ => format!("DELETE FROM {} WHERE {w} RETURNING {c};", t.name),
    }
}

/// One random edit of `e` (`pool` supplies donor statements).
fn mutate_once(g: &mut Gen, e: &mut Entry, pool: &[Entry]) {
    let body = e.n_schema..e.stmts.len().saturating_sub(1);
    let pick_body = |g: &mut Gen, e: &Entry| -> Option<usize> {
        let r = e.n_schema..e.stmts.len().saturating_sub(1);
        if r.is_empty() {
            None
        } else {
            Some(r.start + g.rng.below(r.len()))
        }
    };
    let donor = |g: &mut Gen| -> String {
        let d = &pool[g.rng.below(pool.len())];
        d.stmts[g.rng.below(d.stmts.len())].clone()
    };
    match g.rng.below(13) {
        0 => {
            if let Some(i) = pick_body(g, e) {
                e.stmts[i] = g.statement();
            }
        }
        1 => {
            let at = body.start + g.rng.below(body.len() + 1);
            let s = g.statement();
            e.stmts.insert(at, s);
        }
        2 => {
            if body.len() > 1
                && let Some(i) = pick_body(g, e)
            {
                e.stmts.remove(i);
            }
        }
        3 => {
            let at = body.start + g.rng.below(body.len() + 1);
            let s = donor(g);
            e.stmts.insert(at, s);
        }
        4 => {
            let at = body.start + g.rng.below(body.len() + 1);
            let s = extra_statement(g);
            e.stmts.insert(at, s);
        }
        5 | 6 => {
            // Splice a clause tail from another statement.
            let Some(i) = pick_body(g, e) else { return };
            let kw = *g.rng.pick(&[
                " WHERE ",
                " ORDER BY ",
                " GROUP BY ",
                " LIMIT ",
                " ON ",
                " HAVING ",
                " FROM ",
            ]);
            let other = donor(g);
            let (a, b) = (top_level(&e.stmts[i], kw), top_level(&other, kw));
            if a.is_empty() || b.is_empty() {
                return;
            }
            let (pa, pb) = (a[g.rng.below(a.len())], b[g.rng.below(b.len())]);
            e.stmts[i] = format!("{}{}", &e.stmts[i][..pa], &other[pb..]);
        }
        7 | 8 => {
            // Swap a parenthesized sub-expression.
            let Some(i) = pick_body(g, e) else { return };
            let spans = paren_spans(&e.stmts[i]);
            if spans.is_empty() {
                return;
            }
            let (st, en) = spans[g.rng.below(spans.len())];
            let with = if g.rng.chance(50) {
                let other = if g.rng.chance(60) {
                    e.stmts[g.rng.below(e.stmts.len())].clone()
                } else {
                    donor(g)
                };
                let os = paren_spans(&other);
                if os.is_empty() {
                    return;
                }
                let (a, b) = os[g.rng.below(os.len())];
                other[a..b].to_string()
            } else {
                let ti = g.rng.below(g.tables.len());
                let alias = format!("a{}", g.rng.below(3));
                format!("({})", g.expr(&[(alias, ti)], 2))
            };
            let s = &e.stmts[i];
            e.stmts[i] = format!("{}{with}{}", &s[..st], &s[en..]);
        }
        9 => {
            // Change a literal.
            let Some(i) = pick_body(g, e) else { return };
            let spans = literal_spans(&e.stmts[i]);
            if spans.is_empty() {
                return;
            }
            let (st, en) = spans[g.rng.below(spans.len())];
            let lit = if g.rng.chance(15) {
                g.rng
                    .pick(&[
                        "9223372036854775806",
                        "-9223372036854775807",
                        "1e308",
                        "-1e-308",
                        "0x7fffffffffffffff",
                        "0.1",
                        "1e-7",
                        "123456789012345678",
                        "'2024-02-29 12:00:00'",
                        "'1e5'",
                        "' 12 '",
                        "'-0'",
                        "x'80ff'",
                        "'\u{e9}'",
                        "char(0)",
                    ])
                    .to_string()
            } else {
                g.lit()
            };
            let s = &e.stmts[i];
            e.stmts[i] = format!("{}{lit}{}", &s[..st], &s[en..]);
        }
        10 | 11 => {
            // Swap a spelling within its group.
            let Some(i) = pick_body(g, e) else { return };
            let s = &e.stmts[i];
            let mut hits = Vec::new();
            for (gi, grp) in GROUPS.iter().enumerate() {
                for (mi, m) in grp.iter().enumerate() {
                    for (p, _) in s.match_indices(m) {
                        // A function name must start a word.
                        let ok = !m.ends_with('(')
                            || p == 0
                            || !s.as_bytes()[p - 1].is_ascii_alphanumeric()
                                && s.as_bytes()[p - 1] != b'_';
                        if ok {
                            hits.push((gi, mi, p));
                        }
                    }
                }
            }
            if hits.is_empty() {
                return;
            }
            let (gi, mi, p) = hits[g.rng.below(hits.len())];
            let grp = GROUPS[gi];
            let to = grp[g.rng.below(grp.len())];
            e.stmts[i] = format!("{}{to}{}", &s[..p], &s[p + grp[mi].len()..]);
        }
        _ => {
            // Wrap a query.
            let Some(i) = pick_body(g, e) else { return };
            let s = e.stmts[i].trim_end_matches(';').to_string();
            if !s.starts_with("SELECT") && !s.starts_with("WITH") {
                return;
            }
            e.stmts[i] = match g.rng.below(3) {
                0 => format!("EXPLAIN QUERY PLAN {s};"),
                1 => format!("SELECT count(*), typeof(min(1)) FROM ({s});"),
                _ => format!("SELECT * FROM ({s}) ORDER BY 1;"),
            };
        }
    }
}

/// A mutant of `e`: one to four edits.
fn mutate(seed: u64, e: &Entry, pool: &[Entry]) -> Entry {
    let mut g = Gen {
        rng: Rng::new(seed),
        tables: e.tables.clone(),
    };
    let mut m = e.clone();
    for _ in 0..1 + g.rng.below(4) {
        mutate_once(&mut g, &mut m, pool);
    }
    m
}

/// The differential campaign. `guided`: mutate a coverage-guided corpus;
/// otherwise every candidate is a fresh random script (the plain fuzzer).
fn campaign(guided: bool, default_threads: u64) {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::{Arc, Mutex};
    let first = env_u64("GSQL_FUZZ_SEED", 1);
    let secs = env_u64("GSQL_FUZZ_SECS", 0);
    // With a time limit and no explicit trial count, the time limit alone
    // bounds the run.
    let iters = if secs > 0 && std::env::var("GSQL_FUZZ_ITERS").is_err() {
        u64::MAX - first
    } else {
        env_u64("GSQL_FUZZ_ITERS", 24)
    };
    let threads = env_u64("GSQL_FUZZ_THREADS", default_threads).max(1);
    let measure = guided || std::env::var("GSQL_FUZZ_COV").is_ok();
    let out_dir = std::env::var("GSQL_FUZZ_OUT").ok();
    let t0 = Instant::now();
    let next = Arc::new(std::sync::atomic::AtomicU64::new(first));
    let findings = Arc::new(Mutex::new(Vec::<(u64, String, String)>::new()));
    let virgin = Arc::new(Mutex::new(Virgin::new()));
    let corpus = Arc::new(Mutex::new(Vec::<Entry>::new()));
    let stats = Arc::new([const { std::sync::atomic::AtomicU64::new(0) }; 3]);
    let mut hs = Vec::new();
    for _ in 0..threads {
        let (next, findings, out_dir) = (next.clone(), findings.clone(), out_dir.clone());
        let (virgin, corpus, stats) = (virgin.clone(), corpus.clone(), stats.clone());
        hs.push(std::thread::spawn(move || {
            loop {
                let seed = next.fetch_add(1, Relaxed);
                if seed >= first + iters || (secs > 0 && t0.elapsed().as_secs() >= secs) {
                    break;
                }
                // A fresh script, or (guided) a mutant of a corpus entry.
                let cand = {
                    let pool = corpus.lock().unwrap();
                    let mut r = Rng::new(seed ^ 0x5eed);
                    if !guided || pool.len() < 4 || r.chance(25) {
                        None
                    } else {
                        // Of two entries, the one that found more.
                        let (a, b) = (&pool[r.below(pool.len())], &pool[r.below(pool.len())]);
                        let e = if a.energy >= b.energy { a } else { b };
                        Some(mutate(seed, e, &pool))
                    }
                };
                let mutant = cand.is_some();
                let cand = cand.unwrap_or_else(|| gen_entry(seed));
                match verdict(&cand.stmts) {
                    Verdict::Heavy => {}
                    // Mutants may drop the total ORDER BY that keeps the
                    // output deterministic: their order is not a finding.
                    Verdict::Diff(kind) if mutant && kind == "order" => {
                        stats[2].fetch_add(1, Relaxed);
                    }
                    Verdict::Diff(kind) => {
                        // At most five minutes per finding, and never past
                        // the campaign's time limit.
                        let mut deadline = Instant::now() + Duration::from_secs(300);
                        if secs > 0 {
                            deadline = deadline.min(t0 + Duration::from_secs(secs));
                        }
                        let min = minimize(cand.stmts, &kind, deadline);
                        let script = min.join("\n") + "\n";
                        if let Some(d) = &out_dir {
                            let _ = std::fs::create_dir_all(d);
                            let _ = std::fs::write(format!("{d}/{kind}-{seed}.sql"), &script);
                        }
                        eprintln!("FINDING seed={seed} kind={kind}\n{script}");
                        findings.lock().unwrap().push((seed, kind, script));
                    }
                    Verdict::Same if measure => {
                        let map = coverage(&cand.stmts);
                        stats[0].fetch_add(1, Relaxed);
                        let first = virgin.lock().unwrap().merge(&map);
                        if first > 0 && guided {
                            stats[1].fetch_add(1, Relaxed);
                            let mut cand = cand;
                            cand.energy = first;
                            corpus.lock().unwrap().push(cand);
                        }
                    }
                    Verdict::Same => {}
                }
            }
        }));
    }
    for h in hs {
        h.join().unwrap();
    }
    if measure {
        eprintln!(
            "fuzz_sql {}: {} candidates run, {} counters hit, corpus {}, {} unordered mutants, {:.0?}",
            if guided { "guided" } else { "random" },
            stats[0].load(Relaxed),
            virgin.lock().unwrap().hit(),
            stats[1].load(Relaxed),
            stats[2].load(Relaxed),
            t0.elapsed()
        );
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

/// The plain random fuzzer: every seed a fresh script (deterministic).
#[test]
fn differential_random_sql_vs_sqlite3() {
    campaign(false, 4);
}

/// The coverage-guided fuzzer (see above). Single-threaded by default, so a
/// default run is deterministic for a given build.
#[test]
fn coverage_guided_sql_vs_sqlite3() {
    campaign(true, 1);
}

/// With `GSQL_FUZZ_REDUCE=<file>` (one statement per line, as findings are
/// written), reduce that script while its divergence persists, and print
/// it. Does nothing otherwise.
#[test]
fn reduce_finding_file() {
    let Ok(path) = std::env::var("GSQL_FUZZ_REDUCE") else {
        return;
    };
    let text = std::fs::read_to_string(&path).expect("read GSQL_FUZZ_REDUCE");
    let stmts: Vec<String> = text.lines().map(String::from).collect();
    let Some(kind) = divergence(&stmts) else {
        eprintln!("{path}: no divergence");
        return;
    };
    let min = minimize(stmts, &kind, Instant::now() + Duration::from_secs(3600));
    println!("-- {kind}\n{}", min.join("\n"));
}
