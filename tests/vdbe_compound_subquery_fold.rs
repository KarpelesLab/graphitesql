//! A non-correlated scalar / `EXISTS` / `IN (SELECT …)` subquery whose body is a
//! *compound* (`UNION` / `INTERSECT` / `EXCEPT`) must evaluate with exact set
//! semantics, ordering, and affinity/collation.
//!
//! For a value-producing subquery (scalar / `IN`) whose arms all project a
//! *computed* column, the compound's result column carries NONE affinity, like an
//! ordinary literal list. A *bare-column* arm carries that column's affinity,
//! which must be preserved in the comparison.
//!
//! Checked against the sqlite3 3.55 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES\n\
      (1,'x',10),(1,'y',20),\n\
      (2,'z',5),(2,'w',7),\n\
      (3,'q',100);\n";

// Each query embeds a non-correlated subquery whose body is a compound; all but
// the last value-producing one have every arm project a computed column.
const QUERIES: &[&str] = &[
    // IN over a FROM-less constant compound.
    "SELECT g, n FROM t WHERE n IN (SELECT 10 UNION SELECT 20) ORDER BY g, n",
    // IN over a table-backed compound, computed candidate in both arms.
    "SELECT g, n FROM t WHERE n IN (SELECT n+0 FROM t WHERE g=1 UNION SELECT n+0 FROM t WHERE g=2) ORDER BY g, n",
    // IN over an INTERSECT compound.
    "SELECT g, n FROM t WHERE n IN (SELECT n+0 FROM t INTERSECT SELECT 10) ORDER BY g, n",
    // IN over an EXCEPT compound.
    "SELECT g, n FROM t WHERE n IN (SELECT n+0 FROM t EXCEPT SELECT 5) ORDER BY g, n",
    // NOT IN over a compound.
    "SELECT g, n FROM t WHERE n NOT IN (SELECT 5 UNION SELECT 7) ORDER BY g, n",
    // Scalar subquery with a compound body (computed arms, ORDER BY/LIMIT picks one).
    "SELECT g, (SELECT 0 UNION SELECT 99 ORDER BY 1 DESC LIMIT 1) FROM t ORDER BY g, n",
    // EXISTS over a compound body.
    "SELECT g FROM t WHERE EXISTS (SELECT 1 FROM t WHERE n>50 UNION SELECT 1 FROM t WHERE n<0) ORDER BY g, n",
    // EXISTS over a compound whose arms are all empty -> false.
    "SELECT g FROM t WHERE NOT EXISTS (SELECT 1 FROM t WHERE n<0 UNION SELECT 1 FROM t WHERE n>999) ORDER BY g, n",
    // One arm projects a bare column (`a`): the candidate carries that column's
    // affinity, which the comparison must preserve.
    "SELECT g, n FROM t WHERE a IN (SELECT 'x' UNION SELECT a FROM t) ORDER BY g, n",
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
fn compound_subquery_matches_sqlite3() {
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
