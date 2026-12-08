//! Source offsets of the VM's name-resolution errors (`sqlite3_error_offset`).
//!
//! SQLite records the offending expression's token offset (`Expr.w.iOfst`,
//! `sqlite3RecordErrorOffsetOfExpr`) for `no such column`, `ambiguous column
//! name` and the function-call errors (`%#T`), and none for an error it
//! reports without a position (a `SET` target column, a reference inside a
//! join's `ON`, an expression from the schema). The VM's expression tree
//! carries those offsets, so it reports these errors itself — the router no
//! longer hands them to the legacy engine just to locate them.
//!
//! * `vm_locates_errors`: the VM code generator reports each error with a
//!   position (`Error::ErrorAt`), the message the oracle prints.
//! * `cli_carets_match_sqlite`: with the VM on, the shell's `Parse error`
//!   line and `^--- error here` caret (drawn from the offset) are the
//!   `sqlite3` 3.55 CLI's, byte for byte.

#![cfg(feature = "std")]

use graphitesql::{Connection, Error};
use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

const SETUP: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);\n\
     CREATE TABLE u(x, y, a);\n\
     CREATE TABLE w(k TEXT PRIMARY KEY, v) WITHOUT ROWID;\n\
     CREATE VIEW vv AS SELECT a, b FROM t;\n\
     INSERT INTO t VALUES(1, 2, 3);\n";

/// `(statement, located)`: the failing statements; `located` = the error
/// has a source position (else SQLite reports none, and no caret).
const CASES: &[(&str, bool)] = &[
    ("SELECT zz FROM t", true),
    ("SELECT\n  zz FROM t", true),
    ("SELECT t.zz FROM t", true),
    ("SELECT t . zz FROM t", true),
    ("SELECT \"zz\" FROM t", true),
    ("SELECT [zz] FROM t", true),
    ("SELECT b, b + zz FROM t", true),
    ("SELECT b FROM t WHERE b = 1 AND zz = 2", true),
    ("SELECT b FROM t ORDER BY zz", true),
    ("SELECT b FROM t GROUP BY zz", true),
    ("SELECT count(*) FROM t GROUP BY b HAVING zz > 1", true),
    ("SELECT a FROM t, u", true),
    ("SELECT x FROM t, u WHERE a = 1", true),
    ("SELECT t.a FROM t AS q", true),
    ("SELECT q.zz FROM t AS q", true),
    ("SELECT b FROM t WHERE b IN (SELECT zz FROM u)", true),
    (
        "SELECT b FROM t WHERE EXISTS (SELECT 1 FROM u WHERE u.qq = t.b)",
        true,
    ),
    ("SELECT (SELECT max(zz) FROM u) FROM t", true),
    ("SELECT abs(1, 2) FROM t", true),
    ("SELECT abs(a), abs(a, a) FROM t", true),
    ("SELECT sum(sum(b)) FROM t", true),
    ("SELECT max(min(b)) FROM t", true),
    ("SELECT b FROM t WHERE sum(b) > 1", true),
    ("SELECT abs(b) OVER () FROM t", true),
    ("SELECT upper(b) FILTER (WHERE 1) FROM t", true),
    ("SELECT likelihood(b, 2) FROM t", true),
    (
        "SELECT count(*) FROM t WHERE (SELECT count(t.b) FROM u) > 0",
        true,
    ),
    ("UPDATE t SET b = zz", true),
    ("UPDATE t SET b = 1 WHERE zz = 2", true),
    ("UPDATE t SET b = u.zz FROM u WHERE u.a = t.a", true),
    ("UPDATE t SET b = 1 WHERE t.zz = 2", true),
    ("UPDATE t SET (b, c) = (SELECT zz FROM u)", true),
    ("DELETE FROM t WHERE zz = 1", true),
    ("DELETE FROM t WHERE t.q = 1", true),
    ("INSERT INTO t SELECT zz, 1, 2 FROM u", true),
    (
        "INSERT INTO t VALUES(1, 2, 3) ON CONFLICT(a) DO UPDATE SET b = zz",
        true,
    ),
    ("SELECT b FROM vv WHERE zz = 1", true),
    ("WITH c(n) AS (SELECT 1) SELECT zz FROM c", true),
    // No position: a SET target, a reference in a join's ON.
    ("UPDATE t SET z = 1", false),
    ("UPDATE t SET z = 1 WHERE z = 2", false),
    ("SELECT * FROM t JOIN u ON t.zz = u.x", false),
    ("SELECT * FROM t JOIN u ON zz = 1", false),
];

#[test]
fn vm_locates_errors() {
    let mut conn = Connection::open_memory().unwrap();
    conn.execute_batch(SETUP).unwrap();
    let mut failures = Vec::new();
    // (A connection allows double-quoted strings in DML; the shell does not.)
    for (sql, located) in CASES.iter().filter(|(s, _)| !s.contains('"')) {
        match conn.vm_compile_error(sql) {
            Err(Error::ErrorAt(_, off)) => {
                if (off != usize::MAX) != *located {
                    failures.push(format!("{sql}: offset {off}, expected located={located}"));
                }
            }
            other => failures.push(format!("{sql}: the VM reports {other:?}")),
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn piped(bin: &str, script: &str, vm: bool) -> String {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .env("GRAPHITESQL_VM", if vm { "1" } else { "0" })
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
    String::from_utf8_lossy(&o.stderr).trim_end().to_string()
}

#[test]
fn cli_carets_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let mut script = String::from(SETUP);
    for (sql, _) in CASES {
        script.push_str(sql);
        script.push_str(";\n");
    }
    let want = piped("sqlite3", &script, false);
    let got = piped(g, &script, true);
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let o: Vec<&str> = got.lines().collect();
        let i = w.iter().zip(&o).position(|(a, b)| a != b).unwrap_or(0);
        panic!(
            "shell errors differ at line {i}:\n=== sqlite3:\n{}\n=== graphite:\n{}",
            w[i.saturating_sub(2)..(i + 4).min(w.len())].join("\n"),
            o[i.saturating_sub(2)..(i + 4).min(o.len())].join("\n")
        );
    }
}
