//! Parity gates for the PRAGMA / VACUUM / journal-mode paths the VM used to
//! decline (the decline audit): pragmas addressed to TEMP or an attached
//! database, `temp_store_directory`, `foreign_key_check` against a view or
//! virtual-table parent and on other databases, `VACUUM INTO` an
//! expression, the column-DEFAULT types `integrity_check` reads
//! (`valueFromExpr`), the read-only header pragmas given a value, the
//! numeric token text of a pragma argument, and the opcodes run on a TEMP
//! database graphitesql has not created yet.
//!
//! Each script runs through the real `sqlite3` (3.55.0) shell and the
//! `graphitesql` shell on fresh databases (in a scratch directory, so that
//! relative `ATTACH` / `VACUUM INTO` files stay there); the outputs must be
//! identical, and no statement may fall back to the legacy executor
//! (`GRAPHITESQL_VM_TRACE`; a trace file that is never written counts as
//! no fallback).

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// A fresh scratch directory for one shell run.
fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("graphitesql_vm_decline_audit_pragma")
        .join(format!("{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Run `script` through `cmd` on `t.db` in `dir` (stdout then stderr).
fn run(cmd: &str, dir: &Path, trace: Option<&Path>, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.arg("t.db").current_dir(dir);
    if let Some(t) = trace {
        c.env("GRAPHITESQL_VM_TRACE", t);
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
    check_with(tag, script, false);
}

/// [`check`]; with `prepare_error_as_step`, the shells' `Parse error` /
/// `Error` labels are not compared (the `graphitesql` shell classifies a
/// compile-time error it does not know as a step error).
fn check_with(tag: &str, script: &str, prepare_error_as_step: bool) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = scratch(&format!("{tag}_a"));
    let b = scratch(&format!("{tag}_b"));
    let t = b.join("vm.trace");
    let mut want = run("sqlite3", &a, None, script);
    let mut got = run(env!("CARGO_BIN_EXE_graphitesql"), &b, Some(&t), script);
    let trace = std::fs::read_to_string(&t).unwrap_or_default();
    // Every database graphitesql wrote must pass sqlite3's integrity check.
    for f in std::fs::read_dir(&b).unwrap().flatten() {
        let p = f.path();
        if p.extension().is_some_and(|e| e == "db") {
            let out = Command::new("sqlite3")
                .arg(&p)
                .arg("PRAGMA integrity_check;")
                .output()
                .unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                "ok\n",
                "{tag}: {} fails the integrity check",
                p.display()
            );
        }
    }
    let _ = std::fs::remove_dir_all(&a);
    let _ = std::fs::remove_dir_all(&b);
    if prepare_error_as_step {
        // (Nor the caret block that follows a prepare-time error.)
        let norm = |s: &str| {
            s.replace("Parse error near", "Error near")
                .lines()
                .filter(|l| !l.starts_with("  "))
                .map(|l| format!("{l}\n"))
                .collect::<String>()
        };
        want = norm(&want);
        got = norm(&got);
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
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}\n--- sqlite3:\n{want}\n--- graphite:\n{got}",
            w.get(i),
            g.get(i)
        );
    }
    let fallbacks: Vec<&str> = trace
        .lines()
        .filter(|l| !l.contains("PRAGMA function_list") && !l.contains("PRAGMA module_list"))
        .collect();
    assert!(
        fallbacks.is_empty(),
        "{tag}: statements fell back to the legacy executor:\n{}",
        fallbacks.join("\n")
    );
}

#[test]
fn temp_database_pragmas() {
    check(
        "temp",
        "
CREATE TABLE t(a);
CREATE TEMP TABLE x(a);
PRAGMA temp.cache_size;
PRAGMA temp.synchronous;
PRAGMA temp.synchronous = FULL;
PRAGMA temp.synchronous;
PRAGMA temp.locking_mode;
PRAGMA temp.locking_mode = normal;
PRAGMA temp.secure_delete;
PRAGMA temp.journal_size_limit;
PRAGMA temp.mmap_size;
PRAGMA temp.mmap_size = 1000;
PRAGMA temp.page_size;
PRAGMA temp.auto_vacuum;
PRAGMA temp.cache_spill;
PRAGMA temp.encoding;
PRAGMA temp.foreign_keys;
PRAGMA temp.busy_timeout;
PRAGMA temp.temp_store;
PRAGMA temp.wal_autocheckpoint;
PRAGMA temp.threads;
PRAGMA temp.user_version;
PRAGMA temp.freelist_count;
PRAGMA temp.max_page_count;
PRAGMA temp.max_page_count = 100;
PRAGMA temp.incremental_vacuum;
PRAGMA temp.wal_checkpoint;
PRAGMA temp.journal_mode;
PRAGMA temp.pragma_list;
",
    );
}

#[test]
fn uncreated_temp_database() {
    check(
        "uncreated_temp",
        "
CREATE TABLE t(a);
PRAGMA temp.journal_mode;
PRAGMA temp.freelist_count;
PRAGMA temp.max_page_count;
PRAGMA temp.max_page_count = 50;
PRAGMA temp.incremental_vacuum(3);
PRAGMA temp.locking_mode;
PRAGMA temp.synchronous;
PRAGMA temp.page_size;
PRAGMA temp.auto_vacuum;
PRAGMA temp.data_version;
",
    );
}

#[test]
fn attached_database_pragmas() {
    check(
        "attached",
        "
ATTACH 'a2.db' AS a2;
CREATE TABLE a2.t(x);
PRAGMA a2.journal_mode;
PRAGMA a2.locking_mode;
PRAGMA a2.mmap_size;
PRAGMA a2.cache_size;
PRAGMA a2.synchronous;
PRAGMA a2.secure_delete;
PRAGMA a2.journal_size_limit;
PRAGMA a2.page_size;
PRAGMA a2.auto_vacuum;
PRAGMA a2.cache_spill;
PRAGMA a2.cache_spill = off;
PRAGMA a2.cache_spill;
PRAGMA cache_spill = on;
PRAGMA a2.encoding;
PRAGMA a2.default_cache_size;
PRAGMA a2.user_version = 5;
PRAGMA a2.user_version;
PRAGMA a2.freelist_count;
PRAGMA a2.page_count;
PRAGMA a2.max_page_count;
PRAGMA a2.incremental_vacuum(2);
PRAGMA a2.wal_checkpoint;
PRAGMA a2.optimize;
",
    );
}

#[test]
fn schema_less_setters_reach_attached_databases() {
    check(
        "propagate",
        "
PRAGMA secure_delete = 1;
PRAGMA mmap_size = 1000;
PRAGMA locking_mode = exclusive;
ATTACH 'a2.db' AS a2;
PRAGMA a2.secure_delete;
PRAGMA a2.mmap_size;
PRAGMA a2.locking_mode;
PRAGMA secure_delete = fast;
PRAGMA a2.secure_delete;
PRAGMA locking_mode = normal;
PRAGMA a2.locking_mode;
PRAGMA main.locking_mode;
PRAGMA locking_mode;
",
    );
}

#[test]
fn temp_store_directory() {
    if !sqlite3_available() {
        return;
    }
    let dir = std::env::temp_dir().join("graphitesql_vm_decline_audit_pragma");
    std::fs::create_dir_all(&dir).unwrap();
    let d = dir.display().to_string().replace('\'', "''");
    check(
        "temp_store_directory",
        &format!(
            "
CREATE TEMP TABLE x(a);
INSERT INTO x VALUES(1);
PRAGMA temp_store_directory = '{d}';
SELECT count(*) FROM temp.sqlite_schema;
PRAGMA temp_store_directory = '';
PRAGMA temp_store_directory;
PRAGMA temp_store = memory;
CREATE TEMP TABLE y(b);
INSERT INTO y VALUES(2);
PRAGMA temp_store_directory = '{d}';
SELECT * FROM y;
PRAGMA temp_store_directory = '';
PRAGMA data_store_directory = '{d}';
PRAGMA data_store_directory;
"
        ),
    );
    check_with(
        "temp_store_directory_errors",
        "
PRAGMA temp_store_directory = '/nonexistent/graphitesql/x';
PRAGMA temp_store_directory;
CREATE TEMP TABLE x(a);
BEGIN;
INSERT INTO x VALUES(1);
PRAGMA temp_store_directory = '';
COMMIT;
SELECT * FROM x;
",
        true,
    );
}

#[test]
fn foreign_key_check_parents_and_databases() {
    check(
        "fk_vtab_parent",
        "
CREATE VIRTUAL TABLE f USING fts5(x);
CREATE TABLE c(x REFERENCES f(x));
INSERT INTO c VALUES(1);
PRAGMA foreign_key_check;
",
    );
    check(
        "fk_view_parent",
        "
CREATE VIEW v AS SELECT 1 AS a;
CREATE TABLE c(x REFERENCES v(a));
PRAGMA foreign_key_check(c);
",
    );
    check(
        "fk_rtree_parent",
        "
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
CREATE TABLE c(x REFERENCES r);
INSERT INTO c VALUES(1);
PRAGMA foreign_key_check;
",
    );
    check(
        "fk_main",
        "
CREATE TABLE p(a PRIMARY KEY);
CREATE TABLE c(x REFERENCES p(a));
INSERT INTO c VALUES(1);
PRAGMA main.foreign_key_check;
PRAGMA foreign_key_check(c);
PRAGMA main.foreign_key_check(c);
PRAGMA foreign_key_check(nosuch);
PRAGMA main.foreign_key_check(nosuch);
EXPLAIN PRAGMA main.foreign_key_check;
",
    );
}

#[test]
fn vacuum_into_expressions() {
    check(
        "vacuum_into",
        "
CREATE TABLE t(a);
INSERT INTO t VALUES(3);
VACUUM INTO 'x' || '.db';
VACUUM main INTO (SELECT 'y.db');
VACUUM INTO lower('Z.DB');
ATTACH 'x.db' AS x;
ATTACH 'y.db' AS y;
ATTACH 'z.db' AS z;
SELECT * FROM x.t, y.t, z.t;
PRAGMA x.integrity_check;
VACUUM INTO 5;
VACUUM INTO NULL;
VACUUM INTO x'414243';
EXPLAIN VACUUM INTO 'q' || '.db';
EXPLAIN VACUUM main INTO (SELECT 'w.db');
",
    );
    // (The `graphitesql` shell labels a VACUUM's name-resolution error a
    // step error.)
    check_with(
        "vacuum_into_errors",
        "
CREATE TABLE t(a);
VACUUM INTO x;
VACUUM INTO count(*);
VACUUM INTO (SELECT a FROM t);
",
        true,
    );
}

#[test]
fn integrity_check_default_types() {
    check(
        "defaults",
        "
CREATE TABLE t(a DEFAULT (1+2) NOT NULL, b DEFAULT x'00' NOT NULL,
  c INT DEFAULT true NOT NULL, d TEXT DEFAULT -'x' NOT NULL,
  e DEFAULT current_time NOT NULL, f REAL DEFAULT (-1) NOT NULL,
  g TEXT DEFAULT +5 NOT NULL, h DEFAULT -(-5) NOT NULL,
  i INT DEFAULT CAST('7' AS TEXT) NOT NULL, j DEFAULT NULL NOT NULL,
  k DEFAULT (-(1)) NOT NULL, l TEXT DEFAULT -'3' NOT NULL);
INSERT INTO t DEFAULT VALUES;
PRAGMA integrity_check;
PRAGMA table_info(t);
EXPLAIN PRAGMA integrity_check;
CREATE TABLE u(a INT NOT NULL DEFAULT 'abc', b TEXT NOT NULL DEFAULT 12,
  c REAL NOT NULL DEFAULT '1e3', d BLOB NOT NULL DEFAULT 1.5,
  e INTEGER NOT NULL DEFAULT -9223372036854775808, f NOT NULL DEFAULT 0x10,
  g NOT NULL DEFAULT -0x10, h NOT NULL DEFAULT (- - 3), i TEXT NOT NULL DEFAULT false);
EXPLAIN PRAGMA quick_check(u);
",
    );
}

#[test]
fn header_values_and_value_tokens() {
    check(
        "header",
        "
CREATE TABLE t(a);
PRAGMA freelist_count = 5;
PRAGMA schema_version;
PRAGMA schema_version = 10;
PRAGMA schema_version;
EXPLAIN PRAGMA schema_version = 11;
EXPLAIN PRAGMA freelist_count = 2;
PRAGMA user_version = +5;
PRAGMA user_version;
PRAGMA user_version = -0.5;
PRAGMA user_version;
PRAGMA cache_size = 1.50;
PRAGMA cache_size;
PRAGMA cache_size = -1e3;
PRAGMA cache_size;
PRAGMA cache_size = 1e400;
PRAGMA cache_size;
PRAGMA user_version = 0x10;
PRAGMA user_version;
PRAGMA user_version = 99999999999999999999;
PRAGMA user_version;
PRAGMA max_page_count = 1e3;
",
    );
}

#[test]
fn checkpoint_noop_and_attach_arguments() {
    check(
        "noop",
        "
CREATE TABLE t(a);
PRAGMA wal_checkpoint(noop);
PRAGMA main.wal_checkpoint(NOOP);
ATTACH 1.5 AS x;
ATTACH x'00' AS y;
ATTACH 12 AS z;
SELECT name FROM pragma_database_list;
",
    );
}

#[test]
fn table_list_and_eponymous_tables() {
    check(
        "table_list",
        "
CREATE VIRTUAL TABLE f4 USING fts4(y);
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
PRAGMA table_list;
PRAGMA table_info(pragma_nonexistent);
PRAGMA table_info(pragma_shrink_memory);
PRAGMA table_info(pragma_user_version);
PRAGMA table_info(json_each);
PRAGMA table_xinfo(generate_series);
PRAGMA index_list(json_each);
PRAGMA foreign_key_list(json_each);
",
    );
}

#[test]
fn pragma_value_syntax() {
    check(
        "value_syntax",
        "
PRAGMA user_version = 1+1;
PRAGMA user_version = (5);
PRAGMA user_version = x'01';
PRAGMA user_version = -'a';
PRAGMA cache_size = - -5;
PRAGMA user_version = null;
PRAGMA user_version = ?;
PRAGMA user_version = true;
PRAGMA user_version;
PRAGMA cache_size = -0x10;
PRAGMA cache_size;
PRAGMA user_version = \"7\";
PRAGMA user_version;
PRAGMA user_version = -9223372036854775808;
PRAGMA user_version;
CREATE TABLE t(a);
PRAGMA quick_check(1.5);
PRAGMA integrity_check(-2.5e1);
PRAGMA integrity_check(0x10);
PRAGMA integrity_check(+3);
PRAGMA integrity_check('5');
PRAGMA foreign_key_check(-1);
",
    );
}
