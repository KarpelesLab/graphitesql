//! `text LIKE pattern ESCAPE c` desugars to the three-argument SQLite function
//! `like(pattern, text, c)`, which applies the escape character and rejects a
//! non-single-character escape. Results match the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

// `a` is a plain (unindexed) integer so `ORDER BY a` is served by a sorter
// rather than an index/rowid scan.
const SETUP: &str = "\
    CREATE TABLE t(a INTEGER, s TEXT);\n\
    INSERT INTO t VALUES\n\
      (1,'100%'),(2,'1000'),(3,'a_b'),(4,'axb'),(5,'a\\b'),\n\
      (6,'25% off'),(7,'plain'),(8,NULL);\n";

const QUERIES: &[&str] = &[
    // `%` is a literal because `\` escapes it; only the row holding a literal `%`.
    "SELECT a, s FROM t WHERE s LIKE '100\\%' ESCAPE '\\' ORDER BY a",
    // Escaped `_` matches a literal underscore, not any character.
    "SELECT a, s FROM t WHERE s LIKE 'a\\_b' ESCAPE '\\' ORDER BY a",
    // Without escaping the `_`, it is a single-char wildcard (a_b and axb match).
    "SELECT a, s FROM t WHERE s LIKE 'a_b' ESCAPE '\\' ORDER BY a",
    // A non-backslash escape character.
    "SELECT a, s FROM t WHERE s LIKE '25x% off' ESCAPE 'x' ORDER BY a",
    // NOT LIKE … ESCAPE wraps the desugared call in NOT.
    "SELECT a, s FROM t WHERE s NOT LIKE '100\\%' ESCAPE '\\' ORDER BY a",
    // ESCAPE in the projection (a boolean column), not just the WHERE.
    "SELECT a, s LIKE '100\\%' ESCAPE '\\' AS m FROM t ORDER BY a",
    // The bare function form with three arguments.
    "SELECT a FROM t WHERE like('a\\_b', s, '\\') ORDER BY a",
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
fn like_escape_invalid_errors() {
    let c = conn();
    // A multi-character ESCAPE must error, as in SQLite ("ESCAPE expression
    // must be a single character").
    let q = "SELECT s FROM t WHERE s LIKE '100\\%' ESCAPE 'xy'";
    assert!(c.query(q).is_err(), "expected an error for {q}");
}

#[test]
fn like_escape_matches_sqlite3() {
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
