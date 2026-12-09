//! Parity gates for the last statements the VM used to hand to the legacy
//! executor (ROADMAP §3.1 "VM-declines"): `sqlite_offset()` (OP_Offset),
//! subqueries in RETURNING (`sqlite3ProcessReturningSubqueries`), column
//! DEFAULTs read back through `valueFromExpr` (a real or over-long integer
//! literal on a TEXT column, `DEFAULT -0x8000000000000000` and over-long hex
//! literals, which SQLite accepts at CREATE and rejects when an INSERT
//! codes them), and the rest of the tail list.
//!
//! Each script runs through the real `sqlite3` (3.55.0) shell and the
//! `graphitesql` shell (VM forced on) on fresh databases; the two outputs
//! must be identical, and no statement of the script may fall back to the
//! legacy executor (`GRAPHITESQL_VM_TRACE`).

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmp(tag: &str, ext: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("graphitesql_vm_parity_tails");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.{ext}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db` (stdout then stderr).
fn run(cmd: &str, db: &Path, trace: Option<&Path>, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.arg(db);
    if let Some(t) = trace {
        c.env("GRAPHITESQL_VM", "1").env("GRAPHITESQL_VM_TRACE", t);
    }
    let mut child = c
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Both shells agree on `script`, and the VM ran every statement of it.
fn check(tag: &str, script: &str) {
    check_allowing(tag, script, &[]);
}

/// [`check`], except for the statements that fall back for one of the
/// `allowed` reasons (shapes the VM does not cover yet, not under test).
fn check_allowing(tag: &str, script: &str, allowed: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmp(&format!("{tag}_a"), "db");
    let b = tmp(&format!("{tag}_b"), "db");
    let t = tmp(tag, "trace");
    let want = run("sqlite3", &a, None, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), &b, Some(&t), script);
    let trace = std::fs::read_to_string(&t).unwrap_or_default();
    for p in [&a, &b, &t] {
        let _ = std::fs::remove_file(p);
    }
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w
            .iter()
            .zip(&g)
            .position(|(x, y)| x != y)
            .unwrap_or(w.len().min(g.len()));
        panic!(
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}",
            w.get(i),
            g.get(i)
        );
    }
    // The shell's own start-up pragmas are not part of the script, and the
    // CREATE TABLE shapes the DDL port does not cover yet are not under test.
    let fallbacks: Vec<&str> = trace
        .lines()
        .filter(|l| {
            !l.contains("PRAGMA function_list")
                && !l.contains("PRAGMA module_list")
                && !l.contains("vm: CREATE TABLE shape not ported")
                && !allowed.iter().any(|a| l.contains(a))
        })
        .collect();
    assert!(
        fallbacks.is_empty(),
        "{tag}: statements fell back to the legacy executor:\n{}",
        fallbacks.join("\n")
    );
}

#[test]
fn sqlite_offset() {
    check(
        "offset",
        "
CREATE TABLE t(a, b, c TEXT);
WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 300)
INSERT INTO t SELECT i, i * 2, printf('%.*c', i, 'x') FROM n;
SELECT a, sqlite_offset(a), sqlite_offset(b), sqlite_offset(rowid), sqlite_offset(1),
  sqlite_offset(a + 1) FROM t WHERE a % 37 = 1;
CREATE INDEX tb ON t(b);
SELECT b, sqlite_offset(b) FROM t WHERE b BETWEEN 100 AND 110;
SELECT a, sqlite_offset(a), sqlite_offset(c) FROM t WHERE b = 200;
SELECT sqlite_offset(t.a), sqlite_offset(u.a) FROM t LEFT JOIN t u ON u.a = -1 WHERE t.a = 5;
SELECT sqlite_offset(x) FROM (SELECT a AS x FROM t LIMIT 2);
CREATE TABLE w(k PRIMARY KEY, v) WITHOUT ROWID;
INSERT INTO w VALUES(1, 'one'), (2, 'two');
SELECT k, sqlite_offset(k), sqlite_offset(v) FROM w;
EXPLAIN SELECT sqlite_offset(a) FROM t WHERE rowid = 3;
",
    );
}

#[test]
fn returning_subqueries() {
    check(
        "returning",
        "
CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);
CREATE TABLE u(x, y);
INSERT INTO u VALUES(1, 'one'), (2, 'two'), (3, 'three');
INSERT INTO t VALUES(1, 10, 'p') RETURNING (SELECT y FROM u WHERE x = a);
INSERT INTO t(b, c) VALUES(20, 'q'), (30, 'r') RETURNING a, (SELECT count(*) FROM t),
  (SELECT max(b) FROM t), (SELECT y FROM u WHERE x = t.a) AS yy;
INSERT INTO t(b) SELECT x FROM u RETURNING a, b, (SELECT group_concat(y) FROM u WHERE x <= b),
  b IN (SELECT x FROM u), EXISTS (SELECT 1 FROM u WHERE x = a);
UPDATE t SET b = b + 1 WHERE a <= 3 RETURNING a, b, (SELECT sum(b) FROM t), (SELECT y FROM u WHERE x = a);
DELETE FROM t WHERE a > 4 RETURNING a, (SELECT count(*) FROM t), (SELECT y FROM u WHERE x = a - 3);
INSERT INTO t(b) VALUES(5) RETURNING (SELECT count(*) FROM (SELECT * FROM t)),
  (SELECT 1 + (SELECT max(a) FROM t));
INSERT INTO t(b) VALUES(6) RETURNING (SELECT x FROM u UNION ALL SELECT b ORDER BY 1 DESC LIMIT 1);
INSERT INTO t(b) VALUES(7) ON CONFLICT DO NOTHING RETURNING (SELECT count(*) FROM u), a;
INSERT INTO t(a, b) VALUES(1, 99) ON CONFLICT(a) DO UPDATE SET b = excluded.b
  RETURNING a, b, (SELECT b FROM t WHERE a = 1);
INSERT INTO t(b) VALUES(8) RETURNING (SELECT zz FROM u);
INSERT INTO t(b) VALUES(8) RETURNING (SELECT x FROM u), nosuch;
EXPLAIN INSERT INTO t(b) VALUES(9) RETURNING (SELECT count(*) FROM t), (SELECT count(*) FROM u),
  (SELECT y FROM u WHERE x = b);
EXPLAIN UPDATE t SET b = b + 1 WHERE a <= 3 RETURNING a, b, (SELECT sum(b) FROM t),
  (SELECT y FROM u WHERE x = a);
EXPLAIN DELETE FROM t WHERE a > 4 RETURNING a, (SELECT count(*) FROM t), (SELECT y FROM u WHERE x = a - 3);
SELECT * FROM t;
.auth on
INSERT INTO t(b) VALUES(8) RETURNING (SELECT y FROM u WHERE x = b), (SELECT count(*) FROM t);
UPDATE t SET c = 'z' WHERE a = 1 RETURNING (SELECT y FROM u WHERE x = a);
DELETE FROM t WHERE a = 2 RETURNING (SELECT y FROM u WHERE x = a);
.auth off
PRAGMA integrity_check;
",
    );
}

#[test]
fn literal_defaults_read_back() {
    // Rows written before ADD COLUMN read the DEFAULT through valueFromExpr:
    // a TK_FLOAT is a real before the column affinity applies ('1.5', not
    // '1.50'), an over-long TK_INTEGER keeps its token text.
    check(
        "defaults",
        "
CREATE TABLE t(x);
INSERT INTO t VALUES(1);
ALTER TABLE t ADD COLUMN a TEXT DEFAULT 1.50;
ALTER TABLE t ADD COLUMN b TEXT DEFAULT -1.50;
ALTER TABLE t ADD COLUMN c TEXT DEFAULT 99999999999999999999;
ALTER TABLE t ADD COLUMN d TEXT DEFAULT -99999999999999999999;
ALTER TABLE t ADD COLUMN e TEXT DEFAULT (1e300);
ALTER TABLE t ADD COLUMN f INT DEFAULT 99999999999999999999;
ALTER TABLE t ADD COLUMN g TEXT DEFAULT 9223372036854775808;
ALTER TABLE t ADD COLUMN h TEXT DEFAULT -9223372036854775808;
ALTER TABLE t ADD COLUMN i DEFAULT 99999999999999999999;
ALTER TABLE t ADD COLUMN k TEXT DEFAULT 99_999999999999999999;
ALTER TABLE t ADD COLUMN l TEXT DEFAULT 2.50e0;
SELECT a, typeof(a), b, c, d, e, f, g, h, i, typeof(i), k, l FROM t;
INSERT INTO t(x) VALUES(2);
SELECT * FROM t;
CREATE TABLE d(a TEXT DEFAULT 1.50, b TEXT DEFAULT -1.50, c TEXT DEFAULT 1e3, x);
INSERT INTO d(x) VALUES(1);
SELECT a, typeof(a), b, c FROM d;
PRAGMA integrity_check;
",
    );
}

#[test]
fn hex_defaults_error_when_coded() {
    check(
        "hexdefaults",
        "
CREATE TABLE t(x, a DEFAULT -0x8000000000000000);
INSERT INTO t(x) VALUES(1);
SELECT * FROM t;
CREATE TABLE u(x, a DEFAULT (0x8000000000000000));
INSERT INTO u(x) VALUES(1);
SELECT * FROM u;
CREATE TABLE v(x, a DEFAULT 0x1ffffffffffffffff);
INSERT INTO v(x) VALUES(1);
INSERT INTO v VALUES(1, 2);
SELECT * FROM v;
CREATE TABLE w(x, a DEFAULT (-0x1ffffffffffffffff));
INSERT INTO w(x) VALUES(1);
CREATE TABLE w2(x, a DEFAULT (-0x8000000000000000));
INSERT INTO w2(x) VALUES(1);
CREATE TABLE w4(x, a DEFAULT -0x8000000000000000, b DEFAULT (1 + 0x1ffffffffffffffff));
INSERT INTO w4(x) VALUES(1);
INSERT INTO w4 DEFAULT VALUES;
INSERT INTO w4(x, b) VALUES(1, 2);
SELECT -0x8000000000000000;
CREATE TABLE y(x);
INSERT INTO y VALUES(1);
ALTER TABLE y ADD COLUMN a DEFAULT 0x1ffffffffffffffff;
ALTER TABLE y ADD COLUMN b DEFAULT -0x1ffffffffffffffff;
ALTER TABLE y ADD COLUMN c TEXT DEFAULT (0x1ffffffffffffffff);
ALTER TABLE y ADD COLUMN d INT DEFAULT 0x1ffffffffffffffff;
ALTER TABLE y ADD COLUMN e TEXT DEFAULT -0x8000000000000000;
ALTER TABLE y ADD COLUMN g DEFAULT -0x8000000000000000;
ALTER TABLE y ADD COLUMN h TEXT DEFAULT -0x1ffffffffffffffff;
SELECT a, typeof(a), b, typeof(b), c, d, typeof(d), e, g, h FROM y;
PRAGMA table_info(y);
SELECT a FROM y WHERE a = '0x1ffffffffffffffff';
UPDATE y SET x = 2;
INSERT INTO y(x) VALUES(3);
SELECT * FROM y;
PRAGMA integrity_check;
SELECT sql FROM sqlite_schema;
",
    );
}

#[test]
fn star_expansion_errors_and_failing_explain() {
    // selectExpander reports an expanded column's ambiguity at its `*`;
    // `X.*` with an unknown X is "no such table: X"; EXPLAIN of a statement
    // that does not compile fails with the compile error.
    check(
        "star",
        "
CREATE TABLE t(a, b);
CREATE TABLE u(a, c);
INSERT INTO t VALUES(1, 2);
INSERT INTO u VALUES(1, 3);
SELECT * FROM t, t;
SELECT t.* FROM t, t;
SELECT b, t.* FROM t, t;
SELECT x.* FROM t;
SELECT x.*, a FROM t;
SELECT x.* FROM t, u;
SELECT   *   FROM (SELECT * FROM t, t);
SELECT * FROM t JOIN u USING (a);
SELECT * FROM t AS x, u AS x;
SELECT x.* FROM t AS x, u AS x;
SELECT * FROM (SELECT 1 AS a, 2 AS a);
EXPLAIN SELECT nosuch FROM t;
EXPLAIN SELECT * FROM nosuch;
EXPLAIN QUERY PLAN SELECT nosuch FROM t;
EXPLAIN QUERY PLAN SELECT * FROM nosuch;
EXPLAIN INSERT INTO t VALUES(1);
EXPLAIN UPDATE t SET zz = 1;
EXPLAIN DELETE FROM t WHERE zz;
EXPLAIN SELECT x.* FROM t;
EXPLAIN SELECT * FROM t, t;
EXPLAIN QUERY PLAN SELECT a FROM t;
",
    );
}

#[test]
fn connection_functions_in_dml() {
    // The shell's sha3_query() runs a query on the connection
    // (sqlite3_context_db_handle): the VM's write programs suspend on the
    // call, which sees the statement's changes so far.
    check(
        "connfunc",
        "
CREATE TABLE t(a);
INSERT INTO t VALUES(1);
SELECT hex(sha3_query('SELECT 1'));
INSERT INTO t VALUES(hex(sha3_query('SELECT a FROM t')));
UPDATE t SET a = length(sha3_query('SELECT 2')) WHERE a = 1;
DELETE FROM t WHERE a = length(sha3_query('SELECT 3')) + 1;
SELECT * FROM t;
INSERT INTO t SELECT hex(sha3_query('SELECT count(*) FROM t')) FROM t;
SELECT * FROM t;
INSERT INTO t VALUES(0) RETURNING length(sha3_query('SELECT a FROM t'));
UPDATE t SET a = a || 'x' WHERE a = 0 RETURNING a, hex(sha3_query('SELECT ' || quote(a)));
CREATE TABLE log(x);
CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log VALUES(new.a); END;
INSERT INTO t VALUES(hex(sha3_query('SELECT 7')));
SELECT * FROM log;
INSERT INTO t VALUES(sha3_query('SELECT 1', 'x'));
SELECT count(*) FROM t;
PRAGMA integrity_check;
",
    );
}

#[test]
fn geopoly_total_changes() {
    // geopolyUpdate's pWriteAux UPDATE of the %_rowid row counts in
    // total_changes(), like the node / rowid / parent writes.
    check(
        "geopolychanges",
        "
CREATE VIRTUAL TABLE g USING geopoly(a);
INSERT INTO g(_shape) VALUES('[[0,0],[1,0],[1,1],[0,0]]');
SELECT total_changes(), changes();
INSERT INTO g(_shape) VALUES('[[0,0],[1,0],[1,1],[0,0]]');
SELECT total_changes(), changes();
INSERT INTO g(_shape, a) VALUES('[[0,0],[1,0],[1,1],[0,0]]', 5);
SELECT total_changes(), changes();
UPDATE g SET a = 7 WHERE rowid = 1;
SELECT total_changes(), changes();
UPDATE g SET a = a WHERE rowid = 1;
SELECT total_changes(), changes();
UPDATE g SET _shape = '[[0,0],[2,0],[2,2],[0,0]]' WHERE rowid = 2;
SELECT total_changes(), changes();
UPDATE g SET rowid = 10 WHERE rowid = 3;
SELECT total_changes(), changes();
INSERT OR REPLACE INTO g(rowid, _shape, a) VALUES(10, '[[0,0],[3,0],[3,3],[0,0]]', 'r');
SELECT total_changes(), changes();
DELETE FROM g WHERE rowid = 1;
SELECT total_changes(), changes();
CREATE VIRTUAL TABLE g0 USING geopoly;
INSERT INTO g0(_shape) VALUES('[[0,0],[1,0],[1,1],[0,0]]');
SELECT total_changes(), changes();
WITH RECURSIVE c(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM c WHERE i < 120)
INSERT INTO g(_shape, a) SELECT geopoly_regular(i % 50, i % 37, 1, 4), i FROM c;
SELECT total_changes(), changes();
DELETE FROM g WHERE rowid % 3 = 0;
SELECT total_changes(), changes();
DELETE FROM g0;
SELECT total_changes(), changes();
PRAGMA integrity_check;
",
    );
}

#[test]
fn authorizer_residuals() {
    // REINDEX of several tables visits them in tblHash order; a DEFAULT's
    // calls (CURRENT_TIMESTAMP included) are reported as written; an
    // INSTEAD OF trigger's NEW.x reads the view's column. (INSERT into a
    // view still runs on the legacy engine.)
    check_allowing(
        "auth",
        "
CREATE TABLE t(a, b DEFAULT CURRENT_TIMESTAMP, c DEFAULT (datetime('now')),
  d DEFAULT current_date, e DEFAULT (ABS(-1)), f DEFAULT (Date('now') || CURRENT_TIME));
CREATE INDEX t1 ON t(a);
CREATE INDEX t0 ON t(b);
CREATE TABLE u(x);
CREATE INDEX ux ON u(x);
CREATE INDEX ua ON u(x, x);
CREATE TABLE w0(k PRIMARY KEY, v);
CREATE INDEX w0v ON w0(v COLLATE NOCASE);
CREATE VIEW v AS SELECT a, e AS ee, a + 1 FROM t;
CREATE VIEW w(p, q) AS SELECT a, e FROM t;
CREATE TRIGGER vt INSTEAD OF INSERT ON v BEGIN INSERT INTO u VALUES(new.a + new.ee); END;
CREATE TRIGGER wt INSTEAD OF INSERT ON w BEGIN INSERT INTO u VALUES(new.p || new.q); END;
INSERT INTO t(a) VALUES(1);
.auth on
REINDEX;
REINDEX t;
REINDEX u;
REINDEX ua;
REINDEX BINARY;
REINDEX NOCASE;
INSERT INTO t(a) VALUES(1);
INSERT INTO t(a, b, c, d, e) VALUES(1, 2, 3, 4, 5);
SELECT CURRENT_TIMESTAMP > 'a', current_date > 'a', Current_Time > 'a';
INSERT INTO v VALUES(1, 2, 3);
INSERT INTO v(a) VALUES(1);
INSERT INTO v SELECT 3, 4, 5;
INSERT INTO w VALUES(1, 2);
.auth off
SELECT count(*) FROM u;
SELECT length(b), length(d), e, length(f) FROM t;
EXPLAIN SELECT CURRENT_TIMESTAMP, current_date, CURRENT_TIME;
PRAGMA integrity_check;
",
        &[
            "vm: table shape not ported\tINSERT INTO v",
            "vm: table shape not ported\tINSERT INTO w",
        ],
    );
}

#[test]
fn utf16_lone_surrogates_stored_raw() {
    // A blob CAST to text in a UTF-16 database is that text's bytes: an
    // unpaired surrogate is stored (and hex()'d, and CAST back) as is; a
    // function's result is translated (U+FFFD).
    check_allowing(
        "utf16",
        "
PRAGMA encoding='UTF-16le';
CREATE TABLE t(a);
INSERT INTO t VALUES(CAST(x'3DD8' AS TEXT));
INSERT INTO t VALUES(CAST(x'3DD841' AS TEXT));
INSERT INTO t VALUES(CAST(x'00DC' AS TEXT));
INSERT INTO t VALUES(CAST(x'41003DD8' AS TEXT));
INSERT INTO t VALUES(char(55357));
INSERT INTO t SELECT a FROM t WHERE rowid = 1;
SELECT rowid, hex(a), length(a), hex(CAST(a AS BLOB)), hex(upper(a)) FROM t;
SELECT hex(CAST(x'3DD8' AS TEXT)), hex(CAST(char(55357) AS BLOB)), hex(char(55357));
CREATE INDEX ta ON t(a);
SELECT rowid, hex(a) FROM t WHERE a = CAST(x'3DD8' AS TEXT);
UPDATE t SET a = a || 'x' WHERE rowid = 3;
SELECT hex(data) FROM sqlite_dbpage WHERE pgno >= 2;
PRAGMA integrity_check;
",
        &["PRAGMA encoding='UTF-16le'"],
    );
}

#[test]
fn order_group_by_term_error_positions() {
    // sqlite3ErrorMsg without a %T argument reports no position ("does not
    // match any column", "too many terms"); resolveOutOfRangeError is
    // located at the integer term (its literal, after any sign / under
    // COLLATE) when it has one.
    check(
        "orderby",
        "
CREATE TABLE t(a, b);
CREATE TABLE u(x, y);
SELECT a FROM t UNION SELECT x FROM u ORDER BY a+0;
SELECT a FROM t UNION SELECT x FROM u ORDER BY 5;
SELECT a FROM t UNION SELECT x FROM u ORDER BY 0;
SELECT a FROM t UNION SELECT x FROM u ORDER BY a, zz;
SELECT a FROM t ORDER BY 5;
SELECT a FROM t ORDER BY 0;
SELECT a FROM t ORDER BY -1;
SELECT a FROM t ORDER BY b, 2;
SELECT a FROM t GROUP BY 5;
SELECT a FROM t GROUP BY 0;
SELECT count(*) FROM t GROUP BY 0;
SELECT a AS z FROM t GROUP BY z, 3;
SELECT a, a FROM t UNION SELECT x FROM u;
SELECT a FROM t HAVING a > 0;
SELECT a FROM t UNION SELECT x FROM u ORDER BY 1 COLLATE nocase, 3;
SELECT * FROM (SELECT a FROM t ORDER BY 2);
SELECT a FROM t WHERE a IN (SELECT x FROM u ORDER BY 3);
EXPLAIN QUERY PLAN SELECT a FROM t UNION SELECT x FROM u ORDER BY a+0;
EXPLAIN SELECT a FROM t ORDER BY 5;
EXPLAIN QUERY PLAN SELECT a FROM t ORDER BY 0;
UPDATE t SET a = 1 ORDER BY 3 LIMIT 1;
DELETE FROM t ORDER BY 0 LIMIT 1;
CREATE VIEW v AS SELECT a FROM t ORDER BY 2;
",
    );
}

#[test]
fn prohibited_in_index_expressions() {
    // notValidImpl (resolve.c): parameters, subqueries and non-deterministic
    // functions in an index expression or a partial-index WHERE clause.
    check(
        "prohibited",
        "
CREATE TABLE t(a, b);
INSERT INTO t VALUES(1, 2);
CREATE INDEX i1 ON t(a + ?);
CREATE INDEX i1b ON t(b, a + :p, ?5);
CREATE INDEX i2 ON t((SELECT 1));
CREATE INDEX i2b ON t(a, EXISTS (SELECT 1 FROM t));
CREATE INDEX i3 ON t(a) WHERE a > ?;
CREATE INDEX i4 ON t(a) WHERE a IN (SELECT 1);
CREATE INDEX i5 ON t(random());
CREATE INDEX i5b ON t(a + random());
CREATE INDEX i6 ON t(a) WHERE b > random();
CREATE INDEX i7 ON t(a) WHERE b > abs(?);
CREATE INDEX i8 ON t(sum(a));
CREATE INDEX i8b ON t(a + sum(a));
CREATE INDEX i9 ON t(abs(a), lower(b));
CREATE INDEX i11 ON t(a) WHERE b IS NOT NULL AND a + 1 > 0;
CREATE INDEX e1 ON t(sum(random()));
CREATE INDEX e2 ON t(random()) WHERE b IN (SELECT 1);
CREATE INDEX e3 ON t(a+?, random());
CREATE INDEX e4 ON t(random(), a+?);
CREATE INDEX e5 ON t(a) WHERE random() > ?;
SELECT name FROM sqlite_schema;
PRAGMA integrity_check;
",
    );
}
