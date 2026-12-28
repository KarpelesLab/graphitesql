//! `Connection::open_with_flags` (`sqlite3_open_v2`'s `SQLITE_OPEN_READONLY`
//! / `READWRITE` / `CREATE`), `PRAGMA query_only`'s write transactions, and
//! `PRAGMA writable_schema` writing `sqlite_schema`. The C API side of each is
//! checked against SQLite 3.55.0 by `tests/capi/api_diff.c` (`open_readonly`,
//! `writable_schema`); here the Rust API, with the `sqlite3` CLI reading the
//! result where it is available.

#![cfg(feature = "std")]

use graphitesql::vfs::OpenFlags;
use graphitesql::{Connection, Error, Value};
use std::process::Command;

fn temp_path(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!(
        "graphitesql-openflags-{}-{name}",
        std::process::id()
    ));
    let p = p.to_string_lossy().into_owned();
    cleanup(&p);
    p
}

fn cleanup(path: &str) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{path}{suffix}"));
    }
}

fn ints(c: &Connection, sql: &str) -> Vec<i64> {
    c.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| match row[0] {
            Value::Integer(v) => v,
            ref o => panic!("not int: {o:?}"),
        })
        .collect()
}

fn readonly_err() -> Error {
    Error::Error("attempt to write a readonly database".into())
}

#[test]
fn read_only_connection_refuses_writes() {
    let path = temp_path("ro.db");
    let mut rw = Connection::open_with_flags(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
    rw.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1)")
        .unwrap();
    let mut ro = Connection::open_with_flags(&path, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(ro.db_readonly("main"), Some(true));
    assert_eq!(rw.db_readonly("main"), Some(false));
    assert_eq!(ro.db_readonly("temp"), None);
    assert_eq!(ro.db_readonly("nosuch"), None);
    assert_eq!(ints(&ro, "SELECT a FROM t"), [1]);
    for sql in [
        "INSERT INTO t VALUES(2)",
        "UPDATE t SET a = 3",
        "DELETE FROM t",
        "CREATE TABLE u(x)",
        "DROP TABLE t",
        "PRAGMA user_version = 5",
        "VACUUM",
    ] {
        let e = ro.execute(sql).unwrap_err();
        assert_eq!(e, readonly_err(), "{sql}");
    }
    // BEGIN IMMEDIATE is a read transaction there.
    ro.execute("BEGIN IMMEDIATE").unwrap();
    assert_eq!(
        ro.execute("INSERT INTO t VALUES(4)").unwrap_err(),
        readonly_err()
    );
    ro.execute("ROLLBACK").unwrap();
    // TEMP stays writable.
    ro.execute_batch("CREATE TEMP TABLE tt(x); INSERT INTO tt VALUES(7)")
        .unwrap();
    assert_eq!(ints(&ro, "SELECT x FROM tt"), [7]);
    assert_eq!(ro.db_readonly("temp"), Some(false));
    // Another connection's commits are seen.
    rw.execute("INSERT INTO t VALUES(6)").unwrap();
    assert_eq!(ints(&ro, "SELECT a FROM t ORDER BY a"), [1, 6]);
    // A file ATTACHed by it is read-only too, and never created.
    let aux = temp_path("ro-aux.db");
    rw.execute(&format!("ATTACH '{aux}' AS aux")).unwrap();
    rw.execute("CREATE TABLE aux.x(y)").unwrap();
    rw.execute("DETACH aux").unwrap();
    ro.execute(&format!("ATTACH '{aux}' AS aux")).unwrap();
    assert_eq!(ro.db_readonly("aux"), Some(true));
    assert_eq!(
        ro.execute("INSERT INTO aux.x VALUES(1)").unwrap_err(),
        readonly_err()
    );
    ro.execute("DETACH aux").unwrap();
    let missing = temp_path("ro-missing-aux.db");
    assert!(ro.execute(&format!("ATTACH '{missing}' AS m")).is_err());
    assert!(!std::path::Path::new(&missing).exists());
    drop(ro);
    let ok = rw.query("PRAGMA integrity_check").unwrap();
    assert_eq!(ok.rows, [[Value::Text("ok".into())]]);
    drop(rw);
    cleanup(&path);
    cleanup(&aux);
}

#[test]
fn read_only_wal_connection() {
    let path = temp_path("ro-wal.db");
    let mut rw = Connection::open_with_flags(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
    rw.execute("PRAGMA journal_mode=WAL").unwrap();
    rw.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1)")
        .unwrap();
    let mut ro = Connection::open_with_flags(&path, OpenFlags::READ_ONLY).unwrap();
    assert_eq!(ints(&ro, "SELECT count(*) FROM t"), [1]);
    rw.execute("INSERT INTO t VALUES(2)").unwrap();
    assert_eq!(ints(&ro, "SELECT count(*) FROM t"), [2]);
    assert_eq!(
        ro.execute("INSERT INTO t VALUES(3)").unwrap_err(),
        readonly_err()
    );
    // Its close does not checkpoint nor remove the log the writer uses.
    drop(ro);
    rw.execute("INSERT INTO t VALUES(3)").unwrap();
    assert_eq!(ints(&rw, "SELECT count(*) FROM t"), [3]);
    drop(rw);
    cleanup(&path);
}

#[test]
fn missing_files() {
    let path = temp_path("missing.db");
    assert!(matches!(
        Connection::open_with_flags(&path, OpenFlags::READ_ONLY),
        Err(Error::CantOpen(_))
    ));
    assert!(matches!(
        Connection::open_with_flags(&path, OpenFlags::READ_WRITE),
        Err(Error::CantOpen(_))
    ));
    assert!(!std::path::Path::new(&path).exists());
    let mut c = Connection::open_with_flags(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
    c.execute("CREATE TABLE t(a)").unwrap();
    drop(c);
    assert!(std::path::Path::new(&path).exists());
    let c = Connection::open_with_flags(&path, OpenFlags::READ_WRITE).unwrap();
    assert_eq!(ints(&c, "SELECT count(*) FROM t"), [0]);
    drop(c);
    cleanup(&path);
}

#[test]
fn query_only_refuses_write_transactions() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a)").unwrap();
    c.execute("PRAGMA query_only = 1").unwrap();
    assert_eq!(c.execute("BEGIN IMMEDIATE").unwrap_err(), readonly_err());
    assert_eq!(c.execute("BEGIN EXCLUSIVE").unwrap_err(), readonly_err());
    assert!(c.is_autocommit());
    assert_eq!(
        c.execute("PRAGMA user_version = 9").unwrap_err(),
        readonly_err()
    );
    assert_eq!(
        c.execute("INSERT INTO t VALUES(1)").unwrap_err(),
        readonly_err()
    );
    c.execute("BEGIN").unwrap();
    c.execute("COMMIT").unwrap();
    c.execute("PRAGMA query_only = 0").unwrap();
    c.execute("PRAGMA user_version = 9").unwrap();
    assert_eq!(ints(&c, "PRAGMA user_version"), [9]);
}

#[test]
fn writable_schema_edits_sqlite_schema() {
    let path = temp_path("ws.db");
    let mut c = Connection::open_with_flags(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
    c.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1)")
        .unwrap();
    let refused = Error::Error("table sqlite_master may not be modified".into());
    let edit = "UPDATE sqlite_schema SET sql = 'CREATE TABLE t(a, b DEFAULT 9)' WHERE name = 't'";
    assert_eq!(c.execute(edit).unwrap_err(), refused);
    c.execute("PRAGMA writable_schema = ON").unwrap();
    assert!(c.writable_schema());
    // Defensive mode keeps the schema table read-only.
    c.set_defensive(true);
    assert_eq!(c.execute(edit).unwrap_err(), refused);
    c.set_defensive(false);
    c.execute(edit).unwrap();
    c.execute(
        "INSERT INTO sqlite_schema VALUES('view', 'v', 'v', 0, 'CREATE VIEW v AS SELECT 42 AS x')",
    )
    .unwrap();
    c.execute("PRAGMA writable_schema = OFF").unwrap();
    assert!(!c.writable_schema());
    // This connection keeps its catalog (the schema cookie did not change)…
    assert_eq!(c.query("SELECT * FROM t").unwrap().columns, ["a"]);
    // …until `writable_schema = RESET` reloads it.
    c.execute("PRAGMA writable_schema = RESET").unwrap();
    assert_eq!(c.query("SELECT * FROM t").unwrap().columns, ["a", "b"]);
    // A new connection reads the edited schema.
    let d = Connection::open(&path).unwrap();
    assert_eq!(d.query("SELECT * FROM t").unwrap().columns, ["a", "b"]);
    assert_eq!(
        d.query("SELECT * FROM t").unwrap().rows,
        [[Value::Integer(1), Value::Integer(9)]]
    );
    assert_eq!(ints(&d, "SELECT x FROM v"), [42]);
    let ok = d.query("PRAGMA integrity_check").unwrap();
    assert_eq!(ok.rows, [[Value::Text("ok".into())]]);
    drop(d);
    drop(c);
    // The real sqlite3 reads the edited schema too.
    if Command::new("sqlite3").arg("--version").output().is_ok() {
        let out = Command::new("sqlite3")
            .arg(&path)
            .arg("SELECT * FROM t; SELECT x FROM v; PRAGMA integrity_check;")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "1|9\n42\nok\n");
    }
    cleanup(&path);
}
