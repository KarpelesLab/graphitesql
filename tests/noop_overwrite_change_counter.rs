//! Writing a row or index entry over itself with identical bytes leaves its
//! page unwritten, as SQLite's `btreeOverwriteContent` does (it compares the
//! bytes before `sqlite3PagerWrite`): a statement that changes nothing on
//! disk dirties no page, so its commit does not bump the file change
//! counter. Each statement runs in its own autocommit transaction through
//! the real `sqlite3` and through graphitesql; the two files must then be
//! identical, change counter included (bytes 92..100, the version-valid-for
//! number and the writing library's version, excepted), and the
//! graphitesql file must pass `PRAGMA integrity_check`.

#![cfg(feature = "std")]

use std::process::Command;

use graphitesql::Connection;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn tmp(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphite_noopow_{}_{}.db",
        std::process::id(),
        name
    ));
    p.to_string_lossy().into_owned()
}

fn remove(db: &str) {
    for s in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{db}{s}"));
    }
}

fn run(name: &str, setup: &str, statements: &[&str]) {
    if !sqlite3_available() {
        eprintln!("sqlite3 not found; skipping {name}");
        return;
    }
    let s_db = tmp(&format!("{name}_s"));
    let g_db = tmp(&format!("{name}_g"));
    remove(&s_db);
    remove(&g_db);
    for st in core::iter::once(&setup).chain(statements) {
        let out = Command::new("sqlite3")
            .arg(&s_db)
            .arg(st)
            .output()
            .expect("run sqlite3");
        assert!(out.status.success(), "{name}: sqlite3 failed on {st}");
    }
    {
        let vfs = graphitesql::vfs::std_file::StdVfs::new();
        let mut c = Connection::create_vfs(&vfs, &g_db, 4096).unwrap();
        c.execute_batch(setup).unwrap();
        drop(c);
        for st in statements {
            let mut c = Connection::open(&g_db).unwrap();
            c.execute_batch(st)
                .unwrap_or_else(|e| panic!("{name}: graphitesql failed on {st}: {e}"));
        }
    }
    let a = std::fs::read(&s_db).unwrap();
    let b = std::fs::read(&g_db).unwrap();
    assert_eq!(a.len(), b.len(), "{name}: file sizes differ");
    assert_eq!(&a[24..28], &b[24..28], "{name}: change counters differ");
    let first = (0..a.len()).find(|&i| a[i] != b[i] && !(92..100).contains(&i));
    assert_eq!(first, None, "{name}: first differing byte");
    let out = Command::new("sqlite3")
        .arg(&g_db)
        .arg("PRAGMA integrity_check")
        .output()
        .expect("run sqlite3");
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok", "{name}");
    remove(&s_db);
    remove(&g_db);
}

#[test]
fn identical_overwrites_leave_the_file_alone() {
    run(
        "same",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c); CREATE INDEX tb ON t(b);
         INSERT INTO t VALUES(1,'x',2),(2,'y',3),(3,zeroblob(5000),4);
         CREATE TABLE w(k PRIMARY KEY, v) WITHOUT ROWID; INSERT INTO w VALUES('a',1);",
        &[
            "UPDATE t SET b=b",
            "UPDATE t SET c=c WHERE a=1",
            "INSERT OR REPLACE INTO w VALUES('a',1)",
            "REPLACE INTO t VALUES(2,'y',3)",
            "UPDATE w SET v=1",
            "UPDATE t SET c=5 WHERE a=2",
            "UPDATE t SET c=c",
            "REPLACE INTO w VALUES('a',2)",
            "UPDATE t SET b=zeroblob(4999)||x'01' WHERE a=3",
            "UPDATE t SET b=zeroblob(4999)||x'01' WHERE a=3",
        ],
    );
}

#[test]
fn nocase_index_overwrite_with_new_bytes_is_written() {
    run(
        "nocase",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b COLLATE NOCASE UNIQUE);
         INSERT INTO t VALUES(1,'abc'),(2,'Def');
         CREATE TABLE w(k COLLATE NOCASE PRIMARY KEY, v) WITHOUT ROWID;
         INSERT INTO w VALUES('Key',1);",
        &[
            "UPDATE t SET b='ABC' WHERE a=1",
            "UPDATE t SET b='ABC' WHERE a=1",
            "REPLACE INTO w VALUES('KEY',1)",
            "REPLACE INTO w VALUES('KEY',1)",
        ],
    );
}
