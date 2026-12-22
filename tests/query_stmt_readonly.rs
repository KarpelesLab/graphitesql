//! `Statement::readonly` (`sqlite3_stmt_readonly`) and `Statement::query`
//! on a `SELECT` whose virtual table writes.
//!
//! The `readonly` expectations are SQLite 3.55.0's, from the same
//! statements run through the C API (`tests/capi/api_diff.c`, which
//! `tests/capi/run.sh` compares against the real library: the C API's
//! `sqlite3_stmt_readonly` answers from the same code). The FTS results are
//! checked against the `sqlite3` shell when it is available.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const CASES: &[(&str, bool)] = &[
    ("SELECT 1", true),
    ("SELECT * FROM t", true),
    ("VALUES(1)", true),
    ("WITH x AS (SELECT 1) SELECT * FROM x", true),
    ("INSERT INTO t VALUES(1)", false),
    ("INSERT INTO t VALUES(1) RETURNING a", false),
    ("UPDATE t SET a=1", false),
    ("DELETE FROM t", false),
    ("WITH x AS (SELECT 1) DELETE FROM t", false),
    ("REPLACE INTO t VALUES(2)", false),
    ("CREATE TABLE u(x)", false),
    ("CREATE TABLE IF NOT EXISTS t(a)", false),
    ("CREATE TEMP TABLE tt(x)", false),
    ("CREATE INDEX i ON t(a)", false),
    ("DROP TABLE t", false),
    ("DROP TABLE IF EXISTS nosuch", false),
    ("CREATE VIEW v AS SELECT 1", false),
    ("ALTER TABLE t ADD COLUMN b", false),
    ("BEGIN", true),
    ("BEGIN IMMEDIATE", false),
    ("COMMIT", true),
    ("ROLLBACK", true),
    ("SAVEPOINT s", true),
    ("RELEASE s", true),
    ("END", true),
    ("ATTACH ':memory:' AS aux", true),
    ("DETACH aux", true),
    ("PRAGMA user_version", true),
    ("PRAGMA user_version=5", false),
    ("PRAGMA journal_mode", false),
    ("PRAGMA journal_mode=delete", false),
    ("PRAGMA table_info(t)", true),
    ("PRAGMA foreign_keys=ON", true),
    ("PRAGMA foreign_keys", true),
    ("PRAGMA cache_size=10", true),
    ("PRAGMA integrity_check", true),
    ("PRAGMA wal_checkpoint", false),
    ("PRAGMA optimize", false),
    ("PRAGMA schema_version", true),
    ("PRAGMA case_sensitive_like=1", true),
    ("VACUUM", false),
    ("ANALYZE", false),
    ("REINDEX", false),
    ("EXPLAIN SELECT 1", true),
    ("EXPLAIN INSERT INTO t VALUES(1)", false),
    ("EXPLAIN QUERY PLAN INSERT INTO t VALUES(1)", false),
    ("EXPLAIN CREATE TABLE z(a)", false),
    ("SELECT * FROM f", true),
    ("SELECT * FROM f WHERE f MATCH 'x'", true),
    ("INSERT INTO f VALUES('x')", false),
    ("INSERT INTO f(f) VALUES('optimize')", false),
    ("SELECT optimize(f3) FROM f3 LIMIT 1", true),
];

#[test]
fn readonly_matches_sqlite() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE t(a); CREATE VIRTUAL TABLE f USING fts5(a); \
         CREATE VIRTUAL TABLE f3 USING fts4(a);",
    )
    .unwrap();
    for &(sql, want) in CASES {
        assert_eq!(c.prepare(sql).unwrap().readonly(), want, "{sql}");
        assert_eq!(c.prepare_mut(sql).unwrap().readonly(), want, "{sql}");
    }
    // Nothing ran.
    let r = c.query("SELECT count(*) FROM t").unwrap();
    assert_eq!(r.rows, [[Value::Integer(0)]]);
}

fn sqlite3(script: &str) -> Option<String> {
    let v = Command::new("sqlite3").arg("--version").output().ok()?;
    if !String::from_utf8_lossy(&v.stdout).starts_with("3.55.") {
        return None;
    }
    let out = Command::new("sqlite3")
        .arg(":memory:")
        .arg(script)
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn rows_text(c: &mut Connection, sql: &str) -> String {
    let mut s = c.prepare_mut(sql).unwrap();
    let mut rows = s.query().unwrap();
    let mut out = String::new();
    while let Some(r) = rows.next().unwrap() {
        let cols: Vec<String> = r
            .to_vec()
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                Value::Integer(i) => i.to_string(),
                Value::Real(f) => f.to_string(),
                Value::Text(t) => t.to_string(),
                Value::Blob(_) => String::from("<blob>"),
            })
            .collect();
        out.push_str(&cols.join("|"));
        out.push('\n');
    }
    out
}

const SETUP: &str = "CREATE VIRTUAL TABLE f3 USING fts4(a); \
    INSERT INTO f3 VALUES('a b'); INSERT INTO f3 VALUES('b c'); INSERT INTO f3 VALUES('c d');";

const STEPS: &[&str] = &[
    "SELECT count(*) FROM f3_segdir",
    "SELECT optimize(f3) FROM f3 LIMIT 1",
    "SELECT count(*) FROM f3_segdir",
    "SELECT level, idx FROM f3_segdir",
    "PRAGMA integrity_check",
    "BEGIN",
    "CREATE VIRTUAL TABLE f5 USING fts5(x)",
    "CREATE VIRTUAL TABLE v USING fts5vocab(f5, row)",
    "INSERT INTO f5 VALUES('p q')",
    "SELECT * FROM v",
    "COMMIT",
    "SELECT * FROM v",
    // A re-run found by its text (the fast path) still flushes the
    // pending terms inside a transaction.
    "BEGIN",
    "INSERT INTO f5 VALUES('r')",
    "SELECT * FROM v",
    "COMMIT",
];

#[test]
fn query_select_whose_vtab_writes() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(SETUP).unwrap();
    let got: String = STEPS.iter().map(|sql| rows_text(&mut c, sql)).collect();
    let want = "3\nIndex optimized\n1\n0|0\nok\np|1|1\nq|1|1\np|1|1\nq|1|1\np|1|1\nq|1|1\nr|1|1\n";
    assert_eq!(got, want);
    let script = format!("{SETUP} {};", STEPS.join("; "));
    if let Some(o) = sqlite3(&script) {
        assert_eq!(got, o);
    }
}
