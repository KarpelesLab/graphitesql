//! The shell's `EXPLAIN` output, byte for byte against `sqlite3` 3.55: the
//! explain-mode listing (indentation, column widths, the comment column of
//! the `SQLITE_ENABLE_EXPLAIN_COMMENTS` build the oracle is), the plain
//! list-mode rows, and `.eqp on|trigger|full` — whose `full` listing is the
//! program prepared for the plan, `OP_Explain` opcodes included (the shell's
//! `sqlite3_stmt_explain(pStmt, 1)` after `sqlite3_stmt_explain(pStmt, 2)`
//! does not prepare it again), and whose `trigger` level
//! (`SQLITE_DBCONFIG_TRIGGER_EQP`) lists the plans of the trigger programs.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_355() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// Run `bin` on `stdin` (in-memory database); stdout and stderr, with the
/// virtual-table pointers of `vtab:` P4 operands masked.
fn run(bin: &str, stdin: &str) -> String {
    let mut child = Command::new(bin)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let s = format!(
        "{}\n--stderr--\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let mut r = String::new();
    let mut rest = s.as_str();
    while let Some(i) = rest.find("vtab:") {
        r.push_str(&rest[..i + 5]);
        rest = rest[i + 5..].trim_start_matches(|c: char| c.is_ascii_hexdigit());
        r.push_str("PTR");
    }
    r.push_str(rest);
    r
}

fn check(label: &str, script: &str) {
    if !sqlite3_355() {
        eprintln!("sqlite3 3.55 not on PATH; skipping");
        return;
    }
    let want = run("sqlite3", script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), script);
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w.iter().zip(&g).take_while(|(a, b)| a == b).count();
        panic!(
            "{label}: output differs at line {}\n sqlite3:    {:?}\n graphitesql: {:?}",
            i + 1,
            w.get(i),
            g.get(i)
        );
    }
}

const SCHEMA: &str = "\
CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c);
CREATE TABLE u(x, y REFERENCES t(a));
CREATE INDEX tb ON t(b);
CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO u VALUES(new.a, new.b); END;
CREATE VIEW v AS SELECT a, b FROM t WHERE c>1;
";

const STATEMENTS: &[&str] = &[
    "SELECT * FROM t WHERE b='x'",
    "INSERT INTO t VALUES(1,'a',2)",
    "SELECT count(*) FROM t GROUP BY c",
    "UPDATE t SET c=c+1 WHERE a>5",
    "DELETE FROM t",
    "SELECT a, sum(c) OVER (PARTITION BY b ORDER BY a) FROM t",
    "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<5) SELECT * FROM r",
    "SELECT * FROM t JOIN u ON t.a=u.y ORDER BY u.x LIMIT 3",
    "SELECT * FROM v WHERE a IN (1,2,3)",
    "SELECT b FROM t UNION SELECT x FROM u",
    "SELECT (SELECT max(a) FROM t), EXISTS(SELECT 1 FROM u WHERE x=5)",
    "CREATE TABLE z(a,b UNIQUE)",
    "DROP TABLE u",
    "PRAGMA integrity_check",
    "PRAGMA table_info(t)",
    "ANALYZE",
    "VACUUM",
    "BEGIN",
    "UPDATE t SET b=upper(b) RETURNING *",
    "INSERT INTO t VALUES(1,2,3) ON CONFLICT(a) DO UPDATE SET c=excluded.c",
    "SELECT * FROM t WHERE b LIKE 'a%' AND c BETWEEN 1 AND 9 ORDER BY b DESC",
    "SELECT CAST(a AS TEXT), b COLLATE NOCASE, coalesce(c, 5), CASE a WHEN 1 THEN 'x' ELSE 'y' END FROM t",
    "ALTER TABLE t ADD COLUMN d",
    "SELECT 1",
];

/// Plain `EXPLAIN` in the shell's explain mode (`.explain auto`, the
/// default, and `.explain on`) and as the raw rows of other modes.
#[test]
fn explain_listing_matches_sqlite3() {
    let mut s = String::from(SCHEMA);
    for mode in [
        ".explain auto",
        ".explain on",
        ".explain off\n.mode list",
        ".mode box",
    ] {
        s.push_str(mode);
        s.push('\n');
        for st in STATEMENTS {
            s.push_str(&format!("EXPLAIN {st};\n"));
        }
    }
    s.push_str(".explain auto\n.mode list\nCREATE VIRTUAL TABLE f USING fts5(x);\n");
    s.push_str("EXPLAIN SELECT * FROM f WHERE f MATCH 'a';\nEXPLAIN INSERT INTO f VALUES('hi');\n");
    for mode in ["line", "csv", "json", "qbox"] {
        s.push_str(&format!(".mode {mode}\nEXPLAIN SELECT 1;\n"));
    }
    check("explain", &s);
}

/// `.eqp full`: the listing of the plan's program, `OP_Explain` included.
#[test]
fn eqp_full_lists_the_plan_program() {
    let mut s = String::from(SCHEMA);
    s.push_str(".eqp full\n");
    for st in STATEMENTS {
        // (Not the ones that change the schema the rest depends on.)
        if st.starts_with("DROP") || st.starts_with("ALTER") || st.starts_with("BEGIN") {
            continue;
        }
        s.push_str(&format!("{st};\n"));
    }
    check("eqp full", &s);
}

/// `.eqp trigger` / `full` and `.dbconfig trigger_eqp`: the plans of the
/// trigger and foreign-key action programs (each after its `OP_Init`, whose
/// P4 names a trigger), and the `OP_Explain`s of a trigger program's WHERE
/// loops (`sqlite3ParseToplevel(pParse)->explain`).
#[test]
fn trigger_eqp_lists_trigger_plans() {
    check(
        "trigger eqp",
        "PRAGMA foreign_keys=1;
CREATE TABLE p(a INTEGER PRIMARY KEY, b UNIQUE);
CREATE TABLE c(x REFERENCES p(a) ON DELETE CASCADE, y);
CREATE TRIGGER tr AFTER INSERT ON p BEGIN
  INSERT INTO c VALUES(new.a, (SELECT count(*) FROM c));
  UPDATE c SET y=1 WHERE y=2;
END;
.eqp full
INSERT INTO p VALUES(1,2);
DELETE FROM p WHERE b=2;
UPDATE c SET y=y+1 WHERE x IN (SELECT a FROM p);
CREATE TABLE d AS SELECT * FROM c WHERE y>0;
.eqp trigger
INSERT INTO p VALUES(5,6);
.eqp on
INSERT INTO p VALUES(7,8);
.eqp off
.dbconfig trigger_eqp
.dbconfig trigger_eqp on
.mode list
.explain off
EXPLAIN QUERY PLAN DELETE FROM p WHERE b=2;
EXPLAIN QUERY PLAN INSERT INTO p VALUES(1,2);
.explain auto
EXPLAIN QUERY PLAN INSERT INTO p VALUES(1,2);
.dbconfig trigger_eqp off
EXPLAIN QUERY PLAN INSERT INTO p VALUES(1,2);
",
    );
}
