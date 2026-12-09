//! A `FROM` reference naming an in-scope CTE (the CTE's name or alias is the row
//! qualifier; an explicit `WITH name(cols…)` list renames the body's columns). The
//! per-column affinity AND collation are resolved through the body — a
//! constant/`VALUES` body carries none (BINARY), otherwise both flow through, so
//! a CTE column referencing a `COLLATE NOCASE`/`RTRIM` base column dedups/groups
//! under that collation (the same as a base-table column).
//!
//! Bodies reading sibling CTEs (one or more levels deep) are covered too (see
//! `vdbe_cte_sibling.rs` for the full matrix). Checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES\n\
      (1,'x',10),(1,'y',20),\n\
      (2,'z',5),(2,'w',7),\n\
      (3,'q',100);\n\
    CREATE TABLE tc(u TEXT COLLATE NOCASE, r TEXT COLLATE RTRIM, k INTEGER);\n\
    INSERT INTO tc VALUES\n\
      ('A','p ',1),('a','p',2),('B','q',3),('a','p  ',4);\n";

// Each query references a CTE in its FROM clause. ORDER BY keys are deterministic
// so row order is stable for a direct comparison.
const QUERIES: &[&str] = &[
    // Plain projection over a single-table CTE.
    "WITH c AS (SELECT g, n FROM t) SELECT * FROM c ORDER BY g, n",
    // Aggregate/GROUP BY over the materialized CTE.
    "WITH c AS (SELECT g, n FROM t) SELECT g, sum(n) FROM c GROUP BY g ORDER BY g",
    // A constant VALUES body.
    "WITH c AS (VALUES (1),(2),(3)) SELECT column1 FROM c ORDER BY column1 DESC",
    // Explicit column-rename list applied to the body's columns.
    "WITH c(x,y) AS (SELECT g, n FROM t) SELECT x, y FROM c WHERE x > 1 ORDER BY y",
    // A WHERE inside the CTE body, ORDER BY in the outer query.
    "WITH c AS (SELECT g FROM t WHERE n > 5) SELECT * FROM c ORDER BY g",
    // The CTE reference carries its own alias.
    "WITH c AS (SELECT g, n FROM t) SELECT n FROM c AS c2 WHERE n > 5 ORDER BY n",
    // Outer projection computes over CTE columns.
    "WITH c AS (SELECT g, n FROM t) SELECT g, n * 2 FROM c ORDER BY g, n",
    // A CTE column inherits its base column's COLLATE, so a DISTINCT / GROUP BY /
    // aggregate over it dedups under that collation — the same as a base-table
    // column (`vdbe_group_collate`).
    "WITH c AS (SELECT u FROM tc) SELECT DISTINCT u FROM c ORDER BY u",
    "WITH c AS (SELECT r FROM tc) SELECT r, count(*) FROM c GROUP BY r ORDER BY r",
    "WITH c AS (SELECT u, r FROM tc) SELECT count(DISTINCT u), count(DISTINCT r) FROM c",
    "WITH c AS (SELECT u FROM tc) SELECT u, count(*) FROM c GROUP BY u HAVING count(*) > 1 ORDER BY u",
    // An explicit COLLATE on the projection still overrides the inherited one.
    "WITH c AS (SELECT u FROM tc) SELECT DISTINCT u COLLATE BINARY FROM c ORDER BY 1",
    // A sibling CTE carries the inherited collation through the chain.
    "WITH a AS (SELECT u FROM tc), b AS (SELECT u FROM a) SELECT DISTINCT u FROM b ORDER BY u",
    // Single-level and two-level sibling chains.
    "WITH a AS (SELECT g FROM t), b AS (SELECT g FROM a) SELECT * FROM b",
    "WITH a AS (SELECT g FROM t), b AS (SELECT g FROM a), d AS (SELECT g FROM b) \
     SELECT * FROM d",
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
fn cte_source_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = conn();
    for q in QUERIES {
        let got: Vec<Vec<String>> = c
            .query(q)
            .unwrap_or_else(|e| panic!("{q}: {e}"))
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
