//! `GROUP BY <expression>` (a computed grouping key, not a bare column). Each
//! key expression is evaluated per row to identify the group; the projection,
//! `HAVING`, and `ORDER BY` resolve a structurally-equal key expression exactly
//! like a bare-column key. Mixed key sets (a bare column plus a computed key),
//! non-grouped representative columns, function-valued keys and explicit
//! `COLLATE` keys are all covered.
//!
//! A bare `GROUP BY <name>` that is not a source column resolves to a
//! SELECT-list output alias (a source column of the same name takes precedence;
//! an alias bound to an aggregate is an error). Column-free keys are either
//! positional references or constants grouping the whole table.
//!
//! Checked against sqlite3.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES\n\
      (1,'x',10),(1,'y',20),\n\
      (2,'z',5),(2,'w',7),\n\
      (3,'q',100);\n";

// Each query groups by a computed expression (or a mix of a column and an
// expression). ORDER BY pins the row order so the comparison is deterministic.
const QUERIES: &[&str] = &[
    // Arithmetic key.
    "SELECT n*2, count(*) FROM t GROUP BY n*2 ORDER BY n*2",
    // Key that collapses distinct columns into the same group.
    "SELECT g/2, count(*) FROM t GROUP BY g/2 ORDER BY g/2",
    // Modulo key with a non-grouped representative column.
    "SELECT n%2, a, count(*) FROM t GROUP BY n%2 ORDER BY n%2",
    // Boolean-valued key.
    "SELECT n>10, count(*) FROM t GROUP BY n>10 ORDER BY n>10",
    // Function-valued key.
    "SELECT substr(a,1,1), count(*) FROM t GROUP BY substr(a,1,1) ORDER BY 1",
    // Mixed: a bare column plus a computed key.
    "SELECT g, n>10, count(*) FROM t GROUP BY g, n>10 ORDER BY g, n>10",
    // Computed key with HAVING over an aggregate.
    "SELECT n%2 AS p, count(*) AS c FROM t GROUP BY n%2 HAVING count(*)>1 ORDER BY p",
    // Computed key with an aggregate over a different column.
    "SELECT g+0, sum(n), max(n) FROM t GROUP BY g+0 ORDER BY g+0",
    // Plain computed key (no HAVING / ORDER BY): emission order is the key order.
    "SELECT n*2, count(*) FROM t GROUP BY n*2",
    // Computed key with LIMIT.
    "SELECT g*10, count(*) FROM t GROUP BY g*10 ORDER BY g*10 LIMIT 2",
    // Function-folded text key: `upper(a)` loses the column collation, so BINARY
    // grouping of the uppercased result is correct.
    "SELECT upper(a), count(*) FROM t GROUP BY upper(a) ORDER BY 1",
    // An explicit `COLLATE NOCASE` key groups under that collation.
    "SELECT a COLLATE NOCASE, count(*) FROM t GROUP BY a COLLATE NOCASE ORDER BY 1",
    // GROUP BY an OUTPUT ALIAS of a computed column: SQLite resolves the bare name
    // to the SELECT-list label (no source column `d`), i.e. the column's
    // expression. ORDER BY the same alias is resolved separately.
    "SELECT n*2 AS d, count(*) FROM t GROUP BY d ORDER BY d",
    // GROUP BY an alias of a bare column (rewrites to the column, takes the Col key).
    "SELECT a AS lbl, count(*) FROM t GROUP BY lbl ORDER BY lbl",
    // GROUP BY an alias with HAVING over an aggregate.
    "SELECT g+0 AS gg, sum(n) FROM t GROUP BY gg HAVING sum(n) > 10 ORDER BY gg",
    // Column-free constant keys group the whole table into one row.
    "SELECT n FROM t GROUP BY 1+0",
    "SELECT n FROM t GROUP BY 'k'",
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
fn group_by_errors_match_sqlite3() {
    let c = conn();
    // Expected messages verified against sqlite3 3.55.
    for (q, want) in [
        // `GROUP BY c` names an alias bound to an aggregate.
        (
            "SELECT count(*) AS c FROM t GROUP BY c",
            "aggregate functions are not allowed in the GROUP BY clause",
        ),
        // A signed-integer literal is an (out-of-range) positional reference.
        (
            "SELECT n FROM t GROUP BY -1",
            "1st GROUP BY term out of range - should be between 1 and 1",
        ),
    ] {
        let err = c.query(q).expect_err(q).to_string();
        assert!(err.contains(want), "{q}: got {err:?}, want {want:?}");
    }
}

#[test]
fn source_column_shadows_output_alias_in_group_by() {
    let mut c = Connection::open_memory().unwrap();
    // A source column takes precedence over a same-named output alias in GROUP BY
    // (SQLite's rule). Here `GROUP BY x` must group by the source column `x`
    // (values 1,1,2 -> two groups), NOT the alias `x` bound to `n` (3 distinct).
    c.execute("CREATE TABLE u(x INTEGER, n INTEGER)").unwrap();
    c.execute("INSERT INTO u VALUES (1,10),(1,20),(2,30)")
        .unwrap();
    let q = "SELECT n AS x, count(*) FROM u GROUP BY x ORDER BY 1";
    // Verified against sqlite3 3.55: `10|2`, `30|1`.
    let got = c.query(q).unwrap().rows;
    let want = vec![
        vec![Value::Integer(10), Value::Integer(2)],
        vec![Value::Integer(30), Value::Integer(1)],
    ];
    assert_eq!(got, want, "source-column precedence diverged on {q}");
}

#[test]
fn computed_group_key_matches_sqlite3() {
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
