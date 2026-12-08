//! SQLite 3.55: `ALTER TABLE … RENAME COLUMN` refuses to rename a column that a
//! view or trigger joins on through `USING (col)` or a `NATURAL JOIN` (renaming
//! it would change the join's meaning) — `cannot rename X because it appears in
//! a USING clause of VIEW v` / `… participates in a NATURAL JOIN in VIEW v` /
//! `… within TRIGGER tr` (`renameColumnJoinCheck`). Self-joins, nested
//! subqueries and CTE bodies are covered; joins on other columns are untouched.
//!
//! Each case runs through graphitesql (library) and the sqlite3 CLI; the error
//! text, or the resulting schema, must agree.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

const DUMP: &str = "SELECT sql FROM sqlite_master ORDER BY rowid";

/// sqlite3: the error message (CLI prefix removed), else the schema dump.
fn sqlite3(setup: &[&str], alter: &str) -> String {
    let script = format!("{}; {alter}; {DUMP};", setup.join("; "));
    let o = Command::new("sqlite3")
        .arg(":memory:")
        .arg(script)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&o.stderr);
    if let Some(line) = err.lines().next() {
        return line
            .strip_prefix("Error in 2nd command line argument: ")
            .or_else(|| line.strip_prefix("Parse error in 2nd command line argument: "))
            .or_else(|| line.strip_prefix("Error: "))
            .unwrap_or(line)
            .to_string();
    }
    String::from_utf8_lossy(&o.stdout).trim_end().to_string()
}

/// graphitesql: the ALTER's error message, else the schema dump.
fn graphite(setup: &[&str], alter: &str) -> String {
    let mut c = Connection::open_memory().unwrap();
    for s in setup {
        c.execute(s).unwrap();
    }
    if let Err(e) = c.execute(alter) {
        let m = e.to_string();
        return m.strip_prefix("error: ").unwrap_or(&m).to_string();
    }
    c.query(DUMP)
        .unwrap()
        .rows
        .iter()
        .map(|r| match &r[0] {
            Value::Text(t) => t.as_str().to_string(),
            _ => String::new(),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn rename_column_join_check_matches_sqlite() {
    let tu: &[&str] = &["CREATE TABLE t(a,b)", "CREATE TABLE u(a,c)"];
    let with = |extra: &'static str| -> Vec<&'static str> {
        let mut v = tu.to_vec();
        v.push(extra);
        v
    };
    let cases: Vec<(Vec<&str>, &str, &str)> = vec![
        (
            with("CREATE VIEW v AS SELECT * FROM t JOIN u USING(a)"),
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "cannot rename a because it appears in a USING clause of VIEW v",
        ),
        (
            with("CREATE VIEW v AS SELECT * FROM t NATURAL JOIN u"),
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "cannot rename a because it participates in a NATURAL JOIN in VIEW v",
        ),
        (
            vec![
                "CREATE TABLE t(a,b)",
                "CREATE VIEW v AS SELECT * FROM t x JOIN t y USING(a)",
            ],
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "cannot rename a because it appears in a USING clause of VIEW v",
        ),
        (
            vec![
                "CREATE TABLE t(a,b)",
                "CREATE VIEW v AS SELECT * FROM t x NATURAL JOIN t y",
            ],
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "cannot rename a because it participates in a NATURAL JOIN in VIEW v",
        ),
        (
            with("CREATE TRIGGER tr AFTER INSERT ON u BEGIN SELECT * FROM t JOIN u USING(a); END"),
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "cannot rename a because it appears in a USING clause within TRIGGER tr",
        ),
        // The declared spelling of the column is reported.
        (
            vec![
                "CREATE TABLE t(A,b)",
                "CREATE TABLE u(a,c)",
                "CREATE VIEW v AS SELECT 1 FROM u WHERE EXISTS (SELECT 1 FROM t JOIN u USING(a))",
            ],
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "cannot rename A because it appears in a USING clause of VIEW v",
        ),
        (
            with("CREATE VIEW v AS WITH c AS (SELECT * FROM t NATURAL JOIN u) SELECT * FROM c"),
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "cannot rename a because it participates in a NATURAL JOIN in VIEW v",
        ),
        (
            with("CREATE VIEW v AS SELECT * FROM (SELECT a FROM u) s JOIN t USING(a)"),
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "cannot rename a because it appears in a USING clause of VIEW v",
        ),
        // The middle table of a chain is the USING's left side for the 2nd join.
        (
            vec![
                "CREATE TABLE t(a,b)",
                "CREATE TABLE u(a,c)",
                "CREATE TABLE w(a)",
                "CREATE VIEW v AS SELECT * FROM u JOIN w USING(a) JOIN t USING (a)",
            ],
            "ALTER TABLE w RENAME COLUMN a TO z",
            "cannot rename a because it appears in a USING clause of VIEW v",
        ),
        // A view merely selecting the column is rewritten, not refused.
        (
            with("CREATE VIEW v1 AS SELECT a FROM t"),
            "ALTER TABLE t RENAME COLUMN a TO aa",
            "",
        ),
        // Joins on other columns don't block the rename.
        (
            with("CREATE VIEW v AS SELECT * FROM t NATURAL JOIN u"),
            "ALTER TABLE t RENAME COLUMN b TO bb",
            "",
        ),
        (
            with("CREATE VIEW v AS SELECT * FROM u JOIN t USING(a)"),
            "ALTER TABLE u RENAME COLUMN c TO cc",
            "",
        ),
    ];
    for (setup, alter, want_err) in &cases {
        let got = graphite(setup, alter);
        if !want_err.is_empty() {
            assert_eq!(&got, want_err, "for {setup:?} {alter}");
        } else {
            assert!(!got.contains("cannot rename"), "unexpected refusal: {got}");
        }
        if sqlite3_available() {
            assert_eq!(
                sqlite3(setup, alter),
                got,
                "oracle mismatch for {setup:?} {alter}"
            );
        }
    }
}
