//! REPLACE into WITHOUT ROWID tables, checked against sqlite3 3.55.0.
//!
//! A REPLACE that conflicts on the PRIMARY KEY deletes the old entry
//! (`OP_Delete`) and inserts the new one (`OP_IdxInsert`); the insert takes
//! the slot the delete left when the entries around it bound the new key,
//! instead of a descent from the root. These workloads mix new and
//! conflicting keys, multi-column, DESC and NOCASE keys and rows that grow
//! and shrink (page splits and merges), and compare the surviving rows with
//! sqlite3 and the file with both integrity checks.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn run(bin: &str, db: &str, sql: &str) -> String {
    let out = Command::new(bin).arg(db).arg(sql).output().expect("run");
    assert!(
        out.status.success(),
        "{bin} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
}

fn tmp(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite_rwr_{}_{}.db", std::process::id(), name));
    p.to_string_lossy().into_owned()
}

fn check(name: &str, sql: &str, probe: &str) {
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let gdb = tmp(&format!("g_{name}"));
    let _ = std::fs::remove_file(&gdb);
    run(g, &gdb, sql);
    assert_eq!(run(g, &gdb, "PRAGMA integrity_check"), "ok", "[{name}]");
    if sqlite3_available() {
        assert_eq!(
            run("sqlite3", &gdb, "PRAGMA integrity_check"),
            "ok",
            "[{name}] sqlite3 integrity_check on graphite's file"
        );
        let sdb = tmp(&format!("s_{name}"));
        let _ = std::fs::remove_file(&sdb);
        run("sqlite3", &sdb, sql);
        assert_eq!(
            run(g, &gdb, probe),
            run("sqlite3", &sdb, probe),
            "[{name}] rows diverged from sqlite3"
        );
        let _ = std::fs::remove_file(&sdb);
    }
    let _ = std::fs::remove_file(&gdb);
}

/// `n` REPLACEs of keys drawn (with repeats) from `0..m`, values of a size
/// that varies with the round so that rows grow and shrink.
fn workload(table: &str, key: &str, n: u32, m: u32) -> String {
    format!(
        "BEGIN;{table}
         WITH RECURSIVE c(x) AS(SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<{n})
           REPLACE INTO t SELECT {key}, x, zeroblob((x*37)%300) FROM c;
         WITH RECURSIVE c(x) AS(SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<{n})
           REPLACE INTO t SELECT {key}, -x, zeroblob((x*11)%90) FROM c WHERE x%3=0;
         COMMIT;",
        key = key.replace("M", &m.to_string()),
    )
}

#[test]
fn replace_text_pk() {
    check(
        "text",
        &workload(
            "CREATE TABLE t(a TEXT PRIMARY KEY, b, c) WITHOUT ROWID;",
            "'k'||((x*7919)%M)",
            6000,
            2500,
        ),
        "SELECT a, b, length(c) FROM t ORDER BY a",
    );
}

#[test]
fn replace_integer_desc_pk() {
    check(
        "desc",
        &workload(
            "CREATE TABLE t(a INT, b, c, PRIMARY KEY(a DESC)) WITHOUT ROWID;",
            "(x*7919)%M",
            6000,
            1700,
        ),
        "SELECT a, b, length(c) FROM t ORDER BY a",
    );
}

#[test]
fn replace_nocase_pk_keeps_new_spelling() {
    check(
        "nocase",
        &workload(
            "CREATE TABLE t(a TEXT COLLATE NOCASE PRIMARY KEY, b, c) WITHOUT ROWID;",
            "CASE WHEN x%2 THEN 'K' ELSE 'k' END||((x*7919)%M)",
            5000,
            1500,
        ),
        "SELECT a, b, length(c) FROM t ORDER BY a",
    );
}

#[test]
fn replace_two_column_pk() {
    check(
        "multi",
        "BEGIN;
         CREATE TABLE t(a INT, b, c, d, PRIMARY KEY(d, a)) WITHOUT ROWID;
         WITH RECURSIVE c(x) AS(SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<5000)
           REPLACE INTO t(a, b, c, d) SELECT (x*7919)%1200, x, zeroblob((x*37)%300), x%4 FROM c;
         WITH RECURSIVE c(x) AS(SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<5000)
           REPLACE INTO t(a, b, c, d) SELECT (x*7919)%1200, -x, zeroblob((x*11)%90), x%4
           FROM c WHERE x%3=0;
         COMMIT;",
        "SELECT d, a, b, length(c) FROM t ORDER BY d, a",
    );
}
