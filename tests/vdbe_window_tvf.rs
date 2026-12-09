//! A window-function `SELECT` whose `FROM` source is a **table-valued function**:
//! the TVF's *visible* column model (the hidden `json`/`root` input columns
//! masked) feeds the window evaluation exactly as a plain-table or view window
//! source does.
//!
//! Covered sources: `generate_series(start[,stop[,step]])`, `json_each` / `json_tree`,
//! and the table-valued `pragma_<name>(arg)` form, plus a TVF inside a join
//! window source and a `rowid` reference over `generate_series`.
//!
//! Checked against the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const SETUP: &str = "\
    CREATE TABLE t(g INTEGER, a TEXT, n INTEGER);\n\
    INSERT INTO t VALUES (1,'x',10),(2,'y',20),(2,'z',30),(3,'w',40);\n";

// Each query is a window-function SELECT whose FROM source is a table-valued function.
// A final ORDER BY pins the row order for a direct comparison.
const QUERIES: &[&str] = &[
    // A running sum over generate_series.
    "SELECT value, sum(value) OVER (ORDER BY value) FROM generate_series(1,5) ORDER BY 1",
    // row_number over a whole-partition window.
    "SELECT value, row_number() OVER () FROM generate_series(2,8,2) ORDER BY 1, 2",
    // count(*) OVER () over json_each elements (visible key/value columns).
    "SELECT key, value, count(*) OVER () FROM json_each('[10,20,30]') ORDER BY 1",
    // A PARTITION BY over json_each values.
    "SELECT value, sum(value) OVER (PARTITION BY value % 2) FROM json_each('[1,2,3,4]') \
     ORDER BY 1, 2",
    // rank() over json_tree (atom + container rows).
    "SELECT type, rank() OVER (ORDER BY type) FROM json_tree('[1,2]') ORDER BY 1, 2",
    // A window over the table-valued pragma_<name>(arg) form.
    "SELECT name, count(*) OVER () FROM pragma_table_info('t') ORDER BY 1",
    // A `rowid` reference over generate_series (its rowid is the value).
    "SELECT value, sum(value) OVER () FROM generate_series(1,3) WHERE rowid > 0 ORDER BY 1",
    // A TVF inside a (cross) join window source.
    "SELECT t.g, s.value, sum(s.value) OVER () FROM t JOIN generate_series(1,2) s \
     ORDER BY 1, 2",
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
fn window_tvf_matches_sqlite3() {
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
