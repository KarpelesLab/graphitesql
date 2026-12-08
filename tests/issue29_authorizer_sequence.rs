//! Issue #29: the authorizer is called exactly like SQLite's — same actions,
//! arguments, database and trigger/view context, in the same order. The
//! expected sequences are the sqlite3 3.55.0 shell's `.auth on` output
//! (`authorizer: ACTION 'arg1' 'arg2' 'db' 'context'`) for each statement.
//!
//! Not covered (see `Connection::set_authorizer`): the internal statements of
//! `ALTER TABLE` / `VACUUM`, and the `FUNCTION` checks SQLite makes when it
//! codes a read of a column whose `DEFAULT` calls a function.
#![cfg(feature = "std")]

use graphitesql::Connection;
use std::cell::RefCell;
use std::rc::Rc;

const ACTIONS: [&str; 34] = [
    "",
    "CREATE_INDEX",
    "CREATE_TABLE",
    "CREATE_TEMP_INDEX",
    "CREATE_TEMP_TABLE",
    "CREATE_TEMP_TRIGGER",
    "CREATE_TEMP_VIEW",
    "CREATE_TRIGGER",
    "CREATE_VIEW",
    "DELETE",
    "DROP_INDEX",
    "DROP_TABLE",
    "DROP_TEMP_INDEX",
    "DROP_TEMP_TABLE",
    "DROP_TEMP_TRIGGER",
    "DROP_TEMP_VIEW",
    "DROP_TRIGGER",
    "DROP_VIEW",
    "INSERT",
    "PRAGMA",
    "READ",
    "SELECT",
    "TRANSACTION",
    "UPDATE",
    "ATTACH",
    "DETACH",
    "ALTER_TABLE",
    "REINDEX",
    "ANALYZE",
    "CREATE_VTABLE",
    "DROP_VTABLE",
    "FUNCTION",
    "SAVEPOINT",
    "RECURSIVE",
];

fn returns_rows(sql: &str) -> bool {
    let w = sql
        .trim_start()
        .split(|c: char| !c.is_ascii_alphabetic())
        .next()
        .unwrap_or("");
    let w = w.to_ascii_uppercase();
    match w.as_str() {
        "SELECT" | "VALUES" | "EXPLAIN" => true,
        "PRAGMA" => !sql.contains('='),
        "WITH" => !sql.to_ascii_uppercase().contains("DELETE"),
        _ => false,
    }
}

fn check(setup: &[&str], cases: &[(&str, &[&str])]) {
    let mut c = Connection::open_memory().unwrap();
    for s in setup {
        if returns_rows(s) {
            c.query(s).unwrap();
        } else {
            c.execute(s).unwrap();
        }
    }
    let log: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));
    let l = log.clone();
    c.set_authorizer(move |op, a1, a2, a3, a4| {
        let q = |s: Option<&str>| match s {
            Some(s) => format!("'{}'", s.replace('\'', "''")),
            None => "NULL".into(),
        };
        l.borrow_mut().push(format!(
            "{} {} {} {} {}",
            ACTIONS[op as usize],
            q(a1),
            q(a2),
            q(a3),
            q(a4)
        ));
        0
    });
    let mut bad = Vec::new();
    for (sql, want) in cases {
        log.borrow_mut().clear();
        let r = if returns_rows(sql) {
            c.query(sql).map(|_| ())
        } else {
            c.execute(sql).map(|_| ())
        };
        r.unwrap_or_else(|e| panic!("{sql}: {e}"));
        let got = log.borrow().clone();
        if got != *want {
            bad.push(format!("{sql}\n  want: {want:#?}\n  got:  {got:#?}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}
#[test]
fn selects() {
    check(
        &[
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);",
            "CREATE TABLE u(x,y);",
        ],
        &[
            (
                "WITH w AS (SELECT b FROM t) SELECT * FROM w;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' 'w'",
                    "SELECT NULL NULL NULL 'w'",
                ],
            ),
            (
                "WITH w AS (SELECT b FROM t) SELECT 1;",
                &["SELECT NULL NULL NULL NULL"],
            ),
            (
                "SELECT * FROM (SELECT b FROM t);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT * FROM (SELECT b FROM t) AS q;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT x FROM u, (SELECT b FROM t LIMIT 1) AS q;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT count(*) FROM t;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "FUNCTION NULL 'count' NULL NULL",
                    "READ 't' '' NULL NULL",
                ],
            ),
            (
                "SELECT b FROM t ORDER BY b, c, 1;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                ],
            ),
            (
                "SELECT b AS z FROM t GROUP BY z, a ORDER BY z;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                ],
            ),
            (
                "SELECT b FROM t UNION SELECT y FROM u ORDER BY 1;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 'u' 'y' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT rowid, a FROM t WHERE b IN (SELECT y FROM u);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT main.t.b FROM main.t;",
                &["SELECT NULL NULL NULL NULL", "READ 't' 'b' 'main' NULL"],
            ),
            (
                "SELECT 1 FROM main.t;",
                &["SELECT NULL NULL NULL NULL", "READ 't' '' 'main' NULL"],
            ),
            (
                "SELECT b AS z FROM t WHERE z > 0;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                ],
            ),
            (
                "WITH w AS (SELECT b FROM t) SELECT * FROM w, w AS w2;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' 'w'",
                    "READ 't' 'b' 'main' 'w'",
                    "SELECT NULL NULL NULL 'w'",
                    "SELECT NULL NULL NULL 'w'",
                ],
            ),
            (
                "SELECT * FROM u NATURAL JOIN u AS u2;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                ],
            ),
            (
                "SELECT x FROM u LIMIT abs(1) OFFSET 0;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "FUNCTION NULL 'abs' NULL NULL",
                    "READ 'u' 'x' 'main' NULL",
                ],
            ),
            (
                "SELECT 1 FROM t, u WHERE t.b=u.y;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                ],
            ),
            (
                "SELECT sum(a) OVER (ORDER BY b) FROM t;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "FUNCTION NULL 'sum' NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT y FROM u GROUP BY 1 ORDER BY 1;",
                &["SELECT NULL NULL NULL NULL", "READ 'u' 'y' 'main' NULL"],
            ),
            (
                "SELECT u.rowid, _rowid_, oid FROM u;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 'u' 'ROWID' 'main' NULL",
                    "READ 'u' 'ROWID' 'main' NULL",
                    "READ 'u' 'ROWID' 'main' NULL",
                    "READ 'u' '' NULL NULL",
                ],
            ),
            (
                "SELECT * FROM t LEFT JOIN u ON x=a WHERE y>0;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                ],
            ),
            (
                "SELECT max(b) FROM t;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "FUNCTION NULL 'max' NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                ],
            ),
            (
                "SELECT DISTINCT b FROM t;",
                &["SELECT NULL NULL NULL NULL", "READ 't' 'b' 'main' NULL"],
            ),
            (
                "SELECT * FROM (SELECT DISTINCT b FROM t);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT * FROM (SELECT count(*) AS n FROM t) WHERE n>0;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "FUNCTION NULL 'count' NULL NULL",
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' '' NULL NULL",
                ],
            ),
            (
                "WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i<3) SELECT i FROM r;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "SELECT NULL NULL NULL 'r'",
                    "RECURSIVE NULL NULL NULL 'r'",
                    "SELECT NULL NULL NULL 'r'",
                    "SELECT NULL NULL NULL 'r'",
                ],
            ),
            (
                "SELECT a FROM t WHERE a IN (1,2) AND b BETWEEN 1 AND c;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                ],
            ),
            (
                "SELECT CASE b WHEN 1 THEN c ELSE a END FROM t;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                ],
            ),
            (
                "SELECT * FROM sqlite_master;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 'sqlite_master' 'type' 'main' NULL",
                    "READ 'sqlite_master' 'name' 'main' NULL",
                    "READ 'sqlite_master' 'tbl_name' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'sql' 'main' NULL",
                ],
            ),
            (
                "SELECT name FROM sqlite_schema WHERE type=1;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 'sqlite_master' 'name' 'main' NULL",
                    "READ 'sqlite_master' 'type' 'main' NULL",
                ],
            ),
            (
                "VALUES(1),(2);",
                &["SELECT NULL NULL NULL NULL", "SELECT NULL NULL NULL NULL"],
            ),
            (
                "SELECT * FROM t WHERE EXISTS (SELECT 1 FROM u WHERE x=a);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                ],
            ),
            (
                "SELECT a FROM t WHERE EXISTS (SELECT 1 FROM u) AND b=(SELECT y FROM u);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                    "READ 'u' '' NULL NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT * FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE x=a);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT value FROM json_each('[1]'), t;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 'json_each' 'value' 'main' NULL",
                    "READ 't' '' NULL NULL",
                ],
            ),
            (
                "SELECT * FROM generate_series(1,3);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 'generate_series' 'value' 'main' NULL",
                ],
            ),
            (
                "VALUES(1),(2),(3);",
                &["SELECT NULL NULL NULL NULL", "SELECT NULL NULL NULL NULL"],
            ),
            (
                "INSERT INTO u VALUES(1,2),(3,4);",
                &["SELECT NULL NULL NULL NULL", "INSERT 'u' NULL 'main' NULL"],
            ),
            (
                "SELECT * FROM t WHERE a=1 OR b IN (SELECT x FROM u WHERE y=c);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
        ],
    );
}

#[test]
fn dml() {
    check(
        &[
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c DEFAULT (abs(-1)));",
            "CREATE TABLE u(x,y);",
            "CREATE TABLE w(p UNIQUE, q);",
            "CREATE TABLE e(a, b DEFAULT 5);",
            "CREATE VIEW v AS SELECT b, c AS cc FROM t;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO u VALUES(new.a, (SELECT max(x) FROM u)); SELECT new.c; UPDATE u SET y=new.b WHERE x=new.a; END;",
            "CREATE TRIGGER tr2 BEFORE UPDATE OF c ON t BEGIN DELETE FROM u WHERE x=new.a; END;",
            "CREATE TRIGGER tr3 AFTER DELETE ON u WHEN old.x > 0 BEGIN INSERT INTO e(a) VALUES(old.y); END;",
        ],
        &[
            (
                "INSERT INTO e VALUES(1, 2);",
                &["INSERT 'e' NULL 'main' NULL"],
            ),
            (
                "INSERT INTO e(a) VALUES(upper(1));",
                &[
                    "INSERT 'e' NULL 'main' NULL",
                    "FUNCTION NULL 'upper' NULL NULL",
                ],
            ),
            (
                "INSERT INTO e(a) SELECT y FROM u WHERE x>1;",
                &[
                    "INSERT 'e' NULL 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                    "READ 'u' 'y' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                ],
            ),
            (
                "INSERT INTO e DEFAULT VALUES;",
                &["INSERT 'e' NULL 'main' NULL"],
            ),
            (
                "UPDATE e SET b = a + 1, a=2 WHERE b = 1;",
                &[
                    "READ 'e' 'a' 'main' NULL",
                    "UPDATE 'e' 'b' 'main' NULL",
                    "UPDATE 'e' 'a' 'main' NULL",
                    "READ 'e' 'b' 'main' NULL",
                ],
            ),
            (
                "UPDATE u SET (x,y) = (SELECT a,b FROM e) WHERE y>0;",
                &[
                    "READ 'e' 'a' 'main' NULL",
                    "READ 'e' 'b' 'main' NULL",
                    "UPDATE 'u' 'x' 'main' NULL",
                    "UPDATE 'u' 'y' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            ("DELETE FROM e;", &["DELETE 'e' NULL 'main' NULL"]),
            (
                "DELETE FROM e WHERE b = 2;",
                &["DELETE 'e' NULL 'main' NULL", "READ 'e' 'b' 'main' NULL"],
            ),
            (
                "INSERT INTO w VALUES(1, 2) ON CONFLICT(p) DO UPDATE SET q = excluded.q+q WHERE p>0;",
                &[
                    "INSERT 'w' NULL 'main' NULL",
                    "READ 'w' 'p' 'main' NULL",
                    "READ 'w' 'q' 'main' NULL",
                    "UPDATE 'w' 'q' 'main' NULL",
                    "READ 'w' 'p' 'main' NULL",
                ],
            ),
            (
                "INSERT INTO e(a) VALUES(5) RETURNING a, b;",
                &[
                    "INSERT 'e' NULL 'main' NULL",
                    "READ 'e' 'a' 'main' NULL",
                    "READ 'e' 'b' 'main' NULL",
                ],
            ),
            (
                "DELETE FROM e WHERE a IN (SELECT x FROM u) RETURNING *;",
                &[
                    "DELETE 'e' NULL 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 'e' 'a' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                    "READ 'e' 'a' 'main' NULL",
                    "READ 'e' 'b' 'main' NULL",
                ],
            ),
            (
                "UPDATE u SET x=x+1 WHERE rowid>0;",
                &[
                    "READ 'u' 'x' 'main' NULL",
                    "UPDATE 'u' 'x' 'main' NULL",
                    "READ 'u' 'ROWID' 'main' NULL",
                ],
            ),
            (
                "INSERT INTO t(b) VALUES(9);",
                &[
                    "INSERT 't' NULL 'main' NULL",
                    "FUNCTION NULL 'abs' NULL NULL",
                    "INSERT 'u' NULL 'main' 'tr'",
                    "READ 't' 'a' 'main' 'tr'",
                    "FUNCTION NULL 'max' NULL 'tr'",
                    "READ 'u' 'x' 'main' 'tr'",
                    "SELECT NULL NULL NULL 'tr'",
                    "SELECT NULL NULL NULL 'tr'",
                    "READ 't' 'c' 'main' 'tr'",
                    "READ 't' 'b' 'main' 'tr'",
                    "UPDATE 'u' 'y' 'main' 'tr'",
                    "READ 'u' 'x' 'main' 'tr'",
                    "READ 't' 'a' 'main' 'tr'",
                ],
            ),
            (
                "UPDATE t SET c=1;",
                &[
                    "UPDATE 't' 'c' 'main' NULL",
                    "DELETE 'u' NULL 'main' 'tr2'",
                    "READ 'u' 'x' 'main' 'tr2'",
                    "READ 't' 'a' 'main' 'tr2'",
                    "READ 'u' 'x' 'main' 'tr3'",
                    "INSERT 'e' NULL 'main' 'tr3'",
                    "READ 'u' 'y' 'main' 'tr3'",
                ],
            ),
            (
                "DELETE FROM u WHERE x=1;",
                &[
                    "DELETE 'u' NULL 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 'u' 'x' 'main' 'tr3'",
                    "INSERT 'e' NULL 'main' 'tr3'",
                    "READ 'u' 'y' 'main' 'tr3'",
                ],
            ),
            (
                "CREATE TEMP TABLE tu(z);",
                &[
                    "INSERT 'sqlite_temp_master' NULL 'temp' NULL",
                    "CREATE_TEMP_TABLE 'tu' NULL 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'type' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'name' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'tbl_name' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'sql' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'ROWID' 'temp' NULL",
                ],
            ),
            (
                "INSERT INTO tu VALUES(1);",
                &["INSERT 'tu' NULL 'temp' NULL"],
            ),
            (
                "SELECT z FROM tu;",
                &["SELECT NULL NULL NULL NULL", "READ 'tu' 'z' 'temp' NULL"],
            ),
            (
                "UPDATE e AS q SET b=1 WHERE q.a=1;",
                &["UPDATE 'e' 'b' 'main' NULL", "READ 'e' 'a' 'main' NULL"],
            ),
            (
                "WITH c AS (SELECT 1 AS k) DELETE FROM e WHERE a IN (SELECT k FROM c);",
                &[
                    "DELETE 'e' NULL 'main' NULL",
                    "READ 'e' 'a' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                    "SELECT NULL NULL NULL 'c'",
                ],
            ),
            (
                "REPLACE INTO e VALUES(1,1);",
                &["INSERT 'e' NULL 'main' NULL"],
            ),
        ],
    );
}

#[test]
fn ddl() {
    check(
        &["CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);"],
        &[
            (
                "CREATE INDEX i1 ON t(b);",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_INDEX 'i1' 't' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "REINDEX 'i1' NULL 'main' NULL",
                ],
            ),
            (
                "CREATE UNIQUE INDEX i2 ON t(c, b) WHERE c>0;",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_INDEX 'i2' 't' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "REINDEX 'i2' NULL 'main' NULL",
                ],
            ),
            (
                "CREATE INDEX i3 ON t(b+c);",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_INDEX 'i3' 't' 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "READ 't' 'c' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "REINDEX 'i3' NULL 'main' NULL",
                ],
            ),
            ("CREATE INDEX IF NOT EXISTS i1 ON t(c);", &[]),
            (
                "CREATE TABLE x(p PRIMARY KEY, q UNIQUE);",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_TABLE 'x' NULL 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_INDEX 'sqlite_autoindex_x_1' 'x' 'main' NULL",
                    "READ 'x' 'p' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_INDEX 'sqlite_autoindex_x_2' 'x' 'main' NULL",
                    "READ 'x' 'q' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "UPDATE 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'main' NULL",
                    "READ 'sqlite_master' 'ROWID' 'main' NULL",
                ],
            ),
            (
                "CREATE TABLE y(p, q, PRIMARY KEY(p,q)) WITHOUT ROWID;",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_TABLE 'y' NULL 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_INDEX 'sqlite_autoindex_y_1' 'y' 'main' NULL",
                    "READ 'y' 'p' 'main' NULL",
                    "READ 'y' 'q' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "UPDATE 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'main' NULL",
                    "READ 'sqlite_master' 'ROWID' 'main' NULL",
                ],
            ),
            (
                "CREATE TABLE IF NOT EXISTS x(z);",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_TABLE 'x' NULL 'main' NULL",
                ],
            ),
            (
                "CREATE TABLE z AS SELECT b FROM t;",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_TABLE 'z' NULL 'main' NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                    "UPDATE 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'main' NULL",
                    "READ 'sqlite_master' 'ROWID' 'main' NULL",
                ],
            ),
            (
                "CREATE TABLE d(a DEFAULT (abs(-1)), b CHECK(length(b) > 0), c AS (lower(b)), CHECK(a<>b));",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_TABLE 'd' NULL 'main' NULL",
                    "FUNCTION NULL 'abs' NULL NULL",
                    "FUNCTION NULL 'length' NULL NULL",
                    "READ 'd' 'b' 'main' NULL",
                    "READ 'd' 'a' 'main' NULL",
                    "READ 'd' 'b' 'main' NULL",
                    "FUNCTION NULL 'lower' NULL NULL",
                    "READ 'd' 'b' 'main' NULL",
                    "UPDATE 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'main' NULL",
                    "READ 'sqlite_master' 'ROWID' 'main' NULL",
                ],
            ),
            (
                "CREATE TABLE ai(k INTEGER PRIMARY KEY AUTOINCREMENT, v);",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_TABLE 'ai' NULL 'main' NULL",
                    "UPDATE 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'main' NULL",
                    "READ 'sqlite_master' 'ROWID' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_TABLE 'sqlite_sequence' NULL 'main' NULL",
                    "UPDATE 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'main' NULL",
                    "READ 'sqlite_master' 'ROWID' 'main' NULL",
                ],
            ),
            (
                "CREATE VIEW v2 AS SELECT b FROM t;",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_VIEW 'v2' NULL 'main' NULL",
                    "UPDATE 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'main' NULL",
                    "READ 'sqlite_master' 'ROWID' 'main' NULL",
                ],
            ),
            (
                "CREATE TEMP VIEW tv AS SELECT 1;",
                &[
                    "INSERT 'sqlite_temp_master' NULL 'temp' NULL",
                    "CREATE_TEMP_VIEW 'tv' NULL 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'type' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'name' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'tbl_name' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'sql' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'ROWID' 'temp' NULL",
                ],
            ),
            (
                "CREATE TRIGGER tr BEFORE DELETE ON t BEGIN SELECT old.b; END;",
                &[
                    "CREATE_TRIGGER 'tr' 't' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                ],
            ),
            (
                "CREATE TEMP TRIGGER ttr AFTER UPDATE OF b ON t WHEN new.b > 0 BEGIN DELETE FROM x WHERE p = new.c; END;",
                &[
                    "CREATE_TEMP_TRIGGER 'ttr' 't' 'temp' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "INSERT 'sqlite_temp_master' NULL 'temp' NULL",
                ],
            ),
            (
                "CREATE TEMP TABLE tt(m UNIQUE);",
                &[
                    "INSERT 'sqlite_temp_master' NULL 'temp' NULL",
                    "CREATE_TEMP_TABLE 'tt' NULL 'temp' NULL",
                    "INSERT 'sqlite_temp_master' NULL 'temp' NULL",
                    "CREATE_TEMP_INDEX 'sqlite_autoindex_tt_1' 'tt' 'temp' NULL",
                    "READ 'tt' 'm' 'temp' NULL",
                    "INSERT 'sqlite_temp_master' NULL 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'type' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'name' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'tbl_name' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'sql' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'ROWID' 'temp' NULL",
                ],
            ),
            (
                "CREATE INDEX temp.ti ON tt(m);",
                &[
                    "INSERT 'sqlite_temp_master' NULL 'temp' NULL",
                    "CREATE_TEMP_INDEX 'ti' 'tt' 'temp' NULL",
                    "READ 'tt' 'm' 'temp' NULL",
                    "INSERT 'sqlite_temp_master' NULL 'temp' NULL",
                    "REINDEX 'ti' NULL 'temp' NULL",
                ],
            ),
            (
                "DROP INDEX ti;",
                &[
                    "DELETE 'sqlite_temp_master' NULL 'temp' NULL",
                    "DROP_TEMP_INDEX 'ti' 'tt' 'temp' NULL",
                    "DELETE 'sqlite_temp_master' NULL 'temp' NULL",
                    "READ 'sqlite_temp_master' 'name' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'type' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                ],
            ),
            (
                "DROP TABLE tt;",
                &[
                    "DELETE 'sqlite_temp_master' NULL 'temp' NULL",
                    "DROP_TEMP_TABLE 'tt' NULL 'temp' NULL",
                    "DELETE 'tt' NULL 'temp' NULL",
                    "DELETE 'sqlite_temp_master' NULL 'temp' NULL",
                    "READ 'sqlite_temp_master' 'tbl_name' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'type' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                    "UPDATE 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'rootpage' 'temp' NULL",
                ],
            ),
            (
                "DROP TABLE x;",
                &[
                    "DELETE 'sqlite_master' NULL 'main' NULL",
                    "DROP_TABLE 'x' NULL 'main' NULL",
                    "DELETE 'x' NULL 'main' NULL",
                    "DELETE 'sqlite_master' NULL 'main' NULL",
                    "READ 'sqlite_master' 'tbl_name' 'main' NULL",
                    "READ 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                ],
            ),
            (
                "DROP TABLE t;",
                &[
                    "DELETE 'sqlite_master' NULL 'main' NULL",
                    "DROP_TABLE 't' NULL 'main' NULL",
                    "DELETE 't' NULL 'main' NULL",
                    "DROP_TEMP_TRIGGER 'ttr' 't' 'temp' NULL",
                    "DELETE 'sqlite_temp_master' NULL 'temp' NULL",
                    "DELETE 'sqlite_temp_master' NULL 'temp' NULL",
                    "READ 'sqlite_temp_master' 'name' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'type' 'temp' NULL",
                    "DROP_TRIGGER 'tr' 't' 'main' NULL",
                    "DELETE 'sqlite_master' NULL 'main' NULL",
                    "DELETE 'sqlite_master' NULL 'main' NULL",
                    "READ 'sqlite_master' 'name' 'main' NULL",
                    "READ 'sqlite_master' 'type' 'main' NULL",
                    "DELETE 'sqlite_master' NULL 'main' NULL",
                    "READ 'sqlite_master' 'tbl_name' 'main' NULL",
                    "READ 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                ],
            ),
            (
                "DROP VIEW tv;",
                &[
                    "DELETE 'sqlite_temp_master' NULL 'temp' NULL",
                    "DROP_TEMP_VIEW 'tv' NULL 'temp' NULL",
                    "DELETE 'tv' NULL 'temp' NULL",
                    "DELETE 'sqlite_temp_master' NULL 'temp' NULL",
                    "READ 'sqlite_temp_master' 'tbl_name' 'temp' NULL",
                    "READ 'sqlite_temp_master' 'type' 'temp' NULL",
                ],
            ),
            ("DROP INDEX IF EXISTS nope;", &[]),
            ("DROP TABLE IF EXISTS nope;", &[]),
            (
                "DROP TABLE ai;",
                &[
                    "DELETE 'sqlite_master' NULL 'main' NULL",
                    "DROP_TABLE 'ai' NULL 'main' NULL",
                    "DELETE 'ai' NULL 'main' NULL",
                    "DELETE 'sqlite_sequence' NULL 'main' NULL",
                    "READ 'sqlite_sequence' 'name' 'main' NULL",
                    "DELETE 'sqlite_master' NULL 'main' NULL",
                    "READ 'sqlite_master' 'tbl_name' 'main' NULL",
                    "READ 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "READ 'sqlite_master' 'rootpage' 'main' NULL",
                ],
            ),
            (
                "PRAGMA table_info(z);",
                &["PRAGMA 'table_info' 'z' NULL NULL"],
            ),
            (
                "PRAGMA user_version = 5;",
                &["PRAGMA 'user_version' '5' NULL NULL"],
            ),
            (
                "PRAGMA main.cache_size = -100;",
                &["PRAGMA 'cache_size' '-100' 'main' NULL"],
            ),
            ("PRAGMA encoding;", &["PRAGMA 'encoding' NULL NULL NULL"]),
            ("BEGIN;", &["TRANSACTION 'BEGIN' NULL NULL NULL"]),
            ("SAVEPOINT s1;", &["SAVEPOINT 'BEGIN' 's1' NULL NULL"]),
            ("ROLLBACK TO s1;", &["SAVEPOINT 'ROLLBACK' 's1' NULL NULL"]),
            ("RELEASE s1;", &["SAVEPOINT 'RELEASE' 's1' NULL NULL"]),
            ("COMMIT;", &["TRANSACTION 'COMMIT' NULL NULL NULL"]),
            (
                "ATTACH ':memory:' AS aux;",
                &["ATTACH ':memory:' NULL NULL NULL"],
            ),
            (
                "CREATE TABLE aux.at(k);",
                &[
                    "INSERT 'sqlite_master' NULL 'aux' NULL",
                    "CREATE_TABLE 'at' NULL 'aux' NULL",
                    "UPDATE 'sqlite_master' 'type' 'aux' NULL",
                    "UPDATE 'sqlite_master' 'name' 'aux' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'aux' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'aux' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'aux' NULL",
                    "READ 'sqlite_master' 'ROWID' 'aux' NULL",
                ],
            ),
            (
                "INSERT INTO aux.at VALUES(1);",
                &["INSERT 'at' NULL 'aux' NULL"],
            ),
            (
                "SELECT * FROM at;",
                &["SELECT NULL NULL NULL NULL", "READ 'at' 'k' 'aux' NULL"],
            ),
            (
                "DROP TABLE aux.at;",
                &[
                    "DELETE 'sqlite_master' NULL 'aux' NULL",
                    "DROP_TABLE 'at' NULL 'aux' NULL",
                    "DELETE 'at' NULL 'aux' NULL",
                    "DELETE 'sqlite_master' NULL 'aux' NULL",
                    "READ 'sqlite_master' 'tbl_name' 'aux' NULL",
                    "READ 'sqlite_master' 'type' 'aux' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'aux' NULL",
                    "READ 'sqlite_master' 'rootpage' 'aux' NULL",
                ],
            ),
            ("DETACH aux;", &["DETACH 'aux' NULL NULL NULL"]),
            (
                "REINDEX;",
                &["REINDEX 'sqlite_autoindex_y_1' NULL 'main' NULL"],
            ),
            (
                "CREATE INDEX zi ON z(b);",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_INDEX 'zi' 'z' 'main' NULL",
                    "READ 'z' 'b' 'main' NULL",
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "REINDEX 'zi' NULL 'main' NULL",
                ],
            ),
            ("REINDEX z;", &["REINDEX 'zi' NULL 'main' NULL"]),
            ("REINDEX zi;", &["REINDEX 'zi' NULL 'main' NULL"]),
            (
                "ANALYZE;",
                &[
                    "INSERT 'sqlite_master' NULL 'main' NULL",
                    "CREATE_TABLE 'sqlite_stat1' NULL 'main' NULL",
                    "UPDATE 'sqlite_master' 'type' 'main' NULL",
                    "UPDATE 'sqlite_master' 'name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'tbl_name' 'main' NULL",
                    "UPDATE 'sqlite_master' 'rootpage' 'main' NULL",
                    "UPDATE 'sqlite_master' 'sql' 'main' NULL",
                    "READ 'sqlite_master' 'ROWID' 'main' NULL",
                    "ANALYZE 'd' NULL 'main' NULL",
                    "ANALYZE 'z' NULL 'main' NULL",
                    "ANALYZE 'y' NULL 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                    "READ 'sqlite_stat1' 'tbl' 'main' NULL",
                    "READ 'sqlite_stat1' 'idx' 'main' NULL",
                    "READ 'sqlite_stat1' 'stat' 'main' NULL",
                ],
            ),
            (
                "ANALYZE z;",
                &[
                    "DELETE 'sqlite_stat1' NULL 'main' NULL",
                    "READ 'sqlite_stat1' 'tbl' 'main' NULL",
                    "ANALYZE 'z' NULL 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                    "READ 'sqlite_stat1' 'tbl' 'main' NULL",
                    "READ 'sqlite_stat1' 'idx' 'main' NULL",
                    "READ 'sqlite_stat1' 'stat' 'main' NULL",
                ],
            ),
            (
                "EXPLAIN QUERY PLAN SELECT b FROM z;",
                &["SELECT NULL NULL NULL NULL", "READ 'z' 'b' 'main' NULL"],
            ),
        ],
    );
}

#[test]
fn views_triggers_subqueries() {
    check(
        &[
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);",
            "CREATE TABLE u(x,y);",
            "CREATE INDEX i1 ON t(b);",
            "CREATE INDEX i2 ON t(c);",
            "CREATE VIEW v AS SELECT b, c FROM t;",
            "CREATE VIEW vv AS SELECT b FROM v WHERE c>0;",
            "CREATE TRIGGER tr1 AFTER INSERT ON t BEGIN INSERT INTO u VALUES(1,2); END;",
            "CREATE TRIGGER tr2 AFTER INSERT ON t BEGIN DELETE FROM u WHERE x=new.b; END;",
            "CREATE TRIGGER tu AFTER INSERT ON u BEGIN UPDATE t SET c=new.y WHERE a=new.x; END;",
            "CREATE TEMP TRIGGER ttr AFTER INSERT ON t BEGIN SELECT new.a; END;",
            "ANALYZE;",
        ],
        &[
            (
                "SELECT * FROM vv;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' 'v'",
                    "READ 't' 'c' 'main' 'v'",
                    "READ 'v' 'b' 'main' 'vv'",
                    "READ 'v' 'c' 'main' 'vv'",
                    "READ 'vv' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL 'vv'",
                    "SELECT NULL NULL NULL 'v'",
                ],
            ),
            (
                "SELECT count(*) FROM vv;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' 'v'",
                    "READ 't' 'c' 'main' 'v'",
                    "READ 'v' 'b' 'main' 'vv'",
                    "READ 'v' 'c' 'main' 'vv'",
                    "FUNCTION NULL 'count' NULL NULL",
                    "SELECT NULL NULL NULL 'vv'",
                    "SELECT NULL NULL NULL 'v'",
                ],
            ),
            (
                "INSERT INTO t(b) VALUES(1);",
                &[
                    "INSERT 't' NULL 'main' NULL",
                    "SELECT NULL NULL NULL 'ttr'",
                    "READ 't' 'a' 'main' 'ttr'",
                    "DELETE 'u' NULL 'main' 'tr2'",
                    "READ 'u' 'x' 'main' 'tr2'",
                    "READ 't' 'b' 'main' 'tr2'",
                    "INSERT 'u' NULL 'main' 'tr1'",
                    "READ 'u' 'y' 'main' 'tu'",
                    "UPDATE 't' 'c' 'main' 'tu'",
                    "READ 't' 'a' 'main' 'tu'",
                    "READ 'u' 'x' 'main' 'tu'",
                ],
            ),
            (
                "SELECT b FROM v GROUP BY b;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' 'v'",
                    "READ 't' 'c' 'main' 'v'",
                    "READ 'v' 'b' 'main' NULL",
                    "READ 'v' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL 'v'",
                ],
            ),
            (
                "SELECT * FROM (SELECT b, count(*) FROM t GROUP BY b);",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "FUNCTION NULL 'count' NULL NULL",
                    "READ 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
            (
                "SELECT x FROM u WHERE x IN (SELECT a FROM t) ORDER BY y;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 'u' 'y' 'main' NULL",
                ],
            ),
            (
                "SELECT (SELECT max(a) FROM t WHERE a<u.x) AS m FROM u ORDER BY m;",
                &[
                    "SELECT NULL NULL NULL NULL",
                    "FUNCTION NULL 'max' NULL NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                    "READ 't' '' NULL NULL",
                ],
            ),
            (
                "UPDATE t SET b = (SELECT y FROM u WHERE x = t.a);",
                &[
                    "READ 'u' 'y' 'main' NULL",
                    "READ 'u' 'x' 'main' NULL",
                    "READ 't' 'a' 'main' NULL",
                    "UPDATE 't' 'b' 'main' NULL",
                    "SELECT NULL NULL NULL NULL",
                ],
            ),
        ],
    );
}

/// A denied column read or function fails with SQLite's messages.
#[test]
fn denials_use_sqlites_messages() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a, b)").unwrap();
    c.execute("CREATE TEMP TABLE tt(z)").unwrap();
    c.set_authorizer(|op, _a1, a2, _db, _ctx| {
        let deny = (op == graphitesql::exec::auth_action::READ && matches!(a2, Some("b" | "z")))
            || (op == graphitesql::exec::auth_action::FUNCTION && a2 == Some("abs"));
        deny as i32
    });
    let err = |c: &Connection, sql: &str| c.query(sql).unwrap_err().to_string();
    assert_eq!(
        err(&c, "SELECT b FROM t"),
        "error: access to t.b is prohibited"
    );
    assert_eq!(
        err(&c, "SELECT z FROM tt"),
        "error: access to temp.tt.z is prohibited"
    );
    assert_eq!(
        err(&c, "SELECT abs(1)"),
        "error: not authorized to use function: abs"
    );
    assert!(c.query("SELECT a FROM t").is_ok());
}
