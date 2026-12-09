//! Parity gate for the fourth DDL batch of the SQLite-port VM: the rows of
//! the fallback census that were DDL, routing or name resolution —
//! `PRAGMA case_sensitive_like` (the connection's re-registered `like`,
//! which is no longer a constant function and plans the LIKE optimization
//! case-sensitively), trigger bodies with a step that is not DML, the
//! constraint scan of `ALTER TABLE … ADD COLUMN` (`pragma_quick_check` /
//! `sqlite_check_type` over the reloaded schema), `ANALYZE temp`, `VACUUM`
//! of an attached database and `PRAGMA table_info` of `sqlite_dbpage`.
//!
//! Every script runs in the `graphitesql` shell with the VM on and the
//! fallback census on stderr (`GRAPHITESQL_VM_TRACE=1`), and in the real
//! `sqlite3` 3.55.0: the outputs (errors, carets and rows) must be equal,
//! so a statement that fell back to the legacy engine fails the test.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn run(bin: &str, script: &str, graphite: bool) -> String {
    let mut cmd = Command::new(bin);
    cmd.arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if graphite {
        cmd.env("GRAPHITESQL_VM", "1")
            .env("GRAPHITESQL_VM_TRACE", "1");
    }
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

/// Each statement of `cases` after `setup`, on a fresh database, in both
/// shells.
fn parity(setup: &str, cases: &[&str]) {
    if !sqlite3_available() {
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let mut failures = Vec::new();
    for case in cases {
        let script = format!("{setup}\n{case}\n");
        let want = run("sqlite3", &script, false);
        let got = run(g, &script, true);
        if want != got {
            failures.push(format!(
                "--- {case}\n=== sqlite3:\n{want}=== graphitesql:\n{got}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn case_sensitive_like() {
    parity(
        "CREATE TABLE t(a TEXT); CREATE INDEX ix ON t(a);
         INSERT INTO t VALUES('abc'),('ABC'),('aBd'),('Abc');
         CREATE TABLE u(b TEXT COLLATE NOCASE); CREATE INDEX iu ON u(b);
         INSERT INTO u VALUES('abc'),('ABC');
         CREATE TABLE w(x);",
        &[
            "PRAGMA case_sensitive_like=ON; SELECT 'A' LIKE 'a', 'a' LIKE 'a', like('a%','AB'), \
             like('a%','ab','x'), 'A' GLOB 'a';",
            "PRAGMA case_sensitive_like=ON; SELECT a FROM t WHERE a LIKE 'a%' ORDER BY a;",
            "PRAGMA case_sensitive_like=ON; EXPLAIN QUERY PLAN SELECT a FROM t WHERE a LIKE 'a%';",
            "PRAGMA case_sensitive_like=ON; EXPLAIN SELECT a FROM t WHERE a LIKE 'a%';",
            "PRAGMA case_sensitive_like=ON; EXPLAIN QUERY PLAN SELECT * FROM u WHERE b LIKE 'a%';",
            "PRAGMA case_sensitive_like=ON; SELECT b FROM u WHERE b LIKE 'a%' ORDER BY b;",
            "PRAGMA case_sensitive_like=ON; SELECT a FROM t WHERE a LIKE 'a%' ESCAPE 'x';",
            "PRAGMA case_sensitive_like=ON; SELECT a FROM t WHERE a GLOB 'a*';",
            // The re-registered `like` is not constant: never factored out.
            "PRAGMA case_sensitive_like=ON; EXPLAIN SELECT 'A' LIKE 'a';",
            "PRAGMA case_sensitive_like=OFF; EXPLAIN SELECT 'A' LIKE 'a';",
            "PRAGMA case_sensitive_like=OFF; SELECT 'A' LIKE 'a';",
            "PRAGMA case_sensitive_like=OFF; EXPLAIN QUERY PLAN SELECT * FROM u WHERE b LIKE 'a%';",
            "PRAGMA case_sensitive_like=ON; CREATE INDEX ix2 ON t(a LIKE 'x');",
            "PRAGMA case_sensitive_like=ON; CREATE TABLE g(a, b AS (a LIKE 'x'));",
            "PRAGMA case_sensitive_like=ON; CREATE TABLE c(x CHECK(x LIKE 'a%')); \
             INSERT INTO c VALUES('a'); INSERT INTO c VALUES('A'); SELECT * FROM c;",
            "PRAGMA case_sensitive_like=ON; \
             CREATE TRIGGER trg AFTER INSERT ON t BEGIN INSERT INTO w VALUES(new.a LIKE 'A%'); END; \
             INSERT INTO t VALUES('Abd'), ('abd'); SELECT * FROM w;",
            "PRAGMA case_sensitive_like=ON; SELECT a FROM t WHERE a LIKE 'a%' ORDER BY a; \
             PRAGMA case_sensitive_like=OFF; SELECT a FROM t WHERE a LIKE 'a%' ORDER BY a;",
            "PRAGMA case_sensitive_like=ON; UPDATE t SET a = a || '!' WHERE a LIKE 'A%'; \
             DELETE FROM t WHERE a LIKE 'a%'; SELECT a FROM t ORDER BY a;",
            "PRAGMA case_sensitive_like=ON; \
             SELECT count(*) FROM t WHERE a LIKE (SELECT 'a%');",
        ],
    );
}

#[test]
fn trigger_body_steps() {
    parity(
        "CREATE TABLE t(a);",
        &[
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN PRAGMA foo; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; VACUUM; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN EXPLAIN SELECT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN CREATE TABLE x(a); END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN\n  INSERT INTO t VALUES(1);\n  attach 'x' as y;\nEND;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a=1 ORDER BY a; PRAGMA x; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN PRAGMA x; UPDATE t SET a=1 ORDER BY a; END;",
            "CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN BEGIN; END;",
            "CREATE TRIGGER tr AFTER INSERT ON nosuch BEGIN PRAGMA foo; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN END;",
            "CREATE TRIGGER tr AFTER UPDATE ON t BEGIN END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN ALTER TABLE t ADD c; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN ANALYZE; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN COMMIT; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN ROLLBACK; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SAVEPOINT s; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN RELEASE s; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN REINDEX; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DETACH y; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DROP TABLE t; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN PRAGMA foo; INSERT INTO t VALUES(1) RETURNING a; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN PRAGMA foo; UPDATE main.t SET a=1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t VALUES(1) RETURNING a; PRAGMA foo; END;",
            "CREATE TRIGGER IF NOT EXISTS tr AFTER INSERT ON t BEGIN DROP TABLE t; END; \
             SELECT count(*) FROM sqlite_master;",
        ],
    );
}

#[test]
fn add_column_constraint_scan() {
    parity(
        "CREATE TABLE t(a); INSERT INTO t VALUES(1);
         CREATE TABLE e(a);
         CREATE TABLE s(a INT) STRICT; INSERT INTO s VALUES(1);",
        &[
            "ALTER TABLE t ADD COLUMN c TEXT DEFAULT 'hi' CHECK(c<>''); SELECT * FROM t; \
             PRAGMA integrity_check;",
            "ALTER TABLE t ADD COLUMN d TEXT DEFAULT '' CHECK(d<>''); SELECT * FROM t; \
             SELECT sql FROM sqlite_master WHERE name='t'; PRAGMA integrity_check;",
            "ALTER TABLE t ADD COLUMN c DEFAULT 2, CHECK(c>1);",
            "ALTER TABLE t ADD COLUMN e AS (a+1) NOT NULL; SELECT * FROM t;",
            "ALTER TABLE t ADD COLUMN f AS (NULL) NOT NULL; SELECT sql FROM sqlite_master;",
            "ALTER TABLE e ADD COLUMN d TEXT DEFAULT '' CHECK(d<>''); SELECT sql FROM sqlite_master \
             WHERE name='e';",
            "ALTER TABLE s ADD COLUMN b INT DEFAULT 'x';",
            "ALTER TABLE s ADD COLUMN b INT DEFAULT 5; SELECT * FROM s;",
            "ALTER TABLE s ADD COLUMN c TEXT AS (a);",
            "ALTER TABLE s ADD COLUMN c INTEGER AS (a*2); SELECT * FROM s;",
            "ALTER TABLE s ADD COLUMN d REAL DEFAULT 1; SELECT * FROM s;",
            "ALTER TABLE s ADD COLUMN e TEXT DEFAULT 1.5; SELECT * FROM s;",
            "ALTER TABLE s ADD COLUMN e BLOB DEFAULT x'01'; SELECT typeof(e) FROM s;",
            "DELETE FROM s; ALTER TABLE s ADD COLUMN b INT DEFAULT 'x'; SELECT sql FROM sqlite_master \
             WHERE name='s';",
            "ALTER TABLE t ADD COLUMN d TEXT DEFAULT '' CHECK(d<>''); \
             EXPLAIN SELECT a FROM t; EXPLAIN SELECT a FROM e;",
            "ALTER TABLE t ADD COLUMN c TEXT DEFAULT 'x' CHECK(c<>''); \
             ALTER TABLE t ADD COLUMN d INT DEFAULT 0 CHECK(d>0); SELECT * FROM t;",
            "CREATE TABLE p(id INTEGER PRIMARY KEY); INSERT INTO p VALUES(1); \
             ALTER TABLE p ADD COLUMN q CHECK(q IS NULL OR q>0); SELECT * FROM p;",
        ],
    );
}

#[test]
fn temp_and_attached_maintenance() {
    parity(
        "CREATE TABLE t(a); INSERT INTO t VALUES(1);",
        &[
            "ANALYZE temp; SELECT name FROM temp.sqlite_master;",
            "CREATE TEMP TABLE tt(a); CREATE INDEX temp.ti ON tt(a); \
             INSERT INTO tt VALUES(1),(1),(2); ANALYZE temp; SELECT * FROM temp.sqlite_stat1;",
            "ATTACH ':memory:' AS aux; CREATE TABLE aux.x(a); INSERT INTO aux.x VALUES(1),(2); \
             DELETE FROM aux.x WHERE a=1; VACUUM aux; SELECT * FROM aux.x; \
             EXPLAIN SELECT * FROM aux.x; EXPLAIN SELECT * FROM t; PRAGMA aux.integrity_check;",
            "ATTACH ':memory:' AS aux; VACUUM nope;",
        ],
    );
}

#[test]
fn pragma_on_eponymous_schema_tables() {
    parity(
        "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT); ANALYZE;",
        &[
            "PRAGMA table_info(sqlite_dbpage);",
            "PRAGMA table_xinfo(sqlite_dbpage);",
            "PRAGMA main.table_info(sqlite_dbpage);",
            "PRAGMA table_info(sqlite_nope);",
            "PRAGMA table_info(sqlite_stat1);",
            "PRAGMA table_info(sqlite_sequence);",
            "PRAGMA index_list(sqlite_dbpage);",
            "SELECT * FROM pragma_table_info('sqlite_dbpage');",
        ],
    );
}

#[test]
fn alter_table_in_attached_and_temp() {
    parity(
        "ATTACH ':memory:' AS aux;
         CREATE TABLE aux.t(a, b); INSERT INTO aux.t VALUES(1,2);
         CREATE TABLE t(x);
         CREATE INDEX aux.ti ON t(b);
         CREATE VIEW aux.v AS SELECT a, b FROM t;
         CREATE TRIGGER aux.tr AFTER INSERT ON t BEGIN UPDATE t SET b = new.b + 1 WHERE a = new.a; END;
         CREATE TEMP TABLE tt(p, q);
         CREATE TEMP VIEW tv AS SELECT p FROM tt;
         CREATE TEMP TRIGGER ttr AFTER INSERT ON tt BEGIN SELECT q FROM tt; END;",
        &[
            "ALTER TABLE aux.t ADD COLUMN c INT DEFAULT 7; SELECT * FROM aux.t; \
             SELECT sql FROM aux.sqlite_master ORDER BY name;",
            "ALTER TABLE aux.t RENAME COLUMN b TO bb; SELECT sql FROM aux.sqlite_master ORDER BY name;",
            "ALTER TABLE aux.t RENAME TO t2; SELECT sql FROM aux.sqlite_master ORDER BY name; \
             SELECT * FROM aux.t2; EXPLAIN SELECT * FROM aux.t2;",
            "ALTER TABLE aux.t ADD COLUMN c; ALTER TABLE aux.t DROP COLUMN c; \
             SELECT sql FROM aux.sqlite_master ORDER BY name; PRAGMA aux.integrity_check;",
            "ALTER TABLE aux.t DROP COLUMN b;",
            "ALTER TABLE aux.nope ADD COLUMN z;",
            "ALTER TABLE nope.t ADD COLUMN z;",
            "ALTER TABLE aux.sqlite_master ADD COLUMN z;",
            "ALTER TABLE aux.t RENAME TO ti;",
            "ALTER TABLE aux.t RENAME TO x; ALTER TABLE x RENAME TO y; \
             SELECT name FROM aux.sqlite_master ORDER BY name;",
            "ALTER TABLE tt RENAME COLUMN p TO pp; SELECT sql FROM temp.sqlite_master ORDER BY name;",
            "ALTER TABLE tt RENAME TO tt2; SELECT sql FROM temp.sqlite_master ORDER BY name; \
             EXPLAIN SELECT * FROM tt2;",
            "ALTER TABLE temp.tt ADD COLUMN r DEFAULT 3; SELECT sql FROM temp.sqlite_master \
             WHERE name='tt';",
            "ALTER TABLE tt DROP COLUMN q;",
            "ALTER TABLE tt DROP COLUMN p;",
            "CREATE TEMP TRIGGER xtr AFTER INSERT ON main.t BEGIN SELECT x FROM main.t; END; \
             ALTER TABLE t RENAME COLUMN x TO xx; ALTER TABLE main.t RENAME TO tm; \
             SELECT sql FROM temp.sqlite_master ORDER BY name; \
             SELECT sql FROM main.sqlite_master ORDER BY name;",
            "CREATE TABLE main.tt(z); ALTER TABLE tt RENAME TO tq; \
             SELECT name FROM temp.sqlite_master ORDER BY name; \
             SELECT name FROM main.sqlite_master ORDER BY name;",
            "CREATE TABLE aux.u(a CHECK(a>0)); ALTER TABLE aux.u ADD COLUMN b DEFAULT 0 CHECK(b<1); \
             INSERT INTO aux.u VALUES(1, 0); \
             ALTER TABLE aux.u ADD COLUMN c DEFAULT 0 CHECK(c>1);",
        ],
    );
}

#[test]
fn name_resolution_errors() {
    parity(
        "CREATE TABLE t(a PRIMARY KEY, b); CREATE TABLE tbl(a); CREATE VIEW vw AS SELECT 1 a;
         CREATE VIEW bad AS SELECT * FROM tbl; DROP TABLE tbl;",
        &[
            "INSERT INTO t VALUES(1,2) ON CONFLICT(x) DO NOTHING;",
            "INSERT INTO t VALUES(1,2) ON CONFLICT(a,x) DO NOTHING;",
            "INSERT INTO t VALUES(1,2) ON CONFLICT(x) DO UPDATE SET b=1;",
            "INSERT INTO t VALUES(1,2) ON CONFLICT(x) DO UPDATE SET b=zz;",
            "INSERT INTO t VALUES(1,2) ON CONFLICT(a) WHERE x>0 DO NOTHING;",
            "INSERT INTO t VALUES(1,2) ON CONFLICT(a) DO UPDATE SET z=1;",
            "INSERT INTO vw VALUES(1);",
            "UPDATE vw SET a=1;",
            "DELETE FROM vw;",
            "DELETE FROM vw WHERE nope;",
            "INSERT INTO vw VALUES(1) RETURNING *;",
            "INSERT INTO bad VALUES(1);",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT nopecol; END; INSERT INTO t VALUES(1,1);",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT abs(1,2); END; INSERT INTO t VALUES(1,1);",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT new.nope; END; INSERT INTO t VALUES(1,1);",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT (SELECT nopecol); END; \
             INSERT INTO t VALUES(1,1);",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO vw VALUES(1); END; \
             INSERT INTO t VALUES(1,1);",
        ],
    );
}
