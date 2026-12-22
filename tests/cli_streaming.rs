//! The shell's error label and the rows printed around a run-time error,
//! against the sqlite3 CLI.
//!
//! `runOneSqlLine` labels an error `Parse error` when `sqlite3_prepare`
//! failed (`save_err_msg(db, "in prepare", …)`) and a plain `Error` when the
//! statement failed while stepping (QRF reports `sqlite3_errmsg`). The shell
//! derives the phase from where the failure arose, never from the message
//! text, so e.g. `cannot UPDATE generated column` (a prepare error with no
//! entry in any message list) is a `Parse error`, while a constraint
//! violation, an integer overflow or a failed `DETACH` is an `Error`.
//!
//! Rows a statement produced before a run-time error are printed by every
//! output mode (QRF finishes the partial result, even for the buffered
//! box/table/markdown/column modes); the shell steps the query row by row
//! (`Connection::prepare` / `Statement::query`) to print them.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Run `script` on stdin, returning `(stdout, stderr)` captured separately
/// (their interleaving depends on stdout buffering).
fn piped(bin: &str, script: &str) -> (String, String) {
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
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

fn check(scripts: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 not on PATH; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let mut bad = Vec::new();
    for s in scripts {
        let want = piped("sqlite3", s);
        let got = piped(g, s);
        if want != got {
            bad.push(format!(
                "script: {s}\n  sqlite3:     {want:?}\n  graphitesql: {got:?}"
            ));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

const SCHEMA: &str = "CREATE TABLE t(a PRIMARY KEY, b AS (a+1), \
                      c NOT NULL DEFAULT 0 CHECK(c>=0));\
                      INSERT INTO t(a) VALUES(1);\n";

#[test]
fn error_label_follows_the_failing_phase() {
    let stmts = [
        // Prepare errors: `Parse error` (with a caret when located).
        "UPDATE t SET b=1;",
        "SELECT * FROM nosuch;",
        "CREATE TABLE t(x);",
        "DROP TABLE nosuch;",
        "CREATE INDEX i ON t(nosuchcol);",
        "SELECT raise(abort, 'x');",
        "ALTER TABLE t ADD COLUMN d NOT NULL;",
        "SELECT substr();",
        "CREATE TABLE sqlite_x(a);",
        "SELECT * FROM generate_series();",
        "INSERT INTO t(a) VALUES(9) RETURNING nosuch;",
        "ATTACH 'x' AS main;",
        // Step errors: a plain `Error`.
        "INSERT INTO t(a) VALUES(1);",
        "INSERT INTO t(a,c) VALUES(5,NULL);",
        "INSERT INTO t(a,c) VALUES(5,-1);",
        "SELECT abs(-9223372036854775808);",
        "SELECT json('{');",
        "DETACH q;",
        "BEGIN; BEGIN;",
        "COMMIT;",
        "RELEASE x;",
        "SELECT printf('%d', 1), zeroblob(1e12);",
        "SELECT 1 FROM t WHERE a = (SELECT 1 UNION SELECT 2);",
        "CREATE TABLE u(a) STRICT; INSERT INTO u VALUES('x');",
        "CREATE TABLE v AS SELECT json('{') AS j;",
    ];
    let scripts: Vec<String> = stmts
        .iter()
        .map(|s| format!("{SCHEMA}{s}\nSELECT 'next';\n"))
        .collect();
    let refs: Vec<&str> = scripts.iter().map(String::as_str).collect();
    check(&refs);
}

/// `.bail on` stops at the first error whatever its phase, and `.log` writes
/// a prepare error's `in "…"` form.
#[test]
fn error_label_with_bail_and_log() {
    check(&[
        ".bail on\nCREATE TABLE t(a, b AS (a)); UPDATE t SET b=1;\nSELECT 'unreached';\n",
        ".bail on\nCREATE TABLE t(a NOT NULL); INSERT INTO t VALUES(NULL);\nSELECT 'unreached';\n",
        ".log stdout\nCREATE TABLE t(a, b AS (a)); UPDATE t SET b=1;\n",
    ]);
}

/// The probe that finds the failing phase compiles the statement again;
/// its authorizer callbacks must not reach the `.auth` output.
#[test]
fn error_label_probe_is_invisible_to_auth() {
    check(&[
        "CREATE TABLE t(a, b AS (a));\n.auth on\nUPDATE t SET b=1;\nINSERT INTO t(a) VALUES(abs(-9223372036854775808));\n",
    ]);
}

const PARTIAL: &str = "SELECT column1, CASE WHEN column1=3 THEN json('{') END \
                       FROM (VALUES(1),(2),(3),(4));";

#[test]
fn rows_before_a_runtime_error_are_printed() {
    let modes = [
        "list", "csv", "quote", "tabs", "line", "html", "insert", "json", "ascii", "box", "table",
        "markdown", "column",
    ];
    let mut scripts = Vec::new();
    for m in modes {
        for h in ["on", "off"] {
            scripts.push(format!(
                ".mode {m}\n.headers {h}\n{PARTIAL}\nSELECT 'next';\n"
            ));
        }
    }
    let refs: Vec<&str> = scripts.iter().map(String::as_str).collect();
    check(&refs);
}

/// More shapes of a partial result: a long one (written out in several
/// chunks before the error), an error at the first row (nothing printed),
/// an error in a table scan, `.bail on`, and an error mid-line.
#[test]
fn rows_before_a_runtime_error_more_shapes() {
    let long = "WITH RECURSIVE c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<5000) \
                SELECT x, printf('%.20c', 'x'), CASE WHEN x=4000 THEN json('{') END FROM c;";
    let first = "SELECT json('{'), 1 FROM (VALUES(1),(2));";
    let scan = "CREATE TABLE t(a INTEGER PRIMARY KEY, b);\
                INSERT INTO t VALUES(1,'x'),(2,'y'),(3,'z');\n\
                SELECT a, b, CASE WHEN a=3 THEN abs(-9223372036854775808) END FROM t;";
    let mut scripts = Vec::new();
    for m in ["list", "box", "json", "insert", "line", "csv"] {
        for q in [long, first, scan] {
            scripts.push(format!(".mode {m}\n.headers on\n{q}\nSELECT 'next';\n"));
        }
    }
    scripts.push(format!(".bail on\n{PARTIAL}\nSELECT 'unreached';\n"));
    scripts.push(format!(
        ".mode table\nSELECT 1; {PARTIAL} SELECT 2;\nSELECT 3;\n"
    ));
    scripts.push(format!(".mode list --rowcount on\n{PARTIAL}\n"));
    let refs: Vec<&str> = scripts.iter().map(String::as_str).collect();
    check(&refs);
}
