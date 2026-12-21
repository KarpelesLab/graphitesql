//! Connection-level divergences from `sqlite3` 3.55 (per-database pragmas,
//! TEMP creation timing, VACUUM, `changes()`, …), checked differentially:
//! each script runs through the `sqlite3` CLI (3.55 or later; skipped
//! otherwise) and the `graphitesql` shell, and stdout, stderr and the exit
//! status must match — and, for a file database, the bytes of the files the
//! script leaves behind. The TCL case each script comes from (if any) is
//! named in its test.

#![cfg(feature = "std")]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_355() -> bool {
    let Ok(out) = Command::new("sqlite3").arg("--version").output() else {
        return false;
    };
    let v = String::from_utf8_lossy(&out.stdout);
    let mut it = v
        .split_whitespace()
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0)) >= (3, 55)
}

fn run(bin: &str, dir: &Path, args: &[&str], sql: &str) -> (String, String, i32) {
    let mut child = Command::new(bin)
        .args(args)
        .current_dir(dir)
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
        .write_all(sql.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

/// A fresh, empty scratch directory for one shell run of test `tag`.
fn scratch(tag: &str, who: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("gsql-conn-div-{}-{tag}-{who}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The files of `dir` (name and bytes), sorted by name.
fn files(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut v: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    v.sort();
    v
}

/// Run `sql` through both shells on database `db` (a file name, in a fresh
/// scratch directory each, or `:memory:`) and compare the output and the
/// files left behind.
fn check_db(tag: &str, db: &str, sql: &str) {
    check_impl(tag, db, sql, true);
}

/// [`check_db`] comparing the output only.
fn check_db_output(tag: &str, db: &str, sql: &str) {
    check_impl(tag, db, sql, false);
}

fn check_impl(tag: &str, db: &str, sql: &str, compare_files: bool) {
    if !sqlite3_355() {
        eprintln!("{tag}: sqlite3 3.55+ not available; skipping");
        return;
    }
    let ds = scratch(tag, "s");
    let dg = scratch(tag, "g");
    let s = run("sqlite3", &ds, &[db], sql);
    let g = run(env!("CARGO_BIN_EXE_graphitesql"), &dg, &[db], sql);
    assert_eq!(s.0, g.0, "stdout mismatch for `{tag}`");
    assert_eq!(s.1, g.1, "stderr mismatch for `{tag}`");
    assert_eq!(s.2, g.2, "exit status mismatch for `{tag}`");
    if !compare_files {
        let _ = std::fs::remove_dir_all(&ds);
        let _ = std::fs::remove_dir_all(&dg);
        return;
    }
    let (fs, mut fg) = (files(&ds), files(&dg));
    // (graphitesql creates `-journal` and `-wal` files with every database
    // file it opens; empty ones are not part of this comparison.)
    fg.retain(|(n, b)| !((n.ends_with("-wal") || n.ends_with("-journal")) && b.is_empty()));
    let names = |f: &[(String, Vec<u8>)]| f.iter().map(|x| x.0.clone()).collect::<Vec<_>>();
    assert_eq!(names(&fs), names(&fg), "files left behind for `{tag}`");
    for ((n, a), (_, b)) in fs.iter().zip(&fg) {
        assert!(a == b, "bytes of `{n}` differ for `{tag}`");
    }
    let _ = std::fs::remove_dir_all(&ds);
    let _ = std::fs::remove_dir_all(&dg);
}

fn check(tag: &str, sql: &str) {
    check_db(tag, ":memory:", sql);
}

/// pragma2-4.1: the per-database pragmas of TEMP and the attached databases
/// keep their own values (and a re-attached database starts afresh).
#[test]
fn per_database_pragmas() {
    check(
        "pragma2-4.1",
        "CREATE TEMP TABLE x(a);
         ATTACH ':memory:' AS aux;
         PRAGMA temp.cache_size=77; PRAGMA temp.cache_size; PRAGMA main.cache_size;
         PRAGMA aux.cache_size=-500; PRAGMA aux.cache_size; PRAGMA cache_size;
         PRAGMA aux.cache_spill; PRAGMA aux.cache_spill=300; PRAGMA aux.cache_spill;
         PRAGMA aux.synchronous=0; PRAGMA aux.synchronous; PRAGMA synchronous;
         PRAGMA aux.secure_delete=1; PRAGMA aux.secure_delete; PRAGMA secure_delete;
         PRAGMA aux.journal_size_limit=1000; PRAGMA aux.journal_size_limit;
         PRAGMA journal_size_limit;
         PRAGMA aux.locking_mode=exclusive; PRAGMA aux.locking_mode; PRAGMA locking_mode;
         PRAGMA aux.mmap_size=0; PRAGMA aux.mmap_size;
         PRAGMA temp.mmap_size=4096; PRAGMA temp.mmap_size;
         PRAGMA aux.default_cache_size=123; PRAGMA aux.default_cache_size;
         PRAGMA aux.cache_size;
         DETACH aux; ATTACH ':memory:' AS aux;
         PRAGMA aux.cache_size; PRAGMA aux.secure_delete;
         PRAGMA secure_delete=1; PRAGMA aux.secure_delete; PRAGMA temp.secure_delete;
         PRAGMA temp.synchronous=2; PRAGMA temp.synchronous;
         PRAGMA temp.cache_spill; PRAGMA temp.cache_spill=10; PRAGMA temp.cache_spill;
         PRAGMA temp.journal_size_limit=5; PRAGMA temp.journal_size_limit;
         PRAGMA temp.locking_mode=normal;",
    );
}

/// The memory-map limit of an attached file and of an in-memory database
/// (whose VFS has no `SQLITE_FCNTL_MMAP_SIZE` answer).
#[test]
fn per_database_mmap_size() {
    check_db_output(
        "mmap_size",
        ":memory:",
        "ATTACH ':memory:' AS aux; PRAGMA aux.mmap_size; PRAGMA aux.mmap_size=0;
         ATTACH 'o.db' AS o;
         .print a
         PRAGMA o.mmap_size=8192;
         .print b
         PRAGMA mmap_size=0;
         .print c
         PRAGMA o.mmap_size;
         .print d
         PRAGMA mmap_size; PRAGMA temp.mmap_size; PRAGMA temp.mmap_size=4096;
         PRAGMA aux.locking_mode; PRAGMA o.locking_mode;",
    );
}

/// pragma-14.1 / pragma-14.2: a database file no write transaction has
/// initialized has no pages, and neither has a TEMP database `PRAGMA
/// temp.page_count` opens (or one not open at all).
#[test]
fn page_count_of_empty_databases() {
    check_db(
        "pragma-14.1",
        "t.db",
        "PRAGMA auto_vacuum = 0; PRAGMA page_count; PRAGMA main.page_count;
         CREATE TABLE abc(a, b, c);
         PRAGMA page_count; PRAGMA main.page_count; PRAGMA temp.page_count;",
    );
    check(
        "page_count-memory",
        "PRAGMA page_count; PRAGMA temp.page_count;
         BEGIN; CREATE TABLE q(a); PRAGMA page_count; ROLLBACK; PRAGMA page_count;
         BEGIN IMMEDIATE; PRAGMA page_count; COMMIT; PRAGMA page_count;
         ATTACH ':memory:' AS aux; PRAGMA aux.page_count;
         CREATE TABLE aux.x(a); PRAGMA aux.page_count;
         PRAGMA auto_vacuum=1; PRAGMA page_count;",
    );
    check(
        "page_count-temp",
        "CREATE TEMP TABLE x(a); INSERT INTO x VALUES(1);
         PRAGMA temp.page_count; PRAGMA page_count;",
    );
}

/// TEMP is opened when SQLite opens it: by ANALYZE temp and by an ALTER
/// TABLE … RENAME (whose nested UPDATE of `sqlite_temp_schema` begins a
/// write transaction on it), not by an EXPLAIN.
#[test]
fn temp_database_creation_timing() {
    check("analyze-temp", "ANALYZE temp; PRAGMA temp.page_count;");
    check(
        "explain-analyze-temp",
        "EXPLAIN ANALYZE temp; SELECT 1; PRAGMA temp.page_count;",
    );
    check(
        "alter-rename-temp",
        "CREATE TABLE t(a); ALTER TABLE t RENAME TO u; PRAGMA temp.page_count;",
    );
}

/// e_changes-1.2.11: a statement whose changes are rolled back sets
/// `changes()` to 0; an `OR FAIL` one keeps (and counts) the rows it
/// changed before the failure.
#[test]
fn changes_after_a_failed_statement() {
    for (tag, wr) in [
        ("e_changes-1.2.11", " WITHOUT ROWID"),
        ("e_changes-1.1.11", ""),
    ] {
        check(
            tag,
            &format!(
                "CREATE TABLE t1(a, b, PRIMARY KEY(a, b)){wr};
                 CREATE UNIQUE INDEX i2 ON t1(a);
                 INSERT INTO t1 VALUES(1,1),(2,2),(3,3),(4,4),(5,5); SELECT changes();
                 INSERT INTO t1 VALUES('a', 0), ('b', 0), (1, 0), (0, 11);
                 SELECT changes(), total_changes();
                 BEGIN;
                 INSERT INTO t1 VALUES('a', 0), ('b', 0), (1, 0), (0, 11);
                 SELECT changes(), total_changes();
                 INSERT OR FAIL INTO t1 VALUES('x', 0), ('y', 0), (1, 0), (0, 11);
                 SELECT changes(), total_changes();
                 INSERT OR ROLLBACK INTO t1 VALUES('xx', 0), ('yy', 0), (1, 0), (0, 11);
                 SELECT changes(), total_changes();
                 INSERT OR FAIL INTO t1 VALUES('p', 0), ('q', 0), (1, 0), (0, 11);
                 SELECT changes(), total_changes();
                 UPDATE OR FAIL t1 SET a=3 WHERE a>=1;
                 SELECT changes(), total_changes();
                 SELECT count(*) FROM t1;"
            ),
        );
    }
}

/// vacuum2-4.1: VACUUM applies a pending `PRAGMA auto_vacuum` change
/// (`db->nextAutovac`), to the rebuilt database and to a `VACUUM INTO` copy.
#[test]
fn vacuum_applies_pending_auto_vacuum() {
    let sql = "PRAGMA auto_vacuum=1;
         CREATE TABLE t(a, b);
         INSERT INTO t VALUES(1, 2);
         INSERT INTO t VALUES(1, 2);
         PRAGMA auto_vacuum=0;
         PRAGMA auto_vacuum;
         VACUUM;
         PRAGMA auto_vacuum; PRAGMA integrity_check;
         PRAGMA auto_vacuum=2;
         VACUUM;
         PRAGMA auto_vacuum; PRAGMA page_count; PRAGMA integrity_check;
         PRAGMA auto_vacuum=0;
         VACUUM INTO 'x.db';
         ATTACH 'x.db' AS x; PRAGMA x.auto_vacuum; PRAGMA x.integrity_check;";
    check_db_output("vacuum2-4.1", "t.db", sql);
    check("vacuum2-4.1-memory", sql);
}

/// `VACUUM temp INTO` copies TEMP (opening it first); `VACUUM INTO
/// ':memory:'` writes no file; the copy's header carries the source's meta
/// values with the schema cookie bumped, and that of a database of no pages
/// has no file format or text encoding.
#[test]
fn vacuum_into_targets() {
    check(
        "vacuum-into",
        "PRAGMA user_version=7; PRAGMA application_id=9;
         CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2);
         VACUUM INTO 'x.db';
         VACUUM INTO ':memory:';
         CREATE TEMP TABLE tt(x); INSERT INTO tt VALUES(5);
         VACUUM temp INTO 'y.db';
         ATTACH 'y.db' AS y; SELECT * FROM y.tt;",
    );
    check(
        "vacuum-into-empty",
        "VACUUM temp INTO 'y.db'; PRAGMA temp.page_count;
         EXPLAIN VACUUM temp INTO 'q.db';
         VACUUM INTO 'x.db';
         ATTACH ':memory:' AS a; VACUUM a INTO 'a.db';",
    );
}

/// The `sqlite_stat1` statistics loaded with the schema: a schema change
/// that reloads the schema from scratch (ALTER TABLE — DROP COLUMN among
/// them —, a rolled-back transaction) loads them again, so a direct edit of
/// `sqlite_stat1` shows; one that parses only its new rows (CREATE, DROP)
/// keeps the loaded ones.
#[test]
fn statistics_across_schema_changes() {
    let base = "CREATE TABLE t(a,b,c,d); CREATE INDEX ia ON t(a); CREATE INDEX ib ON t(b);
         WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i<100)
         INSERT INTO t SELECT i, i%10, i, i FROM r;
         ANALYZE;
         UPDATE sqlite_stat1 SET stat='100 1' WHERE idx='ib';
         UPDATE sqlite_stat1 SET stat='100 100' WHERE idx='ia';
";
    for (i, change) in [
        "ALTER TABLE t DROP COLUMN d;",
        "CREATE TABLE z(x);",
        "CREATE INDEX ic ON t(c);",
        "DROP INDEX ib;",
        "CREATE VIEW v AS SELECT 1; DROP VIEW v;",
        "ALTER TABLE t ADD COLUMN e;",
        "CREATE TABLE z(x); ALTER TABLE z RENAME TO zz;",
        "BEGIN; CREATE TABLE z(x); ROLLBACK;",
    ]
    .iter()
    .enumerate()
    {
        check(
            &format!("stat1-reload-{i}"),
            &format!(
                "{base}{change}
                 EXPLAIN QUERY PLAN SELECT * FROM t WHERE a=5 AND b=3;"
            ),
        );
    }
}

/// A new database file stays empty until a transaction writes it — a
/// script that only reads, or only uses TEMP and attached databases,
/// leaves it empty — and the first commit writes the page 1 sqlite3 does
/// (change counter 1, and no file format or text encoding before the
/// first CREATE).
#[test]
fn new_database_file_bytes() {
    for (i, sql) in [
        "SELECT 1;",
        "PRAGMA page_count; PRAGMA temp.page_count;",
        "CREATE TEMP TABLE x(a); INSERT INTO x VALUES(1); PRAGMA temp.page_count;",
        "ATTACH 'o.db' AS o; CREATE TABLE o.x(a); INSERT INTO o.x VALUES(1);
         PRAGMA o.page_count; PRAGMA page_count;",
        "BEGIN; CREATE TABLE q(a); ROLLBACK; PRAGMA page_count;",
        "BEGIN IMMEDIATE; COMMIT; PRAGMA page_count;",
        "CREATE TABLE t(a);",
        "PRAGMA auto_vacuum=0; PRAGMA page_count; CREATE TABLE abc(a, b, c);
         PRAGMA page_count; PRAGMA temp.page_count;",
        "PRAGMA user_version=1; PRAGMA page_count; PRAGMA user_version=2;
         CREATE TABLE t(a); PRAGMA encoding;",
        "PRAGMA page_size=1024; PRAGMA page_count; CREATE TABLE t(a); PRAGMA page_size;",
        "PRAGMA encoding='UTF-16le'; PRAGMA application_id=5;
         CREATE TABLE t(a); INSERT INTO t VALUES('x'); PRAGMA encoding;",
        "PRAGMA auto_vacuum=1; CREATE TABLE t(a); INSERT INTO t VALUES(1);
         PRAGMA integrity_check;",
        "PRAGMA user_version=3;
.open t.db
PRAGMA user_version; CREATE TABLE z(a); PRAGMA integrity_check;",
    ]
    .iter()
    .enumerate()
    {
        check_db(&format!("new-file-{i}"), "t.db", sql);
    }
}
