//! Differential test of the cost-based inner-join planner (`where_plan`) and
//! its nested-loop executor (`nested_join`) against the real `sqlite3`.
//!
//! An unordered join returns its rows in nested-loop order, so graphite must
//! pick SQLite's exact join order and access paths for the output to match
//! byte for byte. This generates a few hundred random inner joins (comma and
//! `JOIN … ON`, 2–4 tables, self joins, equality/range/BETWEEN/expression
//! terms, unique/multi-column/DESC/NOCASE indexes, tables without any index
//! so automatic indexes come into play, NULLs and mixed-type values) and
//! compares the full output — including row order — with `sqlite3`.
//!
//! Skipped automatically if the `sqlite3` CLI is unavailable.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::io::Write;
use std::process::{Command, Stdio};

const SETUP: &str = "
CREATE TABLE a(id INTEGER PRIMARY KEY, x INT, y TEXT, z REAL, w);
CREATE TABLE b(id INTEGER PRIMARY KEY, x INT UNIQUE, y TEXT COLLATE NOCASE, z INT, w);
CREATE TABLE c(p INT, q TEXT, r INT, s);
CREATE TABLE d(id INTEGER PRIMARY KEY, x INT, y TEXT, z INT);
CREATE TABLE e(k INT, v TEXT);
CREATE INDEX a_x ON a(x);
CREATE INDEX a_yz ON a(y, z);
CREATE INDEX b_y ON b(y);
CREATE UNIQUE INDEX b_zw ON b(z, w);
CREATE INDEX c_pq ON c(p, q DESC);
CREATE INDEX c_r ON c(r);
CREATE INDEX d_z ON d(z DESC);
CREATE UNIQUE INDEX d_x ON d(x);
";

/// A tiny deterministic PRNG (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
}

fn inserts() -> Vec<String> {
    let mut r = Rng(0x9e37_79b9_7f4a_7c15);
    let mut out = Vec::new();
    let small = |r: &mut Rng| -> String {
        match r.below(12) {
            0 => "NULL".into(),
            1 => format!("'{}'", r.below(8)),
            2 => format!("{}.5", r.below(8)),
            _ => r.below(9).to_string(),
        }
    };
    let text = |r: &mut Rng| -> String {
        match r.below(10) {
            0 => "NULL".into(),
            1 => format!("'V{}'", r.below(6)),
            2 => r.below(6).to_string(),
            _ => format!("'v{}'", r.below(6)),
        }
    };
    for id in 1..=40 {
        out.push(format!(
            "INSERT INTO a VALUES({id},{},{},{},{})",
            small(&mut r),
            text(&mut r),
            small(&mut r),
            small(&mut r)
        ));
    }
    for id in 1..=30 {
        // b.x UNIQUE, (z, w) UNIQUE.
        out.push(format!(
            "INSERT INTO b VALUES({id},{},{},{},{id})",
            id * 3 % 31,
            text(&mut r),
            small(&mut r),
        ));
    }
    for _ in 0..45 {
        out.push(format!(
            "INSERT INTO c VALUES({},{},{},{})",
            small(&mut r),
            text(&mut r),
            small(&mut r),
            small(&mut r)
        ));
    }
    for id in 1..=25 {
        out.push(format!(
            "INSERT INTO d VALUES({},{id},{},{})",
            id * 2,
            text(&mut r),
            small(&mut r)
        ));
    }
    for _ in 0..35 {
        out.push(format!(
            "INSERT INTO e VALUES({},{})",
            small(&mut r),
            text(&mut r)
        ));
    }
    out
}

/// Columns of each table usable in generated predicates.
fn columns(t: &str) -> &'static [&'static str] {
    match t {
        "a" => &["id", "x", "y", "z", "w", "rowid"],
        "b" => &["id", "x", "y", "z", "w"],
        "c" => &["p", "q", "r", "s", "rowid"],
        "d" => &["id", "x", "y", "z"],
        _ => &["k", "v", "rowid"],
    }
}

fn constant(r: &mut Rng) -> String {
    match r.below(8) {
        0 => format!("'v{}'", r.below(6)),
        1 => format!("'{}'", r.below(8)),
        2 => format!("{}.5", r.below(8)),
        3 => "NULL".into(),
        _ => r.below(9).to_string(),
    }
}

fn gen_query(r: &mut Rng) -> String {
    gen_query_shape(r, false)
}

/// Joins that also carry `IN` lists and `OR` terms (OR-to-IN conversion,
/// multi-index OR scans, combined disjuncts).
fn gen_query_wide(r: &mut Rng) -> String {
    gen_query_shape(r, true)
}

fn gen_query_shape(r: &mut Rng, wide: bool) -> String {
    let names = ["a", "b", "c", "d", "e"];
    let n = 2 + r.below(3);
    let mut tabs: Vec<(String, String)> = Vec::new(); // (table, alias)
    for i in 0..n {
        let t = r.pick(&names).to_string();
        tabs.push((t, format!("t{i}")));
    }
    let col = |r: &mut Rng, i: usize, tabs: &[(String, String)]| -> String {
        let (t, al) = &tabs[i];
        format!("{al}.{}", r.pick(columns(t)))
    };
    // Join edges: connect each table to an earlier one (sometimes not at all).
    let mut terms: Vec<(usize, String)> = Vec::new(); // (attach-to table, term)
    for i in 1..n {
        if r.below(8) == 0 {
            continue;
        }
        let j = r.below(i);
        let lhs = col(r, i, &tabs);
        let rhs = col(r, j, &tabs);
        let term = match r.below(if wide { 13 } else { 10 }) {
            10 => format!("({lhs} = {rhs} OR {lhs} = {})", constant(r)),
            11 => {
                let other = col(r, i, &tabs);
                format!("({lhs} = {rhs} OR {other} < {rhs})")
            }
            12 => format!("{lhs} IN ({rhs}, {}, {})", constant(r), constant(r)),
            0 => format!("{lhs} < {rhs}"),
            1 => format!("+{lhs} = {rhs}"),
            2 => format!("{lhs} = {rhs} + 1"),
            3 => format!("{rhs} >= {lhs}"),
            _ => {
                if r.below(2) == 0 {
                    format!("{lhs} = {rhs}")
                } else {
                    format!("{rhs} = {lhs}")
                }
            }
        };
        terms.push((i, term));
    }
    // Local filters.
    for _ in 0..r.below(3) {
        let i = r.below(n);
        let c = col(r, i, &tabs);
        let k = constant(r);
        let term = match r.below(if wide { 11 } else { 7 }) {
            7 => format!("{c} IN ({k}, {}, {})", constant(r), constant(r)),
            8 => format!("({c} = {k} OR {c} > {})", constant(r)),
            9 => {
                let j = r.below(n);
                let d = col(r, j, &tabs);
                format!("({c} = {k} OR {d} = {})", constant(r))
            }
            10 => format!("({c} < {k} OR {c} = {k})"),
            0 => format!("{c} > {k}"),
            1 => format!("{c} <= {k}"),
            2 => format!("{c} BETWEEN {k} AND {}", constant(r)),
            3 => format!("{k} = {c}"),
            4 => format!("{c} IS NOT NULL"),
            _ => format!("{c} = {k}"),
        };
        terms.push((i, term));
    }
    let comma = r.below(2) == 0;
    let mut sql = String::from("SELECT ");
    sql.push_str(
        match r.below(6) {
            0 => "*".to_string(),
            1 => "count(*), sum(t0.rowid)".to_string(),
            _ => {
                let k = 1 + r.below(3);
                (0..k)
                    .map(|_| {
                        let i = r.below(n);
                        col(r, i, &tabs)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        }
        .as_str(),
    );
    sql.push_str(" FROM ");
    let mut where_terms: Vec<String> = Vec::new();
    for (i, (t, al)) in tabs.iter().enumerate() {
        if i == 0 {
            sql.push_str(&format!("{t} AS {al}"));
            continue;
        }
        if comma {
            sql.push_str(&format!(", {t} AS {al}"));
        } else {
            let on: Vec<&String> = terms
                .iter()
                .filter(|(k, _)| *k == i)
                .map(|(_, s)| s)
                .collect();
            if on.is_empty() {
                sql.push_str(&format!(" JOIN {t} AS {al}"));
            } else {
                sql.push_str(&format!(
                    " JOIN {t} AS {al} ON {}",
                    on.iter()
                        .map(|s| s.as_str())
                        .collect::<Vec<_>>()
                        .join(" AND ")
                ));
            }
        }
    }
    for (i, s) in &terms {
        if comma || *i == 0 {
            where_terms.push(s.clone());
        }
    }
    if !where_terms.is_empty() {
        sql.push_str(" WHERE ");
        sql.push_str(&where_terms.join(" AND "));
    }
    if r.below(5) == 0 {
        sql.push_str(&format!(" LIMIT {}", r.below(7)));
        if r.below(2) == 0 {
            sql.push_str(&format!(" OFFSET {}", r.below(4)));
        }
    }
    sql
}

fn render(result: &graphitesql::QueryResult) -> String {
    let mut lines = Vec::new();
    for row in &result.rows {
        let cells: Vec<String> = row
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                Value::Integer(i) => i.to_string(),
                Value::Text(s) => String::from(s.as_str()),
                Value::Real(r) => graphitesql::exec::eval::format_real(*r),
                Value::Blob(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
            })
            .collect();
        lines.push(cells.join("|"));
    }
    lines.join("\n")
}

/// A correlated scalar / `EXISTS` subquery over one table, inside a
/// one-table outer query.
fn gen_correlated(r: &mut Rng) -> String {
    gen_correlated_shape(r, false)
}

/// Correlated subqueries including the shapes the planner historically
/// declined: a join inside the subquery, the same outer column in two
/// terms, an outer column against the NOCASE `b.y`, and `IN` / `OR` terms.
fn gen_correlated_wide(r: &mut Rng) -> String {
    gen_correlated_shape(r, true)
}

fn gen_correlated_shape(r: &mut Rng, wide: bool) -> String {
    let names = ["a", "b", "c", "d", "e"];
    let outer = r.pick(&names).to_string();
    let ocol = |r: &mut Rng| format!("t0.{}", r.pick(columns(&outer)));
    let n_in = if wide { 1 + r.below(2) } else { 1 };
    let inner: Vec<String> = (0..n_in).map(|_| r.pick(&names).to_string()).collect();
    let icol = |r: &mut Rng, i: usize| format!("u{i}.{}", r.pick(columns(&inner[i])));
    let mut terms: Vec<String> = Vec::new();
    // The correlation.
    let mut outer_used: Vec<String> = Vec::new();
    for _ in 0..1 + r.below(2) {
        let i = r.below(n_in);
        let (a, b) = (icol(r, i), ocol(r));
        if !wide && (outer_used.contains(&b) || (inner[i] == "b" && a.ends_with(".y"))) {
            continue;
        }
        outer_used.push(b.clone());
        let n_shapes = if wide { 13 } else { 9 };
        terms.push(match r.below(n_shapes) {
            0 => format!("{a} < {b}"),
            1 => format!("{a} BETWEEN {b} AND {b} + 2"),
            2 => format!("{a} = {b} + 0"),
            3 => format!("5 + {a} = {b}"),
            4 => format!("{b} >= {a}"),
            9 => format!("{a} IN ({b}, {}, {})", constant(r), constant(r)),
            10 => format!("({a} = {b} OR {a} = {})", constant(r)),
            11 => {
                let c = icol(r, i);
                format!("({a} = {b} OR {c} > {b})")
            }
            12 => format!("{a} IN ({b})"),
            _ => format!("{a} = {b}"),
        });
    }
    if n_in == 2 && r.below(6) != 0 {
        let (a, b) = (icol(r, 1), icol(r, 0));
        terms.push(format!("{a} = {b}"));
    }
    for _ in 0..r.below(2) {
        let i = r.below(n_in);
        let c = icol(r, i);
        let k = constant(r);
        let n_shapes = if wide { 5 } else { 3 };
        terms.push(match r.below(n_shapes) {
            0 => format!("{c} > {k}"),
            1 => format!("{c} IS NOT NULL"),
            3 => format!("{c} IN ({k}, {})", constant(r)),
            4 => format!("({c} = {k} OR {c} < {})", constant(r)),
            _ => format!("{c} = {k}"),
        });
    }
    if terms.is_empty() {
        terms.push("1".into());
    }
    let from: Vec<String> = inner
        .iter()
        .enumerate()
        .map(|(i, t)| format!("{t} AS u{i}"))
        .collect();
    let body = |r: &mut Rng, what: String| {
        let mut q = format!(
            "SELECT {what} FROM {} WHERE {}",
            from.join(", "),
            terms.join(" AND ")
        );
        if r.below(6) == 0 {
            q.push_str(" LIMIT 1");
        }
        q
    };
    let shown = ocol(r);
    // The outer query's own order is not what is under test.
    let q = match r.below(4) {
        0 => {
            let sub = body(r, "1".into());
            let not = if r.below(3) == 0 { "NOT " } else { "" };
            format!("SELECT {shown} FROM {outer} AS t0 WHERE {not}EXISTS ({sub})")
        }
        1 => {
            let sub = body(r, "count(*)".into());
            format!("SELECT {shown}, ({sub}) FROM {outer} AS t0")
        }
        _ => {
            let i = r.below(n_in);
            let what = icol(r, i);
            let sub = body(r, what);
            format!("SELECT {shown}, ({sub}) FROM {outer} AS t0")
        }
    };
    format!("{q} ORDER BY t0.rowid")
}

#[test]
fn join_order_matches_sqlite3() {
    run_corpus(gen_query, 0x1234_5678_9abc_def1, 700, "joins");
}

#[test]
fn join_order_wide_shapes_match_sqlite3() {
    run_corpus(gen_query_wide, 0x7a3c_5e1d_0b92_f468, 700, "wide joins");
}

#[test]
fn correlated_subqueries_match_sqlite3() {
    run_corpus(
        gen_correlated,
        0x0f1e_2d3c_4b5a_6978,
        500,
        "correlated subqueries",
    );
}

#[test]
fn correlated_subquery_wide_shapes_match_sqlite3() {
    run_corpus(
        gen_correlated_wide,
        0x5eed_c044_e1a7_ed00,
        500,
        "wide correlated subqueries",
    );
}

/// Diff `n` generated queries against the `sqlite3` CLI.
fn run_corpus(make: fn(&mut Rng) -> String, default_seed: u64, default_n: usize, what: &str) {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let mut gdb = Connection::open_memory().unwrap();
    for stmt in SETUP.split(';') {
        if !stmt.trim().is_empty() {
            gdb.execute(stmt).unwrap();
        }
    }
    let ins = inserts();
    for s in &ins {
        gdb.execute(s).unwrap();
    }

    // `JOIN_PLAN_SEED` / `JOIN_PLAN_N` widen the corpus for local stress runs.
    let seed = std::env::var("JOIN_PLAN_SEED")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_seed);
    let n = std::env::var("JOIN_PLAN_N")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(default_n);
    let mut rng = Rng(seed);
    let queries: Vec<String> = (0..n).map(|_| make(&mut rng)).collect();

    // One sqlite3 run: setup, then every query separated by a marker line.
    const MARK: &str = "#####";
    let mut script = String::from(SETUP);
    for s in &ins {
        script.push_str(s);
        script.push_str(";\n");
    }
    for q in &queries {
        script.push_str(&format!(".print {MARK}\n{q};\n"));
    }
    script.push_str(&format!(".print {MARK}\n"));
    if let Ok(p) = std::env::var("GJ_SCRIPT") {
        std::fs::write(p, &script).unwrap();
    }
    let mut child = Command::new("sqlite3")
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Feed stdin from a thread: sqlite3's output would otherwise fill the
    // stdout pipe while we are still writing.
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || stdin.write_all(script.as_bytes()));
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let mut chunks: Vec<&str> = stdout.split(&format!("{MARK}\n")).collect();
    chunks.remove(0);
    assert_eq!(
        chunks.len(),
        queries.len() + 1,
        "sqlite3 stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut failures = Vec::new();
    for (q, want) in queries.iter().zip(chunks) {
        let want = want.trim_end();
        match gdb.query(q) {
            Ok(r) => {
                let got = render(&r);
                if got.trim_end() != want {
                    let mut a: Vec<&str> = want.lines().collect();
                    let mut b: Vec<&str> = got.lines().collect();
                    a.sort_unstable();
                    b.sort_unstable();
                    let kind = if a == b { "ORDER" } else { "CONTENT" };
                    let cut = |s: &str| s.chars().take(300).collect::<String>();
                    failures.push(format!(
                        "[{kind}] SQL: {q}\n  sqlite:   {:?}\n  graphite: {:?}",
                        cut(want),
                        cut(&got)
                    ));
                }
            }
            Err(e) => failures.push(format!("SQL: {q}\n  graphite error: {e}")),
        }
    }
    if !failures.is_empty() {
        let shown: Vec<String> = failures.iter().take(60).cloned().collect();
        let content = failures
            .iter()
            .filter(|f| f.starts_with("[CONTENT]"))
            .count();
        panic!(
            "{} of {} {what} diverged from sqlite3 ({content} in content):\n{}",
            failures.len(),
            queries.len(),
            shown.join("\n")
        );
    }
}

/// A join whose selective constraint is a bound parameter on the second
/// table is planned (driven from that table, seeking the other) exactly as
/// with a literal, on both engines: the same rows as the literal form, which
/// matches `sqlite3`, and no full scan per row.
#[test]
fn bound_parameter_join_is_planned() {
    let mut db = Connection::open_memory().unwrap();
    db.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, c TEXT)")
        .unwrap();
    db.execute("CREATE TABLE u(id INTEGER PRIMARY KEY, t_a INT)")
        .unwrap();
    db.execute("CREATE INDEX t_a ON t(a)").unwrap();
    db.execute("BEGIN").unwrap();
    for i in 1..=3000 {
        db.execute(&format!("INSERT INTO t VALUES({i},{},'c{i}')", i % 500))
            .unwrap();
        db.execute(&format!("INSERT INTO u VALUES({i},{})", (i * 7) % 500))
            .unwrap();
    }
    db.execute("COMMIT").unwrap();
    let params = graphitesql::exec::eval::Params {
        positional: vec![Value::Integer(1234)],
        named: Vec::new(),
    };
    let have_cli = Command::new("sqlite3").arg("--version").output().is_ok();
    for sql in [
        "SELECT t.c FROM u JOIN t ON t.a=u.t_a WHERE u.id=?1",
        "SELECT t.c FROM t JOIN u ON t.a=u.t_a WHERE u.id=?1",
        "SELECT t.c FROM t, u WHERE t.a=u.t_a AND u.id=?1",
    ] {
        let lit = sql.replace("?1", "1234");
        for vdbe in [false, true] {
            db.set_use_vdbe(vdbe);
            let start = std::time::Instant::now();
            let bound = render(&db.query_params(sql, &params).unwrap());
            // Scanning a 3000-row table per outer row would take far longer.
            assert!(
                start.elapsed() < std::time::Duration::from_millis(500),
                "{sql}: the bound parameter defeated the seek"
            );
            assert_eq!(bound, render(&db.query(&lit).unwrap()), "{sql}");
        }
        db.set_use_vdbe(false);
        if !have_cli {
            continue;
        }
        let script = format!(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, c TEXT);
             CREATE TABLE u(id INTEGER PRIMARY KEY, t_a INT);
             CREATE INDEX t_a ON t(a);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
             INSERT INTO t SELECT i, i%500, 'c'||i FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<3000)
             INSERT INTO u SELECT i, (i*7)%500 FROM n;
             {lit};\n"
        );
        let mut child = Command::new("sqlite3")
            .arg(":memory:")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(script.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(
            render(&db.query(&lit).unwrap()).trim_end(),
            String::from_utf8_lossy(&out.stdout).trim_end(),
            "{lit}"
        );
    }
}
