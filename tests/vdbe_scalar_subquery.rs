//! An uncorrelated, FROM-less scalar subquery `(SELECT <e> [WHERE <p>])` yields
//! its single column's value for the one rowless row, or NULL when a `WHERE`
//! predicate filters that row out. Aggregate projections and `ORDER BY`/`LIMIT`
//! bodies are covered too. Results are checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

/// Plain FROM-less scalar subqueries.
const SIMPLE_QUERIES: &[&str] = &[
    "SELECT (SELECT 5)",
    "SELECT (SELECT 5) + 1",
    "SELECT (SELECT 'a' || 'b')",
    "SELECT (SELECT 5 WHERE 1)",     // predicate true → the value
    "SELECT (SELECT 5 WHERE 0)",     // predicate false → NULL
    "SELECT (SELECT 3 WHERE 1 > 2)", // predicate false → NULL
    "SELECT (SELECT 5 WHERE 0) IS NULL",
    "SELECT coalesce((SELECT 9 WHERE 0), 7)", // NULL subquery feeds coalesce
    "SELECT (SELECT 5) * (SELECT 2)",         // two subqueries in one expr
    "SELECT (SELECT NULL)",
    "SELECT (SELECT (SELECT 4))",         // nested scalar subquery
    "SELECT (SELECT abs(-3) WHERE 1)",    // a function inside the subquery
    "SELECT (SELECT 1) WHERE (SELECT 1)", // subquery in the outer WHERE too
];

/// Aggregate / LIMIT / ORDER BY subquery bodies.
const OTHER_QUERIES: &[&str] = &[
    "SELECT (SELECT max(5))",       // aggregate projection
    "SELECT (SELECT 5 LIMIT 1)",    // explicit LIMIT
    "SELECT (SELECT 5 ORDER BY 1)", // ORDER BY (positional)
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
fn scalar_subquery_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = Connection::open_memory().unwrap();
    for q in SIMPLE_QUERIES.iter().chain(OTHER_QUERIES) {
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
        // sqlite's `-ascii` mode *terminates* each row with 0x1e (and each field
        // with 0x1f), so an empty stdout is zero rows while a single `0x1e` is one
        // row whose only field is empty (a NULL). Strip the trailing terminator,
        // then split — never `filter` empties, or an all-NULL row vanishes.
        let want: Vec<Vec<String>> = if text.is_empty() {
            Vec::new()
        } else {
            text.strip_suffix('\u{1e}')
                .unwrap_or(&text)
                .split('\u{1e}')
                .map(|r| r.split('\u{1f}').map(|f| f.to_string()).collect())
                .collect()
        };
        assert_eq!(got, want, "graphite vs sqlite3 diverged on {q}");
    }
}
