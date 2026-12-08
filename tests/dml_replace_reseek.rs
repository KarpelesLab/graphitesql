//! Two-pass UPDATE semantics around `OR REPLACE`, checked against sqlite3 3.55.0.
//!
//! SQLite collects the matching keys first, then re-seeks each one before
//! updating it (`OP_NotExists` / `OP_NotFound`): a row an earlier row's
//! `OR REPLACE` deleted is skipped, and a row rewritten meanwhile is updated
//! from its current values. A REPLACE-delete fires the victim's FK `ON DELETE`
//! actions before this row's own FK `ON UPDATE` actions run. The incremental
//! WITHOUT ROWID DML paths (no whole-table rewrite) must keep all of this.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};

fn col(c: &Connection, sql: &str) -> Vec<String> {
    c.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|r| match &r[0] {
            Value::Text(s) => s.to_string(),
            Value::Null => "NULL".into(),
            o => panic!("{o:?}"),
        })
        .collect()
}

fn run(sql: &str, q: &str) -> Vec<String> {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(sql).unwrap();
    col(&c, q)
}

#[test]
fn without_rowid_replace_chain_reseeks_moved_rows() {
    let q = "SELECT a||'|'||b FROM t ORDER BY a";
    let base = "CREATE TABLE t(a PRIMARY KEY, b) WITHOUT ROWID;
                INSERT INTO t VALUES(1,'x'),(2,'y'),(3,'z');";
    assert_eq!(
        run(&format!("{base} UPDATE OR REPLACE t SET a=a+1;"), q),
        ["4|x"]
    );
    assert_eq!(
        run(&format!("{base} UPDATE OR REPLACE t SET a=4-a;"), q),
        ["1|x", "2|y"]
    );
}

#[test]
fn rowid_replace_skips_rows_deleted_mid_statement() {
    let q = "SELECT k||'|'||j FROM w ORDER BY k";
    assert_eq!(
        run(
            "CREATE TABLE w(k INT, j TEXT, PRIMARY KEY(k,j));
             INSERT INTO w VALUES(45,'a'),(49,'a'),(53,'a'),(1,'b');
             UPDATE OR REPLACE w SET k=k+4 WHERE k%4=1;",
            q
        ),
        ["5|b", "49|a", "57|a"]
    );
    assert_eq!(
        run(
            "CREATE TABLE w(k INTEGER PRIMARY KEY, j TEXT);
             INSERT INTO w VALUES(45,'a'),(49,'b'),(53,'c'),(1,'d');
             UPDATE OR REPLACE w SET k=k+4 WHERE k%4=1;",
            q
        ),
        ["5|d", "57|a"]
    );
}

#[test]
fn replace_delete_cascades_before_update_actions() {
    for pk in [
        "id INTEGER PRIMARY KEY, u UNIQUE)",
        "id INT PRIMARY KEY, u UNIQUE) WITHOUT ROWID",
    ] {
        let mut c = Connection::open_memory().unwrap();
        c.execute_batch(&format!(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE p({pk};
             CREATE TABLE c(x REFERENCES p(u) ON DELETE CASCADE ON UPDATE CASCADE);
             INSERT INTO p VALUES(1,'a'),(2,'b');
             INSERT INTO c VALUES('a'),('b');
             UPDATE OR REPLACE p SET u='a' WHERE id=2;"
        ))
        .unwrap();
        // p(1,'a') was replaced (cascading c('a') away), then c('b') followed
        // p(2)'s key change to 'a'.
        assert_eq!(col(&c, "SELECT x FROM c"), ["a"], "{pk}");
        assert_eq!(col(&c, "SELECT id||u FROM p"), ["2a"], "{pk}");
    }
}

#[test]
fn without_rowid_upsert_checks_child_fk() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE p(k PRIMARY KEY) WITHOUT ROWID;
         CREATE TABLE c(a PRIMARY KEY, x REFERENCES p(k)) WITHOUT ROWID;
         INSERT INTO p VALUES(1); INSERT INTO c VALUES(1,1);",
    )
    .unwrap();
    let err = c
        .execute("INSERT INTO c VALUES(1,9) ON CONFLICT(a) DO UPDATE SET x=excluded.x")
        .unwrap_err();
    assert!(
        format!("{err}").contains("FOREIGN KEY constraint failed"),
        "{err}"
    );
    assert_eq!(col(&c, "SELECT CAST(x AS TEXT) FROM c"), ["1"]);
}
