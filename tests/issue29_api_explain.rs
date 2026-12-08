//! Issue #29: `EXPLAIN` works for every statement kind, in SQLite's eight-column
//! shape, and `EXPLAIN QUERY PLAN` accepts every statement SQLite accepts it for.
//! Simple programs are compared opcode-for-opcode with the real `sqlite3`.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

const COLS: [&str; 8] = ["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"];

fn setup() -> Connection {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a, b)").unwrap();
    c.execute("CREATE INDEX ta ON t(a)").unwrap();
    c.execute("INSERT INTO t VALUES(1, 2)").unwrap();
    c
}

/// Render a listing as `addr|opcode|p1|p2|p3|p4|p5` lines (comment excluded).
fn render(rows: &[Vec<Value>]) -> String {
    rows.iter()
        .map(|r| {
            r[..7]
                .iter()
                .map(|v| match v {
                    Value::Integer(i) => i.to_string(),
                    Value::Text(t) => t.to_string(),
                    Value::Null => String::new(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn every_statement_kind_explains_without_running() {
    let c = setup();
    for sql in [
        "SELECT 1",
        "SELECT * FROM t",
        "SELECT * FROM t, t AS u WHERE t.a = u.b",
        "INSERT INTO t VALUES(3, 4)",
        "INSERT INTO t SELECT * FROM t",
        "UPDATE t SET a = 5",
        "DELETE FROM t",
        "CREATE TABLE x(y)",
        "CREATE INDEX tb ON t(b)",
        "CREATE VIEW v AS SELECT a FROM t",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END",
        "DROP TABLE t",
        "DROP INDEX ta",
        "ALTER TABLE t ADD COLUMN c",
        "PRAGMA user_version",
        "PRAGMA user_version = 7",
        "BEGIN",
        "COMMIT",
        "ROLLBACK",
        "SAVEPOINT s",
        "RELEASE s",
        "VACUUM",
        "ANALYZE",
        "REINDEX",
    ] {
        let r = c
            .query(&format!("EXPLAIN {sql}"))
            .unwrap_or_else(|e| panic!("EXPLAIN {sql}: {e}"));
        assert_eq!(r.columns, COLS, "{sql}");
        assert_eq!(r.rows[0][1], Value::Text("Init".into()), "{sql}");
        assert!(
            r.rows
                .iter()
                .any(|row| row[1] == Value::Text("Halt".into())),
            "{sql}"
        );
        for (i, row) in r.rows.iter().enumerate() {
            assert_eq!(row[0], Value::Integer(i as i64), "{sql}");
        }
        // EXPLAIN QUERY PLAN is accepted for every kind too (possibly empty).
        let q = c
            .query(&format!("EXPLAIN QUERY PLAN {sql}"))
            .unwrap_or_else(|e| panic!("EQP {sql}: {e}"));
        assert_eq!(q.columns, ["id", "parent", "notused", "detail"], "{sql}");
    }
    // Nothing was executed.
    assert_eq!(
        c.query("SELECT count(*) FROM t").unwrap().rows,
        [[Value::Integer(1)]]
    );
    assert!(c.query("SELECT * FROM x").is_err());
    assert_eq!(
        c.query("PRAGMA user_version").unwrap().rows,
        [[Value::Integer(0)]]
    );
}

#[test]
fn eqp_for_ctas_plans_its_select() {
    let c = setup();
    let r = c
        .query("EXPLAIN QUERY PLAN CREATE TABLE x AS SELECT * FROM t")
        .unwrap();
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][3], Value::Text("SCAN t".into()));
    // Statements SQLite plans as empty yield no rows, not an error.
    assert!(
        c.query("EXPLAIN QUERY PLAN CREATE TABLE y(z)")
            .unwrap()
            .rows
            .is_empty()
    );
}

#[test]
fn simple_programs_match_sqlite() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a, b)").unwrap();
    for sql in [
        "EXPLAIN SELECT 1",
        "EXPLAIN SELECT a FROM t",
        "EXPLAIN SELECT * FROM t",
        "EXPLAIN BEGIN",
        "EXPLAIN COMMIT",
        "EXPLAIN ROLLBACK",
    ] {
        let ours = render(&c.query(sql).unwrap().rows);
        let Ok(out) = Command::new("sqlite3")
            .arg("-list")
            .arg("-noheader")
            .arg(":memory:")
            .arg("CREATE TABLE t(a, b);")
            .arg(".explain off")
            .arg(sql)
            .output()
        else {
            return; // no oracle installed
        };
        // The CLI's list mode prints `addr|opcode|p1|p2|p3|p4|p5|comment`.
        let theirs = String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| l.splitn(8, '|').take(7).collect::<Vec<_>>().join("|"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(ours, theirs, "{sql}");
    }
}
