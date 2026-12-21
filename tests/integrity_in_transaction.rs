//! `PRAGMA integrity_check` run inside an open write transaction.
//!
//! The write pager keeps the database header in memory and stamps it onto
//! page 1 only at commit (and rebuilds the auto-vacuum pointer map only then),
//! so mid-transaction page 1 still carries the committed freelist head/count.
//! An integrity check that read them from page 1 reported a healthy database
//! as damaged ("Freelist: size is 2 but should be 3") after a `CREATE TABLE`
//! took a page off the freelist — found by SQLite's trigger1-15.1/17.0, where
//! an earlier failed statement left a `BEGIN` open. Every check here must say
//! `ok`, and every output must match the sqlite3 3.55 oracle, across rollback
//! journal, WAL, in-memory and auto-vacuum databases.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::io::Write;
use std::process::{Command, Stdio};

/// Frees pages (two tables and an index dropped), then allocates from the
/// freelist inside transactions and savepoints, checking along the way.
const BODY: &[&str] = &[
    "CREATE TABLE t3(a,b)",
    "CREATE TABLE t4(x UNIQUE, b)",
    "INSERT INTO t4 VALUES(1,2)",
    "DROP TABLE t3",
    "DROP TABLE t4",
    "PRAGMA freelist_count",
    "BEGIN",
    "CREATE TABLE tA(a INTEGER PRIMARY KEY, b, c)",
    "INSERT INTO tA VALUES(1,2,3)",
    "PRAGMA freelist_count",
    "PRAGMA integrity_check",
    "SAVEPOINT s1",
    "CREATE TABLE tB(x)",
    "CREATE INDEX tBx ON tB(x)",
    "INSERT INTO tB VALUES(1),(2)",
    "PRAGMA integrity_check",
    "ROLLBACK TO s1",
    "PRAGMA integrity_check",
    "RELEASE s1",
    "PRAGMA integrity_check",
    "ROLLBACK",
    "PRAGMA integrity_check",
    "BEGIN",
    "CREATE TABLE tC(x)",
    "DROP TABLE tC",
    "PRAGMA integrity_check",
    "COMMIT",
    "PRAGMA integrity_check",
    "PRAGMA freelist_count",
];

fn render(v: &Value) -> String {
    match v {
        Value::Text(s) => s.to_string(),
        Value::Integer(i) => i.to_string(),
        other => format!("{other:?}"),
    }
}

/// Run `BODY` on `c`; the output lines of its PRAGMAs, in order.
fn run_graphite(c: &mut Connection) -> Vec<String> {
    let mut out = Vec::new();
    for s in BODY {
        if s.starts_with("PRAGMA") {
            let r = c.query(s).unwrap_or_else(|e| panic!("{s}: {e:?}"));
            for row in &r.rows {
                out.push(row.iter().map(render).collect::<Vec<_>>().join("|"));
            }
            if *s == "PRAGMA integrity_check" {
                assert_eq!(r.rows.len(), 1, "integrity_check: {:?}", r.rows);
                assert_eq!(render(&r.rows[0][0]), "ok", "after {out:?}");
            }
        } else {
            c.execute(s).unwrap_or_else(|e| panic!("{s}: {e:?}"));
        }
    }
    out
}

/// The same script through the sqlite3 CLI (`None` when it is missing).
fn run_oracle(db: &str, setup: &[&str]) -> Option<Vec<String>> {
    let mut child = Command::new("sqlite3")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let mut script = String::new();
    for s in setup {
        script.push_str(&format!("{s};\n"));
    }
    script.push_str("SELECT '---';\n");
    for s in BODY {
        script.push_str(&format!("{s};\n"));
    }
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.stderr.is_empty(),
        "sqlite3: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<String> = text.lines().map(String::from).collect();
    let at = lines.iter().position(|l| l == "---").expect("marker");
    Some(lines[at + 1..].to_vec())
}

fn tmp(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite_iit_{}_{name}.db", std::process::id()));
    p.to_string_lossy().into_owned()
}

fn remove(db: &str) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{db}{suffix}"));
    }
}

fn check(name: &str, setup: &[&str], file: bool) {
    let db = if file { tmp(name) } else { ":memory:".into() };
    if file {
        remove(&db);
    }
    let got = {
        let mut c = if file {
            Connection::create(&db).unwrap()
        } else {
            Connection::open_memory().unwrap()
        };
        for s in setup {
            c.execute(s).unwrap();
        }
        run_graphite(&mut c)
    };
    if file {
        remove(&db);
    }
    if let Some(want) = run_oracle(&db, setup) {
        assert_eq!(got, want, "{name}: graphitesql vs sqlite3");
    }
    if file {
        remove(&db);
    }
}

#[test]
fn rollback_journal_file() {
    check("rollback", &[], true);
}

#[test]
fn wal_file() {
    check("wal", &["PRAGMA journal_mode=WAL"], true);
}

#[test]
fn in_memory() {
    check("memory", &[], false);
}

#[test]
fn auto_vacuum_full_file() {
    check("avfull", &["PRAGMA auto_vacuum=FULL"], true);
}

#[test]
fn auto_vacuum_incremental_file() {
    check("avincr", &["PRAGMA auto_vacuum=INCREMENTAL"], true);
}

#[test]
fn auto_vacuum_in_memory() {
    check("avmem", &["PRAGMA auto_vacuum=FULL"], false);
}
