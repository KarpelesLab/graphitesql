//! A runaway recursive trigger, or a self-referential `ON DELETE CASCADE`
//! chain, must fail cleanly with SQLite's "triggers nested too deep" — never
//! overflow the native stack and abort the process.
//!
//! SQLite 3.55 allows `SQLITE_MAX_TRIGGER_DEPTH` (1000) nested trigger
//! programs; the VM keeps its frames on the heap like SQLite and so has the
//! same limit. The legacy tree-walking executor recurses natively and caps
//! the depth lower (`MAX_TRIGGER_DEPTH`) to stay stack-safe. Bounded/shallow
//! cascades — the realistic case — run to completion on both.

#![cfg(feature = "std")]

use graphitesql::Connection;

fn err_of(sql: &str) -> String {
    let mut c = Connection::open_memory().unwrap();
    match c.execute_batch(sql) {
        Ok(()) => panic!("expected an error, statement succeeded"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn runaway_recursive_trigger_errors_not_crashes() {
    let e = err_of(
        "PRAGMA recursive_triggers=ON;
         CREATE TABLE t(a INTEGER PRIMARY KEY);
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t VALUES(NEW.a+1); END;
         INSERT INTO t VALUES(1);",
    );
    assert!(
        e.contains("triggers nested too deep"),
        "unexpected error: {e}"
    );
}

/// A self-referential ON DELETE CASCADE chain of `n` rows below the root.
fn cascade_chain(n: usize) -> String {
    format!(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE t(id INTEGER PRIMARY KEY, parent REFERENCES t ON DELETE CASCADE);
         INSERT INTO t VALUES(1,NULL);
         WITH RECURSIVE s(i) AS (SELECT 2 UNION ALL SELECT i+1 FROM s WHERE i<{n})
           INSERT INTO t SELECT i, i-1 FROM s;
         DELETE FROM t WHERE id=1;"
    )
}

#[test]
fn runaway_fk_cascade_errors_not_crashes() {
    // Deleting the root cascades down the whole chain, one nested trigger
    // program per link: past SQLite's 1000 levels this fails (as sqlite3
    // 3.55 does), on either engine.
    let e = err_of(&cascade_chain(1100));
    assert!(
        e.contains("triggers nested too deep"),
        "unexpected error: {e}"
    );
}

#[test]
fn deep_fk_cascade_matches_sqlite() {
    // sqlite3 3.55 runs a 600-link cascade to completion (the limit is
    // 1000). The VM matches; the legacy executor's stack-safety cap is
    // lower, so there it must fail cleanly instead.
    let mut c = Connection::open_memory().unwrap();
    let r = c.execute_batch(&cascade_chain(600));
    if c.use_vm() {
        r.unwrap();
        let n = c.query("SELECT count(*) FROM t").unwrap().rows[0][0].clone();
        assert_eq!(n, graphitesql::Value::Integer(0));
    } else {
        let e = r.expect_err("legacy cap").to_string();
        assert!(
            e.contains("triggers nested too deep"),
            "unexpected error: {e}"
        );
    }
}

#[test]
fn bounded_recursive_trigger_still_runs() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(
        "PRAGMA recursive_triggers=ON;
         CREATE TABLE t(a INTEGER PRIMARY KEY);
         CREATE TRIGGER tr AFTER INSERT ON t WHEN NEW.a<5
           BEGIN INSERT INTO t VALUES(NEW.a+1); END;
         INSERT INTO t VALUES(1);",
    )
    .unwrap();
    let n = c.query("SELECT count(*) FROM t").unwrap().rows[0][0].clone();
    assert_eq!(n, graphitesql::Value::Integer(5));
}

#[test]
fn bounded_fk_cascade_still_runs() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE t(id INTEGER PRIMARY KEY, parent REFERENCES t ON DELETE CASCADE);
         INSERT INTO t VALUES(1,NULL),(2,1),(3,2),(4,3);
         DELETE FROM t WHERE id=1;",
    )
    .unwrap();
    let n = c.query("SELECT count(*) FROM t").unwrap().rows[0][0].clone();
    assert_eq!(n, graphitesql::Value::Integer(0));
}
