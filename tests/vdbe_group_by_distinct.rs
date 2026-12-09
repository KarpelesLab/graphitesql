//! `SELECT DISTINCT … GROUP BY …`. Grouping produces one row per group;
//! `DISTINCT` then dedups those output rows — dedup precedes ordering and the
//! row counters, matching SQLite (dedup-then-sort-then-limit).
//!
//! Dedup honours each output column's collation, so a declared-NOCASE grouped
//! column and an explicit projection `COLLATE` both work. A bare aggregate (no
//! GROUP BY) with DISTINCT and an explicit `COLLATE` yields one row, so DISTINCT
//! is a no-op there (see `bare_aggregate_distinct_collation_matches_sqlite3`).
//!
//! Every query is checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES\n\
      (1,'x',10),(1,'y',20),\n\
      (2,'z',5),(2,'w',7),\n\
      (3,'q',100);\n";

// Each query groups, then dedups the grouped output. The grouped counts/keys
// collide across groups so `DISTINCT` actually removes rows.
const QUERIES: &[&str] = &[
    // Aggregate output that repeats across groups (counts 2,2,1 -> 1,2).
    "SELECT DISTINCT count(*) FROM t GROUP BY g ORDER BY 1",
    // Computed key collapsing two source values into one group, then deduped.
    "SELECT DISTINCT g/2 FROM t GROUP BY g/2 ORDER BY 1",
    // No ORDER BY: group emission is key-sorted, dedup keeps the first (2, then 1).
    "SELECT DISTINCT count(*) FROM t GROUP BY g",
    // Multi-column distinct row.
    "SELECT DISTINCT g%2, count(*) FROM t GROUP BY g ORDER BY 1, 2",
    // DISTINCT then LIMIT (dedup precedes the counter): maxes 20,7,100 -> 7,20.
    "SELECT DISTINCT max(n) FROM t GROUP BY g ORDER BY 1 LIMIT 2",
    // DISTINCT with HAVING.
    "SELECT DISTINCT count(*) FROM t GROUP BY g HAVING count(*) >= 1 ORDER BY 1",
    // DISTINCT over a computed key with an aggregate alongside.
    "SELECT DISTINCT n%2, count(*) FROM t GROUP BY n%2 ORDER BY 1",
    // An explicit `COLLATE NOCASE` on a DISTINCT output column dedups under NOCASE
    // via the grouped dedup's resolved collations.
    "SELECT DISTINCT a COLLATE NOCASE FROM t GROUP BY g ORDER BY 1",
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

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Run `q` on graphite and on the sqlite3 CLI (both over `SETUP`) and assert
/// the rendered rows agree.
fn check(c: &Connection, q: &str) {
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

#[test]
fn bare_aggregate_distinct_collation_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    // A *bare aggregate* (no GROUP BY) yields exactly one output row, so DISTINCT is
    // a no-op there — its explicit `COLLATE` (which would only affect a dedup that
    // never removes anything) is irrelevant.
    check(&conn(), "SELECT DISTINCT max(a) COLLATE NOCASE FROM t");
}

#[test]
fn grouped_distinct_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = conn();
    for q in QUERIES {
        check(&c, q);
    }
}
