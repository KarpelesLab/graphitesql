//! A window-function `SELECT` whose `FROM` is a **join containing a derived subquery**
//! (joined to a plain table, a view, a table-valued function, another derived
//! source, or a `NATURAL` join), plus a derived column carrying a *non-BINARY*
//! collation (see `nocase_derived_in_join_window`).
//!
//! Checked against the sqlite3 3.55 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES (1,'x',10),(2,'y',20),(2,'z',30),(3,'w',40);\n\
    CREATE TABLE u(g INTEGER, m INTEGER);\n\
    INSERT INTO u VALUES (1,100),(2,200),(2,201);\n\
    CREATE VIEW vt AS SELECT g, n FROM t;\n";

// Each query is a window-function SELECT whose FROM is a join with a derived source.
const QUERIES: &[&str] = &[
    // A derived subquery joined to a plain table.
    "SELECT x.g, sum(x.n) OVER () FROM (SELECT g, n FROM t) x JOIN u ON x.g = u.g \
     ORDER BY 1, 2",
    // PARTITION BY across a derived / plain-table join.
    "SELECT x.g, u.m, count(*) OVER (PARTITION BY x.g) FROM (SELECT g, n FROM t) x \
     JOIN u ON x.g = u.g ORDER BY 1, 2",
    // A derived subquery joined to a view.
    "SELECT x.n, vt.n, sum(vt.n) OVER () FROM (SELECT g, n FROM t) x JOIN vt ON x.g = vt.g \
     ORDER BY 1, 2",
    // A derived subquery joined to a table-valued function.
    "SELECT x.g, s.value, row_number() OVER (ORDER BY s.value) \
     FROM (SELECT g FROM t) x JOIN generate_series(1, 2) s ON x.g = s.value ORDER BY 1, 2",
    // Two derived sources joined.
    "SELECT a.g, b.m, sum(b.m) OVER () FROM (SELECT g FROM t) a JOIN (SELECT g, m FROM u) b \
     ON a.g = b.g ORDER BY 1, 2",
    // A derived source whose own body is a join.
    "SELECT x.g, sum(x.n) OVER () FROM (SELECT t.g, t.n FROM t JOIN u ON t.g = u.g) x \
     JOIN u ON x.g = u.g ORDER BY 1, 2",
    // A NATURAL join (coalesced column) with a derived source.
    "SELECT g, m, sum(n) OVER () FROM (SELECT g, n FROM t) x NATURAL JOIN u ORDER BY 1, 2",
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
fn window_derived_join_matches_sqlite3() {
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
fn nocase_derived_in_join_window() {
    let mut c = conn();
    c.execute("CREATE TABLE w(k TEXT COLLATE NOCASE, v INTEGER)")
        .unwrap();
    c.execute("INSERT INTO w VALUES ('A',1),('b',2)").unwrap();
    // The derived column `k` carries NOCASE; its origin resolves through the
    // derived body. Expected rows verified against sqlite3 3.55.
    let q = "SELECT x.k, count(*) OVER () FROM (SELECT k, v FROM w) x JOIN u ON x.v = u.g";
    let got: Vec<Vec<String>> = c
        .query(q)
        .unwrap_or_else(|e| panic!("expected {q} to run: {e}"))
        .rows
        .iter()
        .map(|r| r.iter().map(render).collect())
        .collect();
    assert_eq!(got, [["A", "3"], ["b", "3"], ["b", "3"]], "{q}");
}
