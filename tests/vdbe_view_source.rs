//! A `FROM` reference naming a **view**: the view's output columns keep each
//! column's `(affinity, collation)` from its origin, so an outer `WHERE` / `ORDER BY`
//! over a view column coerces just as it would over the body. Projection / WHERE /
//! aggregate / GROUP BY / HAVING / DISTINCT / ORDER BY / LIMIT over the view, a view
//! joined to a base table, and a join- or compound-bodied view are covered.
//!
//! A view column carrying a *non-BINARY* collation is honoured by compare / GROUP BY /
//! DISTINCT / aggregate paths (like a base-table column) — see `nocase_view_column`.
//!
//! A view body that *projects* `rowid` under an alias exposes an ordinary column.
//!
//! Checked against the sqlite3 3.55 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES (1,'x',10),(2,'y',20),(3,'z',30);\n\
    CREATE TABLE u(g INTEGER, m INTEGER);\n\
    INSERT INTO u VALUES (1,100),(2,200),(2,201);\n\
    CREATE VIEW vt AS SELECT g, n FROM t;\n\
    CREATE VIEW vj AS SELECT t.g AS g, u.m AS m FROM t JOIN u ON t.g=u.g;\n\
    CREATE VIEW vc AS SELECT g FROM t UNION SELECT m FROM u;\n\
    CREATE VIEW vrowid AS SELECT rowid AS r, g FROM t;\n";

// Each query names a view in its FROM clause. ORDER BY (or a deterministic aggregate)
// pins the row order for a direct comparison.
const QUERIES: &[&str] = &[
    // Affinity-sensitive outer WHERE: the view column `g` keeps INTEGER affinity, so a
    // text literal coerces numerically and matches.
    "SELECT g, n FROM vt WHERE g = '2' ORDER BY g",
    // Wildcard over a view expands its columns in declaration order.
    "SELECT * FROM vt ORDER BY 1, 2",
    // Affinity-sensitive ORDER BY + LIMIT.
    "SELECT n FROM vt ORDER BY n DESC LIMIT 2",
    // Whole-view aggregate.
    "SELECT count(*), sum(n) FROM vt",
    // GROUP BY / HAVING over the view.
    "SELECT g FROM vt GROUP BY g HAVING count(*) >= 1 ORDER BY g",
    // DISTINCT over the view.
    "SELECT DISTINCT g FROM vt ORDER BY 1",
    // A view joined to a base table (qualified refs disambiguate the shared name `g`).
    "SELECT vt.g, u.m FROM vt JOIN u ON vt.g = u.g ORDER BY 1, 2",
    // A join-bodied view as the source.
    "SELECT g, m FROM vj ORDER BY 1, 2",
    // A compound-bodied (UNION) view as the source.
    "SELECT g FROM vc ORDER BY 1",
    // A view body that projects an aliased rowid is an ordinary column.
    "SELECT r, g FROM vrowid ORDER BY r",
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

/// Run `q` on graphite connection `c` and on a fresh sqlite3 `:memory:` database
/// initialised with `setup`; the rows must match.
fn assert_matches_sqlite3(c: &Connection, setup: &str, q: &str) {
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
    assert_eq!(got, want, "graphite vs sqlite3 diverged on {q}");
}

fn sqlite3_available() -> bool {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return false;
    }
    true
}

#[test]
fn view_source_matches_sqlite3() {
    if !sqlite3_available() {
        return;
    }
    let c = conn();
    for q in QUERIES {
        assert_matches_sqlite3(&c, SETUP, q);
    }
}

const NOCASE_SETUP: &str = "\
    CREATE TABLE w(k TEXT COLLATE NOCASE, val INTEGER);\n\
    INSERT INTO w VALUES ('A',1),('a',2),('b',3);\n\
    CREATE VIEW vw AS SELECT k, val FROM w;\n";

#[test]
fn nocase_view_column() {
    if !sqlite3_available() {
        return;
    }
    let mut c = conn();
    for stmt in NOCASE_SETUP.split(';') {
        let s = stmt.trim();
        if !s.is_empty() {
            c.execute(s).unwrap();
        }
    }
    // A view column carrying a non-BINARY collation is honoured by compare /
    // GROUP / DISTINCT paths (like a base-table column): `k='a'` matches 'A' and
    // 'a', DISTINCT folds them together.
    let setup = format!("{SETUP}{NOCASE_SETUP}");
    for q in [
        "SELECT k FROM vw WHERE k = 'a' ORDER BY val",
        "SELECT DISTINCT k FROM vw ORDER BY k",
        "SELECT k, count(*) FROM vw GROUP BY k ORDER BY k",
        "SELECT count(DISTINCT k) FROM vw",
    ] {
        assert_matches_sqlite3(&c, &setup, q);
    }
}
