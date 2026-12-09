//! Parity gate for the third DDL batch of the SQLite-port VM: the checks of
//! build.c / trigger.c / alter.c / parse.y that used to send statements to
//! the legacy engine — `CREATE TABLE` (every column and table constraint,
//! STRICT, WITHOUT ROWID, CHECK / generated-column resolution, the
//! generated-column cycle check), `CREATE INDEX`, `CREATE TRIGGER` (and its
//! body grammar), `ALTER TABLE … ADD COLUMN`, `DROP`, DML on the schema
//! table, `PRAGMA table_info` / `table_list` of views, virtual and eponymous
//! tables, the session pre-update hook of WITHOUT ROWID tables, and the
//! VM's authoritative `no such table`.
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
fn create_table_errors() {
    parity(
        "CREATE TABLE t(a); CREATE INDEX ix ON t(a); CREATE VIEW v AS SELECT 1;",
        &[
            "CREATE TABLE u(a, b, a);",
            "CREATE TABLE \"t\"(x); CREATE TABLE T(x);",
            "CREATE TABLE v(x);",
            "CREATE TABLE ix(x);",
            "CREATE TABLE sqlite_x(a);",
            "CREATE TABLE u(a DEFAULT (b));",
            "CREATE TABLE u(a DEFAULT (\"abc\"));",
            "CREATE TABLE u(a, CHECK(nope > 1));",
            "CREATE TABLE u(a, CHECK(a > (SELECT 1)));",
            "CREATE TABLE u(a, CHECK(?1));",
            "CREATE TABLE u(a, CHECK(max(a)));",
            "CREATE TABLE u(a, b AS (u.a));",
            "CREATE TABLE u(a AS (random()));",
            "CREATE TABLE u(a, b AS (random()));",
            "CREATE TABLE u(a, b AS (abs(a, a)));",
            "CREATE TABLE u(a, PRIMARY KEY(rowid));",
            "CREATE TABLE u(a, UNIQUE(b));",
            "CREATE TABLE u(a, b, FOREIGN KEY(a, c) REFERENCES x(y, z));",
            "CREATE TABLE u(a, b, FOREIGN KEY(a) REFERENCES x(y, z));",
            "CREATE TABLE u(a REFERENCES \"Foo\"(x, y));",
            "CREATE TABLE u(a COLLATE nope);",
            "CREATE TABLE u(a) STRICT, FOO;",
            "CREATE TABLE u(a) FOO, STRICT;",
            "CREATE TABLE u(a INT, b VARCHAR(5)) STRICT;",
            "CREATE TABLE u(a TEXT PRIMARY KEY AUTOINCREMENT);",
            "CREATE TABLE u(a INTEGER PRIMARY KEY AUTOINCREMENT) WITHOUT ROWID;",
            "CREATE TABLE u(a, b) WITHOUT ROWID;",
            "CREATE TABLE u(a PRIMARY KEY, b PRIMARY KEY);",
            "CREATE TABLE u(a AS (1) PRIMARY KEY);",
            "CREATE TABLE u(a DEFAULT 1 AS (2));",
            "CREATE TABLE u(a AS (1) DEFAULT 2, b);",
            "CREATE TABLE u(a UNIQUE ON CONFLICT REPLACE, UNIQUE(a) ON CONFLICT IGNORE);",
            "CREATE TABLE u(a AS (b), b AS (a), c);",
            "CREATE TABLE u(a, b AS (c + 1), c AS (b + 1));",
        ],
    );
}

#[test]
fn create_table_shapes() {
    parity(
        "CREATE TABLE p(id INTEGER PRIMARY KEY, name TEXT UNIQUE);",
        &[
            "CREATE TABLE w(x, y, z, PRIMARY KEY(x, y), UNIQUE(z)) WITHOUT ROWID; \
             INSERT INTO w VALUES(1, 2, 3); SELECT * FROM w; PRAGMA integrity_check;",
            "CREATE TABLE w(x INTEGER PRIMARY KEY, y, z UNIQUE) WITHOUT ROWID; \
             INSERT INTO w VALUES(1, 2, 3); PRAGMA index_list(w); PRAGMA integrity_check;",
            "CREATE TABLE w(x UNIQUE, y, PRIMARY KEY(x)) WITHOUT ROWID; PRAGMA index_list(w);",
            "CREATE TABLE w(k TEXT PRIMARY KEY DESC, v) WITHOUT ROWID; \
             INSERT INTO w VALUES('b', 1), ('a', 2); SELECT * FROM w;",
            "CREATE TABLE g(a, b AS (a * 2), c AS (b + 1) STORED, CHECK(a > 0)); \
             INSERT INTO g(a) VALUES(3); SELECT * FROM g; PRAGMA table_xinfo(g);",
            "CREATE TABLE c(x INT DEFAULT (abs(-1)), y INT REFERENCES p(id), \
             z TEXT COLLATE nocase, FOREIGN KEY(x) REFERENCES p) STRICT; PRAGMA table_info(c);",
            "CREATE TABLE c(name, pid REFERENCES p(name)); PRAGMA foreign_key_list(c);",
            "CREATE TABLE c(a DEFAULT CURRENT_TIMESTAMP, b DEFAULT -1, c DEFAULT 'x', \
             d DEFAULT x'00'); PRAGMA table_info(c);",
        ],
    );
}

#[test]
fn create_table_explain() {
    parity(
        "CREATE TABLE p(a);\n.explain off",
        &[
            "EXPLAIN CREATE TABLE w(x, y, z, PRIMARY KEY(x, y), UNIQUE(z)) WITHOUT ROWID;",
            "EXPLAIN CREATE TABLE w(x INTEGER PRIMARY KEY, y, z UNIQUE) WITHOUT ROWID;",
            "EXPLAIN CREATE TABLE w(x UNIQUE, y, PRIMARY KEY(x)) WITHOUT ROWID;",
            "EXPLAIN CREATE TABLE w(x, y AS (x * 2), z AS (y + 1) STORED, CHECK(x > 0));",
            "EXPLAIN CREATE TABLE w(x INT DEFAULT (abs(-1)), y ANY PRIMARY KEY) STRICT;",
            "EXPLAIN CREATE TABLE w(x, y) STRICT;",
            "EXPLAIN QUERY PLAN CREATE TABLE w(x);",
            "EXPLAIN QUERY PLAN CREATE TABLE w AS SELECT * FROM p;",
            "EXPLAIN QUERY PLAN CREATE INDEX i ON p(a);",
        ],
    );
}

#[test]
fn create_index_errors() {
    parity(
        "CREATE TABLE t(x, y); CREATE VIEW v AS SELECT 1 a; CREATE INDEX i2 ON t(x);",
        &[
            "CREATE INDEX i ON t(t.x);",
            "CREATE INDEX i ON t(rowid);",
            "CREATE INDEX i ON t(x + ?1);",
            "CREATE INDEX i ON t(x COLLATE nope);",
            "CREATE INDEX i ON t(x) WHERE ?1;",
            "CREATE INDEX i ON t(x IN (SELECT 1));",
            "CREATE INDEX i ON t(x) WHERE x + 1 IN (SELECT 1);",
            "CREATE INDEX i ON t(random());",
            "CREATE INDEX i ON t(x) WHERE abs(x, 1);",
            "CREATE INDEX i ON t(sum(x)) WHERE y IN (SELECT 1);",
            "CREATE INDEX i ON t(nope) WHERE sum(y) > 0;",
            "CREATE INDEX i ON t(\"nope\");",
            "CREATE INDEX i ON t(x ASC NULLS LAST);",
            "CREATE INDEX i2 ON t(y);",
            "CREATE INDEX t ON t(y);",
            "CREATE INDEX i ON sqlite_master(name);",
            "CREATE INDEX i ON nope(x);",
            "CREATE INDEX i ON v(a);",
            "CREATE INDEX sqlite_i ON t(x);",
            "CREATE INDEX i ON t(x) WHERE t.y > 0; PRAGMA index_list(t);",
        ],
    );
}

#[test]
fn create_trigger_errors() {
    parity(
        "CREATE TABLE t(a, b); CREATE VIEW v AS SELECT 1; \
         ATTACH ':memory:' AS aux; CREATE TABLE aux.u(x); CREATE TEMP TABLE tt(y);",
        &[
            "CREATE TRIGGER tr AFTER INSERT ON nope BEGIN SELECT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON main.u BEGIN SELECT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON aux.t BEGIN SELECT 1; END;",
            "CREATE TRIGGER aux.tr AFTER INSERT ON t BEGIN SELECT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON v BEGIN SELECT 1; END;",
            "CREATE TRIGGER tr INSTEAD OF INSERT ON t BEGIN SELECT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON sqlite_master BEGIN SELECT 1; END;",
            "CREATE TEMP TRIGGER main.tr AFTER INSERT ON t BEGIN SELECT 1; END;",
            "CREATE TRIGGER sqlite_tr AFTER INSERT ON t BEGIN SELECT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END; \
             CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON tt BEGIN SELECT 1; END; \
             SELECT name FROM sqlite_temp_master;",
            "CREATE TEMP TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM main.t; END;",
            "CREATE TRIGGER tr AFTER INSERT ON zzz.t BEGIN SELECT 1; END;",
            "CREATE TRIGGER zzz.tr AFTER INSERT ON t BEGIN SELECT 1; END;",
            "CREATE TEMP TRIGGER tr AFTER INSERT ON nope BEGIN SELECT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a = 1 ORDER BY a; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; DELETE FROM t LIMIT 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t INDEXED BY x SET a = 1; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM t NOT INDEXED; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             WITH c AS (SELECT 1) INSERT INTO t SELECT * FROM c; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t VALUES(1, 2) RETURNING a; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t SET a = 1 RETURNING *; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t DEFAULT VALUES; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN DELETE FROM main.t; END;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN UPDATE t AS x SET a = 1; END; \
             INSERT INTO t VALUES(5, 6); SELECT * FROM t;",
            "CREATE TRIGGER tr AFTER INSERT ON t BEGIN \
             WITH c AS (SELECT 1) SELECT * FROM c; END;",
        ],
    );
}

#[test]
fn alter_add_column_errors() {
    parity(
        "CREATE TABLE t(a); INSERT INTO t VALUES(1); CREATE TABLE e(a); \
         CREATE VIEW v AS SELECT 1;",
        &[
            "ALTER TABLE t ADD COLUMN b NOT NULL;",
            "ALTER TABLE e ADD COLUMN b NOT NULL; SELECT sql FROM sqlite_master WHERE name = 'e';",
            "ALTER TABLE t ADD COLUMN b DEFAULT CURRENT_TIME;",
            "ALTER TABLE e ADD COLUMN b DEFAULT (abs(1)); INSERT INTO e(a) VALUES(1); SELECT * FROM e;",
            "ALTER TABLE t ADD COLUMN b PRIMARY KEY;",
            "ALTER TABLE e ADD COLUMN b INTEGER PRIMARY KEY;",
            "ALTER TABLE t ADD COLUMN b UNIQUE;",
            "ALTER TABLE t ADD COLUMN rowid;",
            "ALTER TABLE t ADD COLUMN a;",
            "ALTER TABLE v ADD COLUMN b;",
            "ALTER TABLE sqlite_master ADD COLUMN b;",
            "ALTER TABLE nope ADD COLUMN b;",
            "ALTER TABLE main.nope ADD COLUMN b;",
            "ALTER TABLE t ADD COLUMN b AS (a + 1) STORED;",
            "ALTER TABLE t ADD COLUMN b AS (a + 1); SELECT * FROM t;",
            "PRAGMA foreign_keys = ON; ALTER TABLE t ADD COLUMN b REFERENCES e(a) DEFAULT 1;",
            "ALTER TABLE t ADD COLUMN b DEFAULT (b);",
            "ALTER TABLE t ADD COLUMN b COLLATE nope;",
            "ALTER TABLE t ADD COLUMN b NOT NULL DEFAULT 3; SELECT * FROM t;",
            "ALTER TABLE t ADD COLUMN b REFERENCES e(a, b);",
        ],
    );
}

#[test]
fn drop_and_dml_on_catalog_tables() {
    parity(
        "CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT, b); INSERT INTO t VALUES(NULL, 1); \
         CREATE INDEX ix ON t(b); CREATE VIEW v AS SELECT 1; CREATE TABLE u(c UNIQUE); ANALYZE;",
        &[
            "DROP TABLE sqlite_master;",
            "DROP TABLE IF EXISTS sqlite_master;",
            "DROP TABLE temp.sqlite_schema;",
            "DROP TABLE sqlite_sequence;",
            "DROP TABLE IF EXISTS sqlite_stat1; SELECT count(*) FROM sqlite_master;",
            "DROP TABLE nope;",
            "DROP VIEW main.nope;",
            "DROP VIEW t;",
            "DROP TABLE v;",
            "DROP INDEX nope;",
            "DROP INDEX main.nope;",
            "DROP INDEX sqlite_autoindex_u_1;",
            "DROP TRIGGER main.nope;",
            "DROP TRIGGER nope;",
            "DELETE FROM sqlite_schema;",
            "INSERT INTO sqlite_master VALUES(1, 2, 3, 4, 5);",
            "UPDATE temp.sqlite_master SET name = 1;",
            "DELETE FROM sqlite_sequence; SELECT * FROM sqlite_sequence;",
            "UPDATE sqlite_sequence SET seq = 10; INSERT INTO t VALUES(NULL, 2); SELECT * FROM t;",
            "INSERT INTO sqlite_stat1 VALUES('x', 'y', 'z'); SELECT * FROM sqlite_stat1;",
            "CREATE VIEW v AS SELECT 2;",
            "CREATE VIEW ix AS SELECT 1;",
            "CREATE VIRTUAL TABLE t USING fts5(x);",
            "CREATE VIRTUAL TABLE sqlite_x USING fts5(x);",
        ],
    );
}

#[test]
fn catalogue_lookups() {
    parity(
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT NOT NULL DEFAULT 'x', c REAL); \
         CREATE VIEW v AS SELECT a, b AS bb, c + 1, (SELECT 1) FROM t; \
         CREATE VIEW v2(x, y) AS SELECT 1, 'a'; CREATE VIEW v3 AS SELECT * FROM v; \
         CREATE VIEW vbad AS SELECT * FROM nope; \
         CREATE VIRTUAL TABLE ft USING fts5(x, y); CREATE VIRTUAL TABLE r USING rtree(id, a, b); \
         ATTACH ':memory:' AS aux; CREATE TABLE aux.k(z);",
        &[
            "PRAGMA table_info = 'v';",
            "PRAGMA table_xinfo(v3);",
            "PRAGMA main.table_info(v2);",
            "PRAGMA table_info(vbad);",
            "PRAGMA table_info(sqlite_master);",
            "PRAGMA table_xinfo(ft);",
            "PRAGMA table_xinfo(dbstat);",
            "PRAGMA table_list;",
            "PRAGMA table_list(v);",
            "SELECT * FROM nope;",
            "SELECT x.* FROM t;",
            "SELECT count(*) FROM aux.dbstat > 0;",
            "SELECT count(*) > 0 FROM aux.sqlite_dbpage;",
            "WITH c AS (SELECT 1 FROM nosuchtable) SELECT 1;",
            "WITH c AS (SELECT * FROM nosuchtable) UPDATE t SET b = 'y';",
            "SELECT * FROM main.t();",
            "SELECT * FROM temp.t();",
            "SELECT * FROM v();",
            "WITH c AS (SELECT 1) SELECT * FROM c(1);",
            "SELECT * FROM nope();",
            "CREATE TABLE aux.q(a, b); CREATE INDEX aux.qa ON q(a); INSERT INTO aux.q VALUES(1, 2), (1, 3); \
             ANALYZE aux; SELECT * FROM aux.sqlite_stat1; EXPLAIN QUERY PLAN SELECT * FROM aux.q WHERE a = 1;",
        ],
    );
}
