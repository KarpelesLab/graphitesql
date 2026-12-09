//! The date/time scalar functions (`date`, `time`, `datetime`, `julianday`,
//! `unixepoch`, `strftime`, `timediff`) operate purely on their argument
//! *values*; the result must be byte-identical to sqlite3's.
//!
//! Every query below uses an explicit time value plus deterministic modifiers
//! (never `'now'` or a no-time-value default form), so the comparison is stable.
//! Results match the sqlite3 CLI.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

// `a` is a plain (unindexed) integer, so `ORDER BY a` goes through the sorter.
const SETUP: &str = "\
    CREATE TABLE t(a INTEGER, d TEXT, u INTEGER);\n\
    INSERT INTO t VALUES\n\
      (1,'2020-01-01',1577836800),\n\
      (2,'2021-06-15 12:30:00',1623760200),\n\
      (3,'1999-12-31',946598400),\n\
      (4,NULL,NULL);\n";

const QUERIES: &[&str] = &[
    // date() on a stored text date.
    "SELECT a, date(d) FROM t ORDER BY a",
    // time() on a stored datetime.
    "SELECT a, time(d) FROM t ORDER BY a",
    // datetime() with a '+N days' modifier.
    "SELECT a, datetime(d, '+1 day') FROM t ORDER BY a",
    // datetime() with a start-of-month modifier chain.
    "SELECT a, datetime(d, 'start of month', '+15 days') FROM t ORDER BY a",
    // julianday() on a text date (REAL result).
    "SELECT a, julianday(d) FROM t ORDER BY a",
    // unixepoch() on a text date.
    "SELECT a, unixepoch(d) FROM t ORDER BY a",
    // datetime() converting a stored unix timestamp back to a calendar string.
    "SELECT a, datetime(u, 'unixepoch') FROM t ORDER BY a",
    // strftime() with several conversions.
    "SELECT a, strftime('%Y/%m/%d %H:%M', d) FROM t ORDER BY a",
    // strftime() day-of-week and day-of-year.
    "SELECT a, strftime('%w-%j', d) FROM t ORDER BY a",
    // timediff() between two explicit instants.
    "SELECT a, timediff(d, '2020-01-01') FROM t ORDER BY a",
    // In a WHERE predicate (the call gates the row).
    "SELECT a FROM t WHERE strftime('%Y', d) = '2020' ORDER BY a",
    // A julianday() difference used in arithmetic.
    "SELECT a, julianday(d) - julianday('2020-01-01') FROM t ORDER BY a",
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

/// graphite's rows for `q` equal sqlite3's (rendered as text).
fn assert_matches_sqlite3(c: &Connection, q: &str) {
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

#[test]
fn datetime_matches_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let c = conn();
    for q in QUERIES {
        assert_matches_sqlite3(&c, q);
    }
}
