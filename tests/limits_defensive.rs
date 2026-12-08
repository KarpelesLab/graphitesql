//! Run-time limits (`.limit` / `sqlite3_limit`) and defensive mode, against the
//! sqlite3 3.55 CLI:
//!
//! * `.limit` lists/sets the 16 categories with SQLite's defaults;
//! * `SQLITE_LIMIT_TRIGGER_STEPS` → `trigger "X" contains too many steps`;
//! * `SQLITE_LIMIT_SCHEMA` → `too many schema objects` (the statement is undone);
//! * `SQLITE_LIMIT_CTES` → `too many CTEs`, counted like SQLite's cursor count;
//! * the shell runs in defensive mode, so FTS5 / R-Tree shadow tables may not
//!   be modified, dropped, altered, indexed, triggered on, or name-squatted.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Feed `script` on stdin; return stdout + stderr with each CLI's error-line
/// prefix normalized away (only the message text is compared).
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
    let mut s = String::from_utf8_lossy(&o.stdout).into_owned();
    for line in String::from_utf8_lossy(&o.stderr).lines() {
        let msg = line
            .split_once(": ")
            .filter(|(p, _)| p.contains("near line"))
            .map(|(_, m)| m)
            .unwrap_or(line);
        // Skip caret / echoed-SQL context lines.
        if msg.starts_with(' ') {
            continue;
        }
        s.push_str(msg);
        s.push('\n');
    }
    s
}

fn same(script: &str) {
    let g = env!("CARGO_BIN_EXE_graphitesql");
    assert_eq!(
        run("sqlite3", script),
        run(g, script),
        "mismatch for:\n{script}"
    );
}

#[test]
fn limit_dot_command() {
    if !sqlite3_available() {
        return;
    }
    same(".limit\n");
    same(
        ".limit schema\n.limit schema 7\n.limit schema\n.limit trigger_steps 99999999\n.limit trig\n",
    );
    same(".limit length 5\n.limit length\n.limit nope\n.limit t\n");
}

#[test]
fn trigger_steps_limit() {
    if !sqlite3_available() {
        return;
    }
    same(
        ".limit trigger_steps 2\nCREATE TABLE t(a);\n\
         CREATE TRIGGER ok AFTER INSERT ON t BEGIN SELECT 1; SELECT 2; END;\n\
         CREATE TRIGGER \"b\"\"ad\" AFTER INSERT ON t BEGIN SELECT 1; SELECT 2; SELECT 3; END;\n\
         SELECT name FROM sqlite_schema ORDER BY 1;\n",
    );
}

#[test]
fn schema_limit() {
    if !sqlite3_available() {
        return;
    }
    same(
        ".limit schema 3\nCREATE TABLE a(x);\nCREATE TABLE b(x);\nCREATE TABLE c(x);\n\
         CREATE VIEW v AS SELECT 1;\nSELECT count(*) FROM sqlite_schema;\n",
    );
    same(
        ".limit schema 3\nCREATE TABLE a(x UNIQUE);\nCREATE TABLE c(x);\n\
         SELECT name FROM sqlite_schema ORDER BY 1;\n",
    );
}

#[test]
fn cte_limit() {
    if !sqlite3_available() {
        return;
    }
    let qs = "WITH a AS (SELECT 1) SELECT * FROM a;\n\
              WITH a AS (SELECT 1), b AS (SELECT * FROM a) SELECT * FROM b;\n\
              WITH a AS (SELECT 1), b AS (SELECT 2) SELECT * FROM a, b;\n\
              CREATE TABLE t(x); SELECT * FROM t, t AS u WHERE t.x IN (WITH a AS (SELECT 1) SELECT * FROM a);\n\
              WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3) SELECT * FROM r;\n\
              SELECT * FROM (SELECT 1), (WITH a AS (SELECT 2) SELECT * FROM a);\n\
              WITH a AS (SELECT 1) SELECT * FROM a UNION ALL SELECT * FROM a;\n\
              SELECT * FROM v, (SELECT * FROM v);\n\
              WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r, t WHERE n<2) SELECT * FROM r, t;\n\
              WITH a(x) AS (SELECT 1) SELECT * FROM t WHERE x IN (SELECT x FROM a) ORDER BY (SELECT 1 FROM a);\n";
    for n in 0..9 {
        // (The view is created before lowering the limit: SQLite leaves a view
        // whose expansion failed half-resolved — a later use then reports
        // `no such table` — a quirk not modeled; so v is used only once.)
        same(&format!(
            "CREATE VIEW v AS WITH a AS (SELECT x FROM t) SELECT * FROM a;\n.limit ctes {n}\n{qs}"
        ));
    }
}

/// `SQLITE_LIMIT_CTES` also applies to a `WITH`-prefixed INSERT / UPDATE /
/// DELETE (an UPDATE/DELETE target already holds a cursor when the CTEs are
/// expanded), checked before the statement's other errors.
#[test]
fn cte_limit_dml() {
    if !sqlite3_available() {
        return;
    }
    let qs = "WITH a AS (SELECT 1), b AS (SELECT 2), c AS (SELECT 3) INSERT INTO t SELECT * FROM a,b,c;\n\
              WITH a AS (SELECT 1), b AS (SELECT 2) INSERT INTO t SELECT 1;\n\
              WITH a AS (SELECT 1), b AS (SELECT 2) INSERT INTO t SELECT * FROM a;\n\
              WITH a AS (SELECT 1), b AS (SELECT 2) INSERT INTO t SELECT * FROM a, b;\n\
              WITH a AS (SELECT 1),b AS (SELECT 2) INSERT INTO t VALUES((SELECT * FROM a)), ((SELECT * FROM b));\n\
              WITH a AS (SELECT 1) DELETE FROM t WHERE x IN (SELECT * FROM a);\n\
              WITH a AS (SELECT 1), b AS (SELECT 2) DELETE FROM t WHERE x IN (SELECT * FROM a) OR x IN (SELECT * FROM b);\n\
              WITH a AS (SELECT 1) UPDATE t SET x=(SELECT * FROM a);\n\
              WITH a AS (SELECT 1),b AS (SELECT 2) UPDATE t SET x=(SELECT * FROM a)+(SELECT * FROM b);\n\
              WITH a AS (SELECT 5) UPDATE t SET x=a.y FROM (SELECT * FROM a) AS a(y);\n\
              SELECT * FROM t ORDER BY x;\n";
    for n in 0..6 {
        same(&format!("CREATE TABLE t(x);\n.limit ctes {n}\n{qs}"));
    }
}

#[test]
fn defensive_shadow_tables() {
    if !sqlite3_available() {
        return;
    }
    same(
        "CREATE VIRTUAL TABLE f USING fts5(a);\nINSERT INTO f VALUES('hello world');\n\
         INSERT INTO f_data VALUES(99, x'');\nDELETE FROM f_data;\nUPDATE f_config SET v=v;\n\
         DROP TABLE f_data;\nCREATE INDEX i ON f_data(block);\nALTER TABLE f_data RENAME TO zz;\n\
         CREATE TRIGGER tr AFTER INSERT ON f_data BEGIN SELECT 1; END;\n\
         CREATE TABLE t(a);\nCREATE TRIGGER tw AFTER INSERT ON t BEGIN DELETE FROM f_idx; END;\n\
         CREATE TABLE f_docsize(x);\nCREATE TABLE f_other(x);\n\
         SELECT count(*) > 0 FROM f_data;\nSELECT * FROM f WHERE f MATCH 'hello';\n\
         INSERT INTO f VALUES('more');\nSELECT count(*) FROM f;\n",
    );
    same(
        "CREATE VIRTUAL TABLE r USING rtree(id, a, b);\nINSERT INTO r VALUES(1, 2, 3);\n\
         INSERT INTO r_node VALUES(5, x'');\nDELETE FROM r_rowid;\nDROP TABLE r_parent;\n\
         SELECT * FROM r;\n",
    );
}
