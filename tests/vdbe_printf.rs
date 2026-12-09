//! `printf(fmt, ...)` (and its alias `format`) is pure string formatting over
//! the argument *values* — it reads no row or connection state. Results match
//! the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

// `a` is a plain (unindexed) integer, so `ORDER BY a` goes through the sorter.
const SETUP: &str = "\
    CREATE TABLE t(a INTEGER, s TEXT, r REAL);\n\
    INSERT INTO t VALUES\n\
      (1,'one',1.5),(2,'two',2.25),(3,'three',-3.0),(4,NULL,4.0);\n";

const QUERIES: &[&str] = &[
    // Integer + string substitution.
    "SELECT a, printf('%d-%s', a, s) FROM t ORDER BY a",
    // The `format` alias.
    "SELECT a, format('[%5d]', a) FROM t ORDER BY a",
    // Width / precision on a float, plus a literal percent.
    "SELECT a, printf('%.2f%%', r) FROM t ORDER BY a",
    // Zero-padding and a hex conversion.
    "SELECT a, printf('%03d/%x', a, a) FROM t ORDER BY a",
    // Single-argument form (format string only, no conversions).
    "SELECT printf('plain') FROM t ORDER BY a",
    // A NULL argument substituted via %s.
    "SELECT a, printf('s=%s', s) FROM t ORDER BY a",
    // In a WHERE predicate.
    "SELECT a FROM t WHERE printf('%d', a) = '2' ORDER BY a",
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

/// graphite's rows for `q` equal sqlite3's (rendered as text).
fn assert_matches_sqlite3(c: &Connection, q: &str) {
    let got: Vec<Vec<String>> = c
        .query(q)
        .unwrap_or_else(|e| panic!("graphite failed on {q}: {e}"))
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
fn printf_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = conn();
    for q in QUERIES {
        assert_matches_sqlite3(&c, q);
    }
}
