//! A `FROM`-less `SELECT` yields at most one row, so any `ORDER BY` whose terms
//! resolve is a no-op — there is nothing to sort. The order key is still
//! compiled (so it must type-check and its column/alias refs must resolve), then
//! discarded. Positional ordinals (`ORDER BY 2`) and output-alias references are
//! covered too. Results are checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

/// Expression order keys: the key resolves and is a no-op.
const EXPR_QUERIES: &[&str] = &[
    "SELECT 7 ORDER BY abs(-1)",
    "SELECT 7 ORDER BY 1 + 1", // an expression, not a bare ordinal
    "SELECT 7 ORDER BY 'x'",   // a constant string key
    "SELECT 9 ORDER BY abs(-1) DESC",
    "SELECT 5 WHERE 1 ORDER BY 2 + 3",
    "SELECT 5 WHERE 0 ORDER BY 1 + 1", // predicate drops the row first
    "SELECT 3 ORDER BY 1 + 1 LIMIT 1",
    "SELECT DISTINCT 4 ORDER BY 'k'",
    "SELECT 1, 'a', 2.5 ORDER BY abs(-2), 1 + 0", // multi-key, both no-op exprs
];

/// Positional ordinals and output-alias references.
const POSITIONAL_QUERIES: &[&str] = &[
    "SELECT 1 ORDER BY 1",      // positional ordinal
    "SELECT 1, 2 ORDER BY 2",   // positional ordinal in range
    "SELECT 1 ORDER BY 1 DESC", // positional with direction
    "SELECT 1 AS a ORDER BY a", // output-alias ref
];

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
fn fromless_order_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = Connection::open_memory().unwrap();
    for q in EXPR_QUERIES.iter().chain(POSITIONAL_QUERIES) {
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
            .arg(format!("{q};"))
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
