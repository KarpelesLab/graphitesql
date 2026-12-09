//! A `FROM`-less `SELECT … WHERE <pred>`: the predicate is evaluated once over
//! the single rowless row, and the projection is emitted only when it is true (a
//! false or NULL predicate yields zero rows). Results are checked against the
//! sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const QUERIES: &[&str] = &[
    // True predicate → one row.
    "SELECT 1 WHERE 1 IN (1,2,3)",
    // False predicate → zero rows.
    "SELECT 1 WHERE 0",
    // NULL predicate → zero rows (treated as false).
    "SELECT 1 WHERE NULL",
    // Multi-column projection, comparison predicate.
    "SELECT 1, 2, 3 WHERE 'a' = 'a'",
    // Conjunction that is false → zero rows.
    "SELECT 'hi' WHERE 5 > 3 AND 2 < 1",
    // A function in the projection, gated by a true predicate.
    "SELECT abs(-4) WHERE 1",
    // A function in the predicate itself.
    "SELECT upper('x') AS u WHERE length('abc') = 3",
    // BETWEEN predicate, true.
    "SELECT 'yes' WHERE 5 BETWEEN 1 AND 10",
    // Predicate referencing only literals via OR.
    "SELECT 42 WHERE 0 OR 1",
    // A CASE expression as the predicate.
    "SELECT 'ok' WHERE CASE WHEN 1 THEN 1 ELSE 0 END",
    // String comparison that is false.
    "SELECT 1 WHERE 'b' < 'a'",
    // Arithmetic predicate.
    "SELECT 7 WHERE 2 + 2 = 4",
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
fn fromless_where_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = Connection::open_memory().unwrap();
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
