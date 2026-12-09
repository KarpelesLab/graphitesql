//! Two-argument `group_concat(x, sep)` and its standard-SQL alias
//! `string_agg(x, sep)`: the values are joined with the given separator
//! instead of the default `,` — a literal, an empty string, or a per-row
//! (column) separator. A `DISTINCT` two-argument call is an error, as in
//! SQLite. Results are checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, s TEXT);\n\
    INSERT INTO t VALUES\n\
      (1,'a'),(1,'b'),(1,'c'),(2,'x'),(2,'y'),(3,'solo'),(3,NULL);\n";

const QUERIES: &[&str] = &[
    // Bare aggregate with an explicit separator.
    "SELECT group_concat(s, '-') FROM t",
    // The `string_agg` alias (separator mandatory).
    "SELECT string_agg(s, ', ') FROM t",
    // A multi-character separator.
    "SELECT group_concat(s, ' :: ') FROM t",
    // Grouped: one concatenation per group, custom separator.
    "SELECT g, group_concat(s, '|') FROM t GROUP BY g ORDER BY g",
    // Grouped via the alias.
    "SELECT g, string_agg(s, '/') FROM t GROUP BY g ORDER BY g",
    // Default separator still works (one-argument form, unchanged).
    "SELECT group_concat(s) FROM t",
    // Ordered group_concat with a custom separator.
    "SELECT group_concat(s, '-' ORDER BY s DESC) FROM t WHERE g = 1",
    // An empty-string separator.
    "SELECT group_concat(s, '') FROM t WHERE g = 2",
    // A non-constant (column) separator, evaluated per row.
    "SELECT group_concat(s, s) FROM t",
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
fn group_concat_sep_distinct_is_an_error() {
    let c = conn();
    // DISTINCT with a second (separator) argument is rejected, as sqlite3 does
    // ("DISTINCT aggregates must have exactly one argument").
    let distinct = "SELECT group_concat(DISTINCT s, '-') FROM t";
    let err = c.query(distinct).expect_err(distinct);
    assert!(
        err.to_string()
            .contains("DISTINCT aggregates must have exactly one argument"),
        "unexpected error for {distinct}: {err}"
    );
}

#[test]
fn group_concat_sep_matches_sqlite3() {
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
