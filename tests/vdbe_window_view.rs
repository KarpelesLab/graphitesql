//! A window-function `SELECT` whose `FROM` source is a **view**: the view's
//! per-column `(affinity, collation)` flows into the window evaluation exactly
//! as for a plain-table window source.
//!
//! A view column carrying a *non-BINARY* collation keeps it (see
//! `nocase_view_column_window`). A view has no rowid, so a `rowid` reference
//! over it is an error (as in SQLite); a view body that *projects* `rowid`
//! under an alias exposes an ordinary column.
//!
//! Checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES (1,'x',10),(2,'y',20),(2,'z',30),(3,'w',40);\n\
    CREATE TABLE u(g INTEGER, m INTEGER);\n\
    INSERT INTO u VALUES (1,100),(2,200),(2,201);\n\
    CREATE VIEW vt AS SELECT g, n FROM t;\n\
    CREATE VIEW vj AS SELECT t.g AS g, u.m AS m FROM t JOIN u ON t.g=u.g;\n\
    CREATE VIEW vc AS SELECT g FROM t UNION SELECT m FROM u;\n\
    CREATE VIEW vrowid AS SELECT rowid AS r, g FROM t;\n";

// Each query is a window-function SELECT whose FROM source is a view. A final ORDER BY
// pins the row order for a direct comparison.
const QUERIES: &[&str] = &[
    // PARTITION BY over a view column.
    "SELECT g, sum(n) OVER (PARTITION BY g) FROM vt ORDER BY 1, 2",
    // row_number with an affinity-sensitive ORDER BY in the window spec.
    "SELECT g, row_number() OVER (ORDER BY n DESC) FROM vt ORDER BY 1, 2",
    // A running sum (default frame) over a view column.
    "SELECT n, sum(n) OVER (ORDER BY n) FROM vt ORDER BY 1",
    // A whole-partition count over the view.
    "SELECT g, count(*) OVER () FROM vt ORDER BY 1, 2",
    // A join-bodied view as the window source.
    "SELECT g, m, sum(m) OVER (PARTITION BY g) FROM vj ORDER BY 1, 2, 3",
    // A compound-bodied (UNION) view as the window source.
    "SELECT g, rank() OVER (ORDER BY g) FROM vc ORDER BY 1, 2",
    // A view body that projects an aliased rowid is an ordinary column the window uses.
    "SELECT r, g, sum(g) OVER (ORDER BY r) FROM vrowid ORDER BY 1",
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
fn window_view_matches_sqlite3() {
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
fn nocase_view_column_window() {
    let mut c = conn();
    c.execute("CREATE TABLE w(k TEXT COLLATE NOCASE, val INTEGER)")
        .unwrap();
    c.execute("INSERT INTO w VALUES ('A',1),('b',2)").unwrap();
    c.execute("CREATE VIEW vw AS SELECT k, val FROM w").unwrap();
    // The view column `k` carries NOCASE, so the windowed query over the view
    // (with an ORDER BY on the collated column) sorts case-insensitively —
    // matching SQLite (values verified against the sqlite3 3.55 CLI).
    let q = "SELECT k, count(*) OVER () FROM vw ORDER BY 1";
    let got = c
        .query(q)
        .unwrap_or_else(|e| panic!("expected graphite to run {q}: {e}"));
    assert_eq!(
        got.rows,
        vec![
            vec![Value::Text("A".into()), Value::Integer(2)],
            vec![Value::Text("b".into()), Value::Integer(2)],
        ],
        "{q}"
    );
}

#[test]
fn rowid_over_view_window_is_an_error() {
    let c = conn();
    // A view has no rowid: sqlite3 rejects these with "no such column: rowid".
    for q in [
        "SELECT g, sum(n) OVER () FROM vt WHERE rowid > 0",
        "SELECT g FROM vt WHERE rowid > 0",
    ] {
        let err = c.query(q).expect_err(q);
        assert!(
            err.to_string().contains("no such column: rowid"),
            "unexpected error for {q}: {err}"
        );
    }
}
