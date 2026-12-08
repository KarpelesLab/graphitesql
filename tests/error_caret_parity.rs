//! The shell's error caret (`sqlite3_error_offset`) and naming for
//! resolution errors, against the sqlite3 CLI: `no such column` /
//! `ambiguous column name` point at the reference as written (not at a
//! same-named table or qualifier earlier in the text, and nowhere for a
//! join's `ON`), a `*`-expanded ambiguity points at the star and names the
//! first source as written (`main.T.x`), and the schema-expression errors
//! `parameters prohibited in …` / `the "." operator prohibited in …` point at
//! the parameter / dotted reference. A compound's arms (and multi-row
//! `VALUES`) resolve last-to-first, so the last offending arm is reported.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn run(bin: &str, script: &str) -> String {
    let mut child = Command::new(bin)
        .arg(":memory:")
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
    let o = child.wait_with_output().unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

const STATEMENTS: &[&str] = &[
    "SELECT nosuch FROM t;",
    "SELECT x,",
    "t.nosuch FROM t;",
    "SELECT 1 FROM t WHERE   main.t.zz=1;",
    "SELECT a.b.c.d FROM t;",
    "SELECT x FROM t ORDER BY   foo;",
    "UPDATE t SET x=  yy;",
    "SELECT * FROM t AS T, t;",
    "CREATE INDEX i ON t(x) WHERE ?1;",
    "CREATE INDEX i2 ON t(x) WHERE x>?;",
    "CREATE TABLE u(a CHECK (a.b > 0));",
    "CREATE INDEX i3 ON t(x) WHERE t.x > 0;",
    "CREATE TABLE v(a, b AS (main.v.a));",
    "SELECT \"nosuch\" FROM t;",
    "SELECT x FROM t GROUP BY   bad;",
    "SELECT x FROM t WHERE x IN (SELECT  qq FROM t);",
    "SELECT 'zz', zz FROM t;",
    "SELECT x FROM zz WHERE zz=1;",
    "SELECT zz.x, zz FROM zz;",
    "SELECT x AS q FROM t WHERE q2 = 1 OR q = 2;",
    "SELECT x FROM t WHERE x = (SELECT 1 FROM zz WHERE x2=1);",
    "SELECT count(*) FROM t GROUP BY x HAVING y;",
    "SELECT x FROM t t1 JOIN t t2 ON t1.x = t3.x;",
    "SELECT x FROM t t1 JOIN t t2 USING(x) WHERE t2.y;",
    "SELECT max(x) OVER (ORDER BY nope) FROM t;",
    "INSERT INTO t SELECT nope FROM t;",
    "INSERT INTO t(x) VALUES(nope);",
    "UPDATE t SET x=1 WHERE nope;",
    "DELETE FROM t WHERE nope;",
    "SELECT x FROM t ORDER BY x, nope;",
    "SELECT x FROM t WHERE x IN (nope);",
    "SELECT CASE nope WHEN 1 THEN 2 END FROM t;",
    "SELECT x FROM t LIMIT nope;",
    "SELECT * FROM t JOIN zz ON nope;",
    "SELECT x FROM t WHERE x=1 AND \"x\"=nope;",
    "SELECT [nope] FROM t;",
    "SELECT `nope` FROM t;",
    "SELECT x FROM t WHERE x COLLATE nocase = nope;",
    "WITH c AS (SELECT nope FROM t) SELECT * FROM c;",
    "CREATE VIEW vv AS SELECT nope FROM t;",
    "CREATE TRIGGER tg AFTER INSERT ON t BEGIN SELECT nope; END;",
    "SELECT x, (SELECT nope) FROM t;",
    "SELECT x FROM t WHERE EXISTS (SELECT 1 WHERE t.nope);",
    "SELECT t.x FROM t WHERE main.zz.x;",
    "SELECT * FROM t, t AS T;",
    "SELECT 2*3, * FROM t AS T, t;",
    "SELECT 1, T.* FROM t AS T, t;",
    "SELECT 1, t.* FROM t AS T, t;",
    "SELECT * FROM t, t;",
    "SELECT * FROM (SELECT 1 x) AS q, (SELECT 2 x) AS Q;",
    "SELECT x FROM t AS T, t;",
    "CREATE INDEX i1 ON t(x+?);",
    "CREATE TABLE u(a CHECK (a > ?));",
    "CREATE TABLE v(a, b AS (a+?));",
    "CREATE TABLE w(a DEFAULT (?));",
    "CREATE INDEX i3 ON t(x) WHERE x > :foo;",
    "CREATE INDEX i4 ON t(x) WHERE x IN (SELECT ?);",
    "SELECT x FROM t AS a JOIN zz AS b ON a.x = b.nope;",
    "SELECT x FROM t LEFT JOIN zz ON zz.x = nope WHERE 1;",
    "CREATE TABLE w2(a, b AS (w2.a));",
    "CREATE INDEX i5 ON t(t.x);",
    "CREATE TABLE u2(a, CHECK (a > :p));",
    "SELECT [x], nope FROM t;",
    "CREATE INDEX i5 ON t(x) WHERE (SELECT 1);",
    "CREATE INDEX i6 ON t(x) WHERE EXISTS (SELECT 1);",
    "CREATE TABLE u(a CHECK (a IN (SELECT 1)));",
    "CREATE TABLE v(a, b AS ((SELECT 1)));",
    "CREATE INDEX i7 ON t(x) WHERE x+1 IN (SELECT 1);",
    "INSERT INTO t VALUES(1),(sep),(sep);",
    "INSERT INTO t VALUES(sep),(3),(sep),(4);",
    "SELECT sep UNION SELECT sep;",
    "VALUES(sep),(sep);",
    "SELECT * FROM (VALUES(1),(sep),(sep));",
    "INSERT INTO t SELECT sep UNION ALL SELECT sep;",
];

#[test]
fn resolution_error_carets_match_sqlite() {
    if !sqlite3_available() {
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for stmt in STATEMENTS {
        let script = format!("CREATE TABLE t(x);\nCREATE TABLE zz(x);\n{stmt}\n");
        assert_eq!(run("sqlite3", &script), run(g, &script), "{stmt}");
    }
}
