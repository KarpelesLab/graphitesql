//! `EXPLAIN QUERY PLAN` for a WHERE term `X OR <constant>`. SQLite's
//! `exprAnalyze` simplifies such a term before planning
//! (`sqlite3ExprSimplifiedAndOr`): `X OR FALSE` / `X OR 0` become `X` — so an
//! indexed `a=1 OR FALSE` still seeks — and `X OR TRUE` becomes `TRUE`. Only
//! the `TRUE`/`FALSE` keywords and non-negative 32-bit integer literals count as
//! constants. Verified against the sqlite3 3.55.0 CLI; skipped without it.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn run(bin: &str, sql: &str) -> String {
    let out = Command::new(bin).arg(":memory:").arg(sql).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

const BASE: &str = "CREATE TABLE t(a,b); CREATE INDEX ta ON t(a); CREATE INDEX tb ON t(b); \
                    INSERT INTO t VALUES(1,2),(1,3),(2,2),(NULL,NULL),(3,1);";

#[test]
fn or_constant_terms_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    for w in [
        "a=1 OR FALSE",
        "FALSE OR a=1",
        "(a=1 OR FALSE) AND b=2",
        "a=1 OR 0",
        "a=1 OR TRUE",
        "a=1 OR 1",
        "a=1 OR 2",
        "a=1 OR -1",
        "a=1 OR (b=2 AND 0)",
        "(a=1 AND 1) OR 0",
        "a=1 OR b=2 OR FALSE",
        "a=1 OR 0.0",
        "a=1 OR (FALSE)",
        "a=1 OR NULL",
        "a=1 AND (b=2 OR 0)",
        "a IN (1,2) OR 0",
    ] {
        for q in [
            format!("{BASE} EXPLAIN QUERY PLAN SELECT * FROM t WHERE {w}"),
            format!("{BASE} SELECT * FROM t WHERE {w} ORDER BY a, b"),
        ] {
            assert_eq!(run("sqlite3", &q), run(g, &q), "for {q}");
        }
    }
}
