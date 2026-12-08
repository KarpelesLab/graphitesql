//! `UPDATE … ORDER BY/LIMIT` and `DELETE … ORDER BY/LIMIT` — the
//! update/delete-limit extension — exist only in builds with
//! `SQLITE_ENABLE_UPDATE_DELETE_LIMIT`. Stock sqlite3 (the oracle) is built
//! without it and rejects the whole family with `near "ORDER"`/`near
//! "LIMIT": syntax error` at that token, ahead of any name resolution (a
//! missing table, a bogus ORDER BY column, a view target). graphite used to
//! accept the extension; it now rejects it identically — message, error
//! offset (the CLI's caret) and all.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Combined stdout + stderr of `bin :memory: sql`.
fn run(bin: &str, sql: &str) -> String {
    let out = Command::new(bin).arg(":memory:").arg(sql).output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

#[test]
fn update_delete_row_limit_rejected_like_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let s = "CREATE TABLE t(a, b); INSERT INTO t VALUES (3, 1), (1, 2), (2, 3);";
    for tail in [
        "UPDATE t SET a=1 ORDER BY a",
        "UPDATE t SET a=1 WHERE a>0 ORDER BY a",
        "UPDATE t SET a=1 ORDER BY a DESC, a",
        "UPDATE t SET a=1 ORDER BY a LIMIT 1",
        "UPDATE t SET a=1 LIMIT 1",
        "UPDATE t SET a=1 LIMIT 1 OFFSET 1",
        "UPDATE t SET a=1 LIMIT 1, 1",
        "DELETE FROM t ORDER BY a",
        "DELETE FROM t WHERE a>0 ORDER BY a",
        "DELETE FROM t ORDER BY a LIMIT 1",
        "DELETE FROM t LIMIT 1",
        "DELETE FROM t ORDER BY a LIMIT 1 OFFSET 2",
        // Name resolution never runs: bogus columns, missing tables, views.
        "UPDATE t SET a=1 ORDER BY zzz",
        "UPDATE t SET zzz=1 ORDER BY a",
        "DELETE FROM t ORDER BY zzz LIMIT 1",
        "UPDATE t SET a = 1 WHERE b > 0 ORDER BY zzz LIMIT 1",
        "UPDATE nope SET a=1 ORDER BY a",
        "DELETE FROM nope LIMIT 1",
        "CREATE VIEW v AS SELECT * FROM t; UPDATE v SET a=1 ORDER BY a",
        // With RETURNING, FROM, an alias, a CTE.
        "UPDATE t SET a=1 RETURNING a ORDER BY a",
        "DELETE FROM t RETURNING * LIMIT 1",
        "UPDATE t SET a=1 FROM t AS x LIMIT 1",
        "UPDATE t AS x SET b=x.b+1 WHERE x.a>0 ORDER BY x.a LIMIT 1",
        "DELETE FROM t AS x WHERE x.a>0 ORDER BY x.a DESC LIMIT 1",
        "WITH c AS (SELECT 1) DELETE FROM t LIMIT 1",
        // Nothing ran: the table is untouched.
        "DELETE FROM t LIMIT 1; SELECT count(*) FROM t",
    ] {
        let sql = format!("{s} {tail}");
        assert_eq!(run(g, &sql), run("sqlite3", &sql), "for {tail}");
    }
}
