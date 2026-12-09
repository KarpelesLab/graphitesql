//! A window-function `SELECT` whose `FROM` is a **`NATURAL` or `USING` join**.
//! Such a join *coalesces* its shared columns into a single output column,
//! keeping the **left** column's name/affinity/collation, and the window
//! evaluates over those coalesced rows. Checked against sqlite3.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, n INTEGER);\n\
    INSERT INTO t VALUES (1,10),(2,20),(2,30),(3,40);\n\
    CREATE TABLE u(g INTEGER, m INTEGER);\n\
    INSERT INTO u VALUES (1,100),(2,200),(2,201);\n\
    CREATE VIEW vt AS SELECT g, n FROM t;\n\
    CREATE TABLE w(g INTEGER, k TEXT COLLATE NOCASE);\n\
    INSERT INTO w VALUES (1,'A'),(2,'b'),(3,'C');\n";

// Each query is a window-function SELECT whose FROM is a NATURAL or USING join. A final
// ORDER BY pins the row order for a direct comparison.
const QUERIES: &[&str] = &[
    // NATURAL join of a plain table and a view (coalesces g and n).
    "SELECT g, sum(n) OVER () FROM t NATURAL JOIN vt ORDER BY 1, 2",
    // USING-join with a PARTITION BY over the coalesced key.
    "SELECT g, count(*) OVER (PARTITION BY g) FROM t JOIN u USING (g) ORDER BY 1",
    // USING-join projecting a right-hand non-coalesced column too.
    "SELECT g, m, sum(m) OVER () FROM t JOIN u USING (g) ORDER BY 1, 2",
    // NATURAL join coalescing only g (w carries an extra non-shared column).
    "SELECT g, sum(g) OVER () FROM w NATURAL JOIN u ORDER BY 1, 2",
    // USING-join projecting a coalesced key plus a non-shared text column.
    "SELECT g, k, count(*) OVER () FROM w JOIN u USING (g) ORDER BY 1, 2",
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
fn window_natural_join_matches_sqlite3() {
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
fn nocase_coalesced_partition_matches_sqlite3() {
    // When the *coalesced* column itself carries a non-BINARY collation, the left
    // column's collation governs the partitioning, as in sqlite3.
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let setup = "\
        CREATE TABLE p(k TEXT COLLATE NOCASE, n INTEGER);\n\
        INSERT INTO p VALUES ('A',1),('a',2),('B',3);\n\
        CREATE TABLE q(k TEXT COLLATE NOCASE, m INTEGER);\n\
        INSERT INTO q VALUES ('a',10),('b',20);\n";
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(setup).unwrap();
    let q = "SELECT k, count(*) OVER (PARTITION BY k) FROM p JOIN q USING (k) ORDER BY k, 2";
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
        .arg(format!("{setup}{q};"))
        .output()
        .unwrap();
    assert!(out.status.success(), "sqlite3 failed on {q}");
    let text = String::from_utf8(out.stdout).unwrap();
    let want: Vec<Vec<String>> = text
        .split('\u{1e}')
        .filter(|r| !r.is_empty())
        .map(|r| r.split('\u{1f}').map(|f| f.to_string()).collect())
        .collect();
    assert!(!want.is_empty());
    assert_eq!(got, want, "graphite vs sqlite3 diverged on {q}");
}
