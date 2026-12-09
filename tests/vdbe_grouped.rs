//! Track B (roadmap B6): grouped queries with `HAVING` and `ORDER BY` over the
//! grouped output (ordering by an aggregate, a grouping column, or an output
//! ordinal/alias), plus `LIMIT`/`OFFSET`. Each query is compared against the real
//! `sqlite3` CLI, over a populated and an empty table.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Text(s) => String::from(s.as_str()),
        Value::Real(r) => graphitesql::func::ops::format_real(*r),
        Value::Blob(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
    }
}

const GROUPED: &[&str] = &[
    // HAVING over an aggregate.
    "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) > 1",
    "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) >= 2",
    "SELECT a, sum(b) FROM t GROUP BY a HAVING sum(b) >= 5",
    "SELECT a, sum(b) FROM t GROUP BY a HAVING sum(b) > 100", // filters all out
    // HAVING referencing a grouping column.
    "SELECT a, count(*) FROM t GROUP BY a HAVING a > 1",
    "SELECT a, count(*) FROM t GROUP BY a HAVING a > 1 AND count(*) >= 1",
    // HAVING referencing an output alias (resolves to a grouping column).
    "SELECT a, count(*) AS n FROM t GROUP BY a HAVING n > 1",
    // ORDER BY an aggregate.
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY count(*) DESC",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY count(*) ASC, a",
    "SELECT a, sum(b) FROM t GROUP BY a ORDER BY sum(b) DESC",
    // ORDER BY a grouping column.
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY a",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY a DESC",
    // ORDER BY an output ordinal / alias.
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY 2 DESC, 1",
    "SELECT a, count(*) AS n FROM t GROUP BY a ORDER BY n DESC",
    // Combinations: HAVING + ORDER BY + LIMIT/OFFSET.
    "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) >= 1 ORDER BY count(*) DESC, a",
    "SELECT a, count(*) FROM t GROUP BY a HAVING a >= 1 ORDER BY a DESC LIMIT 2",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY count(*) DESC LIMIT 1",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY a LIMIT 2 OFFSET 1",
    "SELECT a, count(*) FROM t GROUP BY a HAVING count(*) > 1 ORDER BY a DESC LIMIT 1 OFFSET 0",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY a LIMIT 0",
    // GROUP BY two columns with HAVING + ORDER BY.
    "SELECT a, b, count(*) FROM t GROUP BY a, b HAVING count(*) >= 1 ORDER BY count(*) DESC, a, b",
    // Aggregate-only output with HAVING on a grouping column.
    "SELECT count(*) FROM t GROUP BY a HAVING a > 1 ORDER BY a",
    // Expression over a grouping column / aggregate in the projection + ORDER BY.
    "SELECT a, count(*) * 2 FROM t GROUP BY a ORDER BY count(*) * 2 DESC, a",
    // WHERE + GROUP BY + HAVING + ORDER BY together.
    "SELECT a, count(*) FROM t WHERE b >= 0 GROUP BY a HAVING count(*) >= 1 ORDER BY a DESC",
    // HAVING / ORDER BY over an aggregate that is NOT in the projection.
    "SELECT a FROM t GROUP BY a HAVING sum(b) >= 5 ORDER BY a",
    "SELECT a, count(*) FROM t GROUP BY a ORDER BY sum(b) DESC, a",
    "SELECT a FROM t GROUP BY a HAVING max(b) > 3 ORDER BY min(b) DESC, a",
    // Positional GROUP BY (a bare integer ordinal names an output column):
    // `GROUP BY 1` groups by the first result column, like SQLite.
    "SELECT a, count(*) FROM t GROUP BY 1",
    "SELECT a, count(*) FROM t GROUP BY 1 ORDER BY 2 DESC, 1",
    "SELECT a, count(*) FROM t GROUP BY 1 ORDER BY 1 DESC LIMIT 2",
    "SELECT a, b, count(*) FROM t GROUP BY 1, 2 ORDER BY 1, 2",
    "SELECT a, count(*) FROM t GROUP BY 1 HAVING count(*) >= 2 ORDER BY 1",
    "SELECT a, count(*) AS n FROM t GROUP BY 1 ORDER BY n DESC, 1",
    // A positional term repeated / mixed with a named grouping column.
    "SELECT a, b, count(*) FROM t GROUP BY a, 2 ORDER BY 1, 2",
];

const SETUP: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b INT);\n\
     INSERT INTO t(a,b) VALUES (3,10),(1,2),(2,5),(1,3),(2,7),(1,1);\n";

/// Compare graphite's rows for `q` with the `sqlite3` CLI's over the same
/// `setup`. A grouped query with no explicit ORDER BY has an unspecified row
/// order, so it is compared order-insensitively; ORDER BY queries exactly.
fn compare_with_sqlite3(c: &Connection, setup: &str, q: &str) {
    let mut got: Vec<Vec<String>> = c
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
    // -ascii uses 0x1f between fields and 0x1e between records.
    let mut want: Vec<Vec<String>> = text
        .split('\u{1e}')
        .filter(|r| !r.is_empty())
        .map(|r| r.split('\u{1f}').map(|f| f.to_string()).collect())
        .collect();
    if !q.to_ascii_uppercase().contains("ORDER BY") {
        got.sort();
        want.sort();
    }
    assert_eq!(got, want, "graphite vs sqlite3 diverged on {q}");
}

#[test]
fn grouped_having_orderby_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let mut c = Connection::open_memory().unwrap();
    for stmt in SETUP.split(';') {
        if !stmt.trim().is_empty() {
            c.execute(stmt).unwrap();
        }
    }
    for q in GROUPED {
        compare_with_sqlite3(&c, SETUP, q);
    }
    // Empty table: every grouped query yields no rows.
    c.execute("DELETE FROM t").unwrap();
    let empty = format!("{SETUP}DELETE FROM t;\n");
    for q in GROUPED {
        compare_with_sqlite3(&c, &empty, q);
    }
}
