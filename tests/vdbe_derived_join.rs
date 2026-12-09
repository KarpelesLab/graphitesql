//! A derived table (`FROM (SELECT …) alias`) whose body is a join. Each output
//! column's `(affinity, collation)` is resolved across the join's sources — so
//! an affinity-sensitive outer `WHERE` / `ORDER BY` over the derived column
//! matches sqlite (a numeric base column keeps NUMERIC affinity, not the BLOB
//! default).
//!
//! A body carrying a *non-BINARY* collation column keeps that collation for
//! compare / GROUP / DISTINCT, exactly as a base-table column's does (see
//! `plain_join_body_with_collation_column`). NATURAL / USING join bodies (whose
//! shared column is coalesced) are covered too.
//!
//! Checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES (1,'x',10),(2,'y',20),(3,'z',30);\n\
    CREATE TABLE u(g INTEGER, m INTEGER);\n\
    INSERT INTO u VALUES (1,100),(2,200),(2,201);\n";

// Each query's FROM source is a derived table whose body is a plain join. ORDER BY
// (or a deterministic aggregate) pins the row order for a direct comparison.
const QUERIES: &[&str] = &[
    // Plain projection over an INNER-join body.
    "SELECT x.g, x.m FROM (SELECT t.g, u.m FROM t JOIN u ON t.g=u.g) x ORDER BY 1,2",
    // Affinity-sensitive outer WHERE: the derived `g` keeps INTEGER affinity, so a
    // text literal coerces numerically and matches (BLOB default would not).
    "SELECT x.g FROM (SELECT t.g, u.m FROM t JOIN u ON t.g=u.g) x WHERE x.g = '2' ORDER BY 1",
    // Affinity-sensitive ORDER BY: numeric affinity sorts numerically.
    "SELECT x.g FROM (SELECT t.g FROM t JOIN u ON t.g=u.g) x ORDER BY x.g",
    // Wildcard over the join body expands all sources' columns in declaration order.
    "SELECT * FROM (SELECT t.g, u.m FROM t JOIN u ON t.g=u.g) x ORDER BY 1,2",
    // A CROSS join body.
    "SELECT x.g, x.gg FROM (SELECT t.g, u.g AS gg FROM t CROSS JOIN u) x ORDER BY 1,2",
    // A comma (implicit cross) join body, counted.
    "SELECT count(*) FROM (SELECT t.g FROM t, u) x",
    // GROUP BY / aggregate over the join body.
    "SELECT x.g, sum(x.m) FROM (SELECT t.g, u.m FROM t JOIN u ON t.g=u.g) x \
     GROUP BY x.g ORDER BY 1",
    // A LEFT join body (null-padded rows flow through unchanged).
    "SELECT x.g, x.m FROM (SELECT t.g, u.m FROM t LEFT JOIN u ON t.g=u.g) x ORDER BY 1,2",
    // The outer query joins the derived join body to a base table.
    "SELECT x.g, t2.a FROM (SELECT t.g, u.m FROM t JOIN u ON t.g=u.g) x \
     JOIN t t2 ON t2.g = x.g ORDER BY 1, 2",
    // NATURAL / USING join bodies: the shared column is coalesced.
    "SELECT g FROM (SELECT g FROM t NATURAL JOIN u) x ORDER BY 1",
    "SELECT g FROM (SELECT g FROM t JOIN u USING(g)) x ORDER BY 1",
];

fn conn() -> Connection {
    let mut c = Connection::open_memory().unwrap();
    for stmt in SETUP.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c.execute(s).unwrap();
        }
    }
    c
}

fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Text(s) => String::from(s.as_str()),
        Value::Real(r) => graphitesql::func::ops::format_real(*r),
        Value::Blob(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
    }
}

#[test]
fn derived_join_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = conn();
    for q in QUERIES {
        let got: Vec<Vec<String>> = c
            .query(q)
            .unwrap()
            .rows
            .iter()
            .map(|r| r.iter().map(render).collect())
            .collect();
        let out = Command::new("sqlite3")
            .arg(":memory:")
            .arg("-ascii")
            .arg(format!("{SETUP}{q};"))
            .output()
            .unwrap();
        assert!(out.status.success(), "sqlite3 failed on {q}");
        let text = String::from_utf8(out.stdout).unwrap();
        let want: Vec<Vec<String>> = text
            .split('\u{1e}')
            .filter(|r| !r.is_empty())
            .map(|r| r.split('\u{1f}').map(|f| f.to_string()).collect())
            .collect();
        assert_eq!(got, want, "graphite vs sqlite3 diverged on {q}");
    }
}

#[test]
fn plain_join_body_with_collation_column() {
    let mut c = conn();
    c.execute("CREATE TABLE w(k TEXT COLLATE NOCASE, v INTEGER)")
        .unwrap();
    c.execute("INSERT INTO w VALUES ('A',1),('b',2)").unwrap();
    // A *plain* (explicit-ON, qualified-projection) join body resolves each output
    // column's origin, so its non-BINARY `k` column carries NOCASE through to the
    // collation-aware compare — `x.k='a'` matches 'A', exactly as SQLite does.
    let q = "SELECT x.k FROM (SELECT w.k, t.g FROM w JOIN t ON w.v=t.g) x WHERE x.k='a'";
    let got = c
        .query(q)
        .unwrap_or_else(|e| panic!("expected graphite to run {q}: {e}"));
    assert_eq!(got.rows, vec![vec![Value::Text("A".into())]]);
}
