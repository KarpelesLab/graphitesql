//! `SQLITE_BUSY_SNAPSHOT`: in WAL mode, a read transaction whose snapshot
//! another connection's commit has made stale cannot become a write
//! transaction (`walBeginWriteTransaction`). The statement fails with
//! [`Error::BusySnapshot`] (`SQLITE_BUSY`, extended code 517), the read
//! transaction goes on, and once it ends the write succeeds — without
//! losing the other connection's commit. (The C API side is checked
//! against SQLite by `tests/capi/api_diff.c`, `busy_snapshot`.)

#![cfg(feature = "std")]

use graphitesql::vfs::memory::MemoryVfs;
use graphitesql::{Connection, Error, Value};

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

fn two_conns(vfs: &MemoryVfs) -> (Connection, Connection) {
    {
        let mut c = Connection::create_vfs(vfs, "db", 4096).unwrap();
        c.execute("PRAGMA journal_mode=WAL").unwrap();
        c.execute("CREATE TABLE t(x)").unwrap();
        c.execute("INSERT INTO t VALUES(1)").unwrap();
    }
    (
        Connection::open_vfs(vfs, "db").unwrap(),
        Connection::open_vfs(vfs, "db").unwrap(),
    )
}

#[test]
fn stale_read_transaction_cannot_write() {
    let vfs = MemoryVfs::new();
    let (mut a, mut b) = two_conns(&vfs);
    a.execute("BEGIN").unwrap();
    assert_eq!(ints(&a, "SELECT x FROM t"), [1]);
    b.execute("INSERT INTO t VALUES(2)").unwrap();
    // The snapshot holds.
    assert_eq!(ints(&a, "SELECT x FROM t"), [1]);
    let e = a.execute("INSERT INTO t VALUES(3)").unwrap_err();
    assert_eq!(e, Error::BusySnapshot);
    assert_eq!((e.code(), e.extended_code()), (5, 517));
    assert_eq!(e.to_string(), "database is locked");
    // The read transaction goes on, and fails the same again.
    assert!(!a.is_autocommit());
    assert_eq!(ints(&a, "SELECT x FROM t"), [1]);
    assert_eq!(
        a.execute("UPDATE t SET x = x + 1").unwrap_err(),
        Error::BusySnapshot
    );
    a.execute("COMMIT").unwrap();
    a.execute("INSERT INTO t VALUES(3)").unwrap();
    assert_eq!(ints(&a, "SELECT x FROM t ORDER BY x"), [1, 2, 3]);
    assert_eq!(ints(&b, "SELECT x FROM t ORDER BY x"), [1, 2, 3]);
    let ok = a.query("PRAGMA integrity_check").unwrap();
    assert_eq!(ok.rows, [[Value::Text("ok".into())]]);
}

#[test]
fn current_read_transaction_writes() {
    let vfs = MemoryVfs::new();
    let (mut a, mut b) = two_conns(&vfs);
    // No other commit since the snapshot: the upgrade succeeds.
    a.execute("BEGIN").unwrap();
    assert_eq!(ints(&a, "SELECT x FROM t"), [1]);
    a.execute("INSERT INTO t VALUES(2)").unwrap();
    a.execute("COMMIT").unwrap();
    // A BEGIN that read nothing has no snapshot yet.
    a.execute("BEGIN").unwrap();
    b.execute("INSERT INTO t VALUES(3)").unwrap();
    a.execute("INSERT INTO t VALUES(4)").unwrap();
    a.execute("COMMIT").unwrap();
    assert_eq!(ints(&b, "SELECT x FROM t ORDER BY x"), [1, 2, 3, 4]);
}

#[test]
fn savepoint_read_is_a_snapshot_too() {
    let vfs = MemoryVfs::new();
    let (mut a, mut b) = two_conns(&vfs);
    a.execute("SAVEPOINT sp").unwrap();
    assert_eq!(ints(&a, "SELECT count(*) FROM t"), [1]);
    b.execute("INSERT INTO t VALUES(2)").unwrap();
    assert_eq!(a.execute("DELETE FROM t").unwrap_err(), Error::BusySnapshot);
    a.execute("RELEASE sp").unwrap();
    assert_eq!(ints(&b, "SELECT x FROM t ORDER BY x"), [1, 2]);
}
