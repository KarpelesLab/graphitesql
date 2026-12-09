//! A bare (non-grouped) column in a plain `GROUP BY` projection. SQLite emits,
//! for such a column, the value from the row that first creates each group — a
//! "representative".
//!
//! With *exactly one* `min()`/`max()` aggregate, SQLite instead pulls bare
//! columns from that aggregate's extreme ("companion") row. More than one
//! `min()`/`max()` leaves the companion ambiguous (unspecified by SQLite), so
//! that shape is only checked to run.
//!
//! Results match sqlite3.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

// Plain (unindexed) columns: the grouping column `g` is scanned by rowid, so the
// first-seen row per group is the lowest-rowid row — matching sqlite's scan.
const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES\n\
      (1,'first-1',10),(1,'second-1',20),\n\
      (2,'first-2',5),(2,'second-2',7),(2,'third-2',9),\n\
      (3,'only-3',100);\n";

// No `ORDER BY`: the sqlite comparison sorts both sides to stay
// order-insensitive.
const QUERIES: &[&str] = &[
    // Bare representative column plus an aggregate.
    "SELECT a, count(*) FROM t GROUP BY g",
    // Grouping key, representative, and aggregate together.
    "SELECT g, a, count(*) FROM t GROUP BY g",
    // Two representatives (a and n) alongside an aggregate over n.
    "SELECT a, n, sum(n) FROM t GROUP BY g",
    // Representative only — no aggregate in the projection.
    "SELECT a FROM t GROUP BY g",
    // Aggregate before the representative (output ordering).
    "SELECT count(*), a FROM t GROUP BY g",
];

// HAVING / ORDER BY / LIMIT. ORDER BY keys are deterministic (the grouping key,
// or a unique value) so the sqlite comparison has a stable order.
const GENERAL_QUERIES: &[&str] = &[
    // Representative + ORDER BY the grouping key.
    "SELECT a, count(*) FROM t GROUP BY g ORDER BY g",
    // Representative with HAVING and a deterministic ORDER BY.
    "SELECT a, count(*) AS c FROM t GROUP BY g HAVING count(*) >= 1 ORDER BY g",
    // Representative + ORDER BY + LIMIT/OFFSET.
    "SELECT a, count(*) FROM t GROUP BY g ORDER BY g LIMIT 2 OFFSET 1",
    // A bare column inside a scalar function in the projection.
    "SELECT upper(a), count(*) FROM t GROUP BY g ORDER BY g",
    // Two representatives (a and n) plus an aggregate, with ORDER BY.
    "SELECT a, n, sum(n) FROM t GROUP BY g ORDER BY g",
    // ORDER BY references the representative column itself.
    "SELECT g, count(*) FROM t GROUP BY g ORDER BY a DESC",
];

// Exactly one min()/max() aggregate: a bare column takes its value from that
// aggregate's extreme ("companion") row, not the first-seen row. Each group here
// has a unique extreme, so the companion row is unambiguous. With and without
// HAVING/ORDER BY.
const COMPANION_QUERIES: &[&str] = &[
    // Bare column tracks max() / min().
    "SELECT a, max(n) FROM t GROUP BY g",
    "SELECT a, min(n) FROM t GROUP BY g",
    // Grouping key, representative, and the governing aggregate together.
    "SELECT g, a, max(n) FROM t GROUP BY g",
    // The bare column is the aggregate's own argument: it equals the extreme.
    "SELECT a, n, max(n) FROM t GROUP BY g",
    // A second, non-min/max aggregate alongside the governing one.
    "SELECT a, max(n), count(*) FROM t GROUP BY g",
    // Companion + ORDER BY / HAVING.
    "SELECT max(n), a FROM t GROUP BY g ORDER BY g",
    "SELECT a, min(n) AS m FROM t GROUP BY g HAVING m > 0 ORDER BY g",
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

/// Rows from the `sqlite3` CLI for `q` after running `setup`, sorted (GROUP BY
/// row order is engine-defined and an ORDER BY tie is unspecified).
fn sqlite3_sorted(setup: &str, q: &str) -> Vec<Vec<String>> {
    let out = Command::new("sqlite3")
        .arg(":memory:")
        .arg("-ascii")
        .arg(format!("{setup}{q};"))
        .output()
        .unwrap();
    assert!(out.status.success(), "sqlite3 failed on {q}");
    let text = String::from_utf8(out.stdout).unwrap();
    let mut want: Vec<Vec<String>> = text
        .split('\u{1e}')
        .filter(|r| !r.is_empty())
        .map(|r| r.split('\u{1f}').map(|f| f.to_string()).collect())
        .collect();
    want.sort();
    want
}

/// Graphite's rows for `q`, rendered and sorted like [`sqlite3_sorted`].
fn graphite_sorted(c: &Connection, q: &str) -> Vec<Vec<String>> {
    let mut got: Vec<Vec<String>> = c
        .query(q)
        .unwrap()
        .rows
        .iter()
        .map(|r| r.iter().map(render).collect())
        .collect();
    got.sort();
    got
}

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

#[test]
fn group_bare_column_over_join_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // A non-grouped bare column over a join takes the first-seen row too.
    let setup = "CREATE TABLE a(x INTEGER, av TEXT);\n\
                 CREATE TABLE b(p TEXT, bv INTEGER);\n\
                 INSERT INTO a VALUES (1,'a1'),(1,'a2'),(2,'a3');\n\
                 INSERT INTO b VALUES ('P',10),('Q',20);\n";
    let mut c = Connection::open_memory().unwrap();
    for s in setup.split(';') {
        if !s.trim().is_empty() {
            c.execute(s).unwrap();
        }
    }
    for q in [
        "SELECT a.x, b.p FROM a, b GROUP BY a.x",
        "SELECT a.x, av, count(*) FROM a JOIN b GROUP BY a.x",
    ] {
        assert_eq!(
            graphite_sorted(&c, q),
            sqlite3_sorted(setup, q),
            "graphite vs sqlite3 diverged on {q}"
        );
    }
}

#[test]
fn group_bare_column_multiple_min_max_runs() {
    let c = conn();
    // More than one min()/max() makes the companion row ambiguous (SQLite leaves
    // it unspecified), so only check that the query runs with one row per group.
    for q in [
        "SELECT a, max(n), min(n) FROM t GROUP BY g",
        "SELECT a, max(n), min(n) FROM t GROUP BY g ORDER BY g",
    ] {
        let rows = c
            .query(q)
            .unwrap_or_else(|e| panic!("{q} failed: {e}"))
            .rows;
        assert_eq!(rows.len(), 3, "one row per group expected for {q}");
    }
}

#[test]
fn group_bare_column_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = conn();
    for q in QUERIES
        .iter()
        .chain(GENERAL_QUERIES)
        .chain(COMPANION_QUERIES)
    {
        assert_eq!(
            graphite_sorted(&c, q),
            sqlite3_sorted(SETUP, q),
            "graphite vs sqlite3 diverged on {q}"
        );
    }
}
