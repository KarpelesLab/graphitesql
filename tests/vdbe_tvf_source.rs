//! A table-valued function used as a `FROM` source:
//! `generate_series(start[,stop[,step]])`, `json_each` / `json_tree`, and the
//! table-valued `pragma_<name>(arg)` form, under projection / WHERE / ORDER BY /
//! LIMIT / aggregate. The *hidden* input columns `json_each` / `json_tree` expose
//! (`json` / `root`) are excluded from `*` expansion but resolve when named.
//!
//! A TVF in a *join*, with constant arguments (`json_each('[7,8]')`,
//! `generate_series(1,2)`, `pragma_table_info('t')`) or with arguments
//! correlated to another source's columns.
//!
//! Every query is checked against sqlite3 (rows, or both erroring).

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES (1,'x',10),(2,'y',20),(3,'z',30);\n";

// Each query's only FROM source is a table-valued function. ORDER BY (or a
// deterministic aggregate) pins the row order for a direct comparison.
const QUERIES: &[&str] = &[
    // generate_series: default step, explicit step, descending, filtered, projected.
    "SELECT value FROM generate_series(1,5)",
    "SELECT value FROM generate_series(1,10,3)",
    "SELECT value FROM generate_series(1,5) ORDER BY value DESC",
    "SELECT value FROM generate_series(2,20,2) WHERE value > 10 ORDER BY value",
    "SELECT value * 2 AS d FROM generate_series(1,3) ORDER BY d",
    "SELECT value FROM generate_series(5,1,-2)",
    // A 0 step is treated as 1 (SQLite's quirk).
    "SELECT value FROM generate_series(1,4,0)",
    // Aggregate over the series.
    "SELECT count(*), sum(value), min(value), max(value) FROM generate_series(1,5)",
    "SELECT value % 2 AS p, count(*) FROM generate_series(1,6) GROUP BY p ORDER BY p",
    // LIMIT / OFFSET over the series.
    "SELECT value FROM generate_series(1,100) ORDER BY value LIMIT 3 OFFSET 2",
    // The table-valued pragma form.
    "SELECT name, type FROM pragma_table_info('t')",
    "SELECT name FROM pragma_table_info('t') WHERE pk = 0 ORDER BY name",
    "SELECT count(*) FROM pragma_table_info('t')",
    // json_each: named columns, `*` (hidden json/root dropped), WHERE/ORDER BY,
    // object keys, an aggregate, and a path argument.
    "SELECT key, value FROM json_each('[10,20,30]')",
    "SELECT * FROM json_each('[10,20,30]')",
    "SELECT type, value FROM json_each('[1,\"a\",2.5,true]')",
    "SELECT value FROM json_each('[10,20,30]') WHERE value > 15 ORDER BY value DESC",
    "SELECT key, value FROM json_each('{\"a\":1,\"b\":2}') ORDER BY key",
    "SELECT count(*), sum(value) FROM json_each('[1,2,3,4]')",
    "SELECT fullkey, path, value FROM json_each('{\"a\":[1,2]}','$.a')",
    // json_tree: a full recursive walk.
    "SELECT key, value, type FROM json_tree('{\"a\":1,\"b\":[2,3]}') ORDER BY id",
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

fn have_sqlite3() -> bool {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return false;
    }
    true
}

/// graphite's rendered rows for `q`, or `None` if it errors.
fn graphite(c: &Connection, q: &str) -> Option<Vec<Vec<String>>> {
    let r = c.query(q).ok()?;
    Some(
        r.rows
            .iter()
            .map(|r| r.iter().map(render).collect())
            .collect(),
    )
}

/// sqlite3's rows for `q` over `SETUP`, or `None` if it errors.
fn sqlite3(q: &str) -> Option<Vec<Vec<String>>> {
    let out = Command::new("sqlite3")
        .arg(":memory:")
        .arg("-ascii")
        .arg(format!("{SETUP}{q};"))
        .output()
        .unwrap();
    if !out.status.success() || !out.stderr.is_empty() {
        return None;
    }
    let text = String::from_utf8(out.stdout).unwrap();
    Some(
        text.split('\u{1e}')
            .filter(|r| !r.is_empty())
            .map(|r| r.split('\u{1f}').map(|f| f.to_string()).collect())
            .collect(),
    )
}

/// graphite and sqlite3 agree on `q` (same rows, or both error).
fn check(c: &Connection, q: &str) {
    assert_eq!(
        graphite(c, q),
        sqlite3(q),
        "graphite vs sqlite3 diverged on {q}"
    );
}

// A TVF in a join, constant arguments. ORDER BY pins the row order.
// (`t(g INTEGER, a TEXT, n INTEGER)` from SETUP.)
const JOIN_QUERIES: &[&str] = &[
    "SELECT t.g, s.value FROM t, generate_series(1,2) s ORDER BY t.g, s.value",
    "SELECT t.g, s.value FROM t CROSS JOIN generate_series(1,3) s ORDER BY 1,2",
    "SELECT t.a, j.value FROM t, json_each('[7,8]') j ORDER BY 1,2",
    "SELECT count(*) FROM t, generate_series(1,5)",
    "SELECT s.value FROM generate_series(10,12) s, t ORDER BY 1",
    "SELECT t.a, p.name FROM t, pragma_table_info('t') p ORDER BY t.a, p.name",
];

#[test]
fn constant_arg_tvf_in_join_matches_sqlite3() {
    if !have_sqlite3() {
        return;
    }
    let c = conn();
    for q in JOIN_QUERIES {
        assert!(graphite(&c, q).is_some(), "graphite failed on {q}");
        check(&c, q);
    }
}

#[test]
fn hidden_column_and_correlated_tvf_match_sqlite3() {
    if !have_sqlite3() {
        return;
    }
    let c = conn();
    for q in [
        // A TVF's hidden `json` / `root` column named explicitly.
        "SELECT json FROM json_each('[1,2]')",
        "SELECT je.root FROM json_each('[1,2]','$') je",
        // A TVF in a join with a *non-constant* (correlated) argument.
        "SELECT t.g, j.value FROM t, json_each(t.a) j",
        "SELECT t.g, s.value FROM t, generate_series(1, t.g) s",
        // Two constant-arg TVFs: `value` is ambiguous across them (an error).
        "SELECT value FROM generate_series(1,5), generate_series(1,2)",
    ] {
        check(&c, q);
    }
}

#[test]
fn tvf_source_matches_sqlite3() {
    if !have_sqlite3() {
        return;
    }
    let c = conn();
    for q in QUERIES {
        assert!(graphite(&c, q).is_some(), "graphite failed on {q}");
        check(&c, q);
    }
}
