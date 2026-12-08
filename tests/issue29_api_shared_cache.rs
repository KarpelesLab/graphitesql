//! Issue #29: connections to one shared-cache in-memory database lock against
//! each other with SQLite's table-level rules. The scenarios and messages were
//! taken from the real `sqlite3` 3.55 CLI (`.connection` + `.open
//! "file:x?mode=memory&cache=shared"`).

#![cfg(feature = "std")]

use graphitesql::{Connection, Error, SharedCache, Value};

/// `query` takes `&self` and cannot swap in a newer catalog, so pick up
/// another connection's schema changes first (`execute` does it itself).
fn count(c: &mut Connection, t: &str) -> Value {
    c.refresh_schema().unwrap();
    c.query(&format!("SELECT count(*) FROM {t}")).unwrap().rows[0][0].clone()
}

fn locked(r: graphitesql::Result<impl std::fmt::Debug>) -> String {
    match r {
        Err(Error::Locked(m)) => {
            assert_eq!(Error::Locked(m.clone()).code(), 6);
            m
        }
        other => panic!("expected SQLITE_LOCKED, got {other:?}"),
    }
}

#[test]
fn writer_blocks_writers_and_readers_of_its_tables() {
    let cache = SharedCache::new();
    let mut c0 = Connection::open_shared(&cache).unwrap();
    let mut c1 = Connection::open_shared(&cache).unwrap();
    c0.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(1); CREATE TABLE u(y);")
        .unwrap();
    // Committed data and schema are visible to the other connection.
    assert_eq!(count(&mut c1, "t"), Value::Integer(1));
    c0.execute("BEGIN").unwrap();
    c0.execute("INSERT INTO t VALUES(2)").unwrap();
    assert_eq!(
        locked(c1.query("SELECT count(*) FROM t")),
        "database table is locked: t"
    );
    // A table the writer has not touched stays readable.
    assert_eq!(count(&mut c1, "u"), Value::Integer(0));
    // Only one writer per shared cache.
    assert_eq!(
        locked(c1.execute("INSERT INTO u VALUES(9)")),
        "database table is locked"
    );
    assert_eq!(
        locked(c1.execute("INSERT INTO t VALUES(3)")),
        "database table is locked"
    );
    // read_uncommitted skips the table locks.
    c1.execute("PRAGMA read_uncommitted = 1").unwrap();
    assert_eq!(
        c1.query("PRAGMA read_uncommitted").unwrap().rows[0][0],
        Value::Integer(1)
    );
    assert!(c1.query("SELECT count(*) FROM t").is_ok());
    c1.execute("PRAGMA read_uncommitted = 0").unwrap();
    c0.execute("COMMIT").unwrap();
    assert_eq!(count(&mut c1, "t"), Value::Integer(2));
    // Now c1 may write.
    c1.execute("INSERT INTO u VALUES(9)").unwrap();
    assert_eq!(count(&mut c0, "u"), Value::Integer(1));
}

#[test]
fn readers_in_a_transaction_hold_read_locks() {
    let cache = SharedCache::new();
    let mut c0 = Connection::open_shared(&cache).unwrap();
    let mut c1 = Connection::open_shared(&cache).unwrap();
    c0.execute_batch("CREATE TABLE t(x); CREATE TABLE u(y); INSERT INTO u VALUES(1);")
        .unwrap();
    c1.execute("BEGIN").unwrap();
    assert_eq!(count(&mut c1, "u"), Value::Integer(1));
    assert_eq!(
        locked(c0.execute("INSERT INTO u VALUES(10)")),
        "database table is locked: u"
    );
    // Other tables remain writable, and their commits are visible to the reader.
    c0.execute("INSERT INTO t VALUES(5)").unwrap();
    assert_eq!(count(&mut c1, "t"), Value::Integer(1));
    // A schema change needs the schema table, which the reader has locked.
    assert_eq!(
        locked(c0.execute("CREATE TABLE zz(a)")),
        "database table is locked: sqlite_master"
    );
    c1.execute("COMMIT").unwrap();
    c0.execute("INSERT INTO u VALUES(10)").unwrap();
    c0.execute("CREATE TABLE zz(a)").unwrap();
    assert_eq!(count(&mut c1, "u"), Value::Integer(2));
    assert_eq!(count(&mut c1, "zz"), Value::Integer(0));
}

#[test]
fn uncommitted_schema_change_locks_the_schema() {
    let cache = SharedCache::new();
    let mut c0 = Connection::open_shared(&cache).unwrap();
    let mut c1 = Connection::open_shared(&cache).unwrap();
    c0.execute_batch("CREATE TABLE u(y); INSERT INTO u VALUES(1);")
        .unwrap();
    c0.execute("BEGIN").unwrap();
    c0.execute("CREATE TABLE z(q)").unwrap();
    assert_eq!(
        locked(c1.query("SELECT count(*) FROM u")),
        "database schema is locked: main"
    );
    assert_eq!(
        locked(c1.query("SELECT 1")),
        "database schema is locked: main"
    );
    c0.execute("COMMIT").unwrap();
    assert_eq!(count(&mut c1, "z"), Value::Integer(0));
    // Closing a connection releases everything it held.
    c0.execute("BEGIN").unwrap();
    c0.execute("INSERT INTO u VALUES(2)").unwrap();
    drop(c0);
    c1.execute("INSERT INTO u VALUES(3)").unwrap();
    assert_eq!(count(&mut c1, "u"), Value::Integer(2));
}

#[test]
fn named_shared_memory_databases() {
    let mut a = Connection::open_shared_memory("g29_named").unwrap();
    a.execute("CREATE TABLE t(x)").unwrap();
    a.execute("INSERT INTO t VALUES(1)").unwrap();
    let mut b = Connection::open_shared_memory("g29_named").unwrap();
    assert_eq!(count(&mut b, "t"), Value::Integer(1));
    // A different name is a different database.
    let other = Connection::open_shared_memory("g29_other").unwrap();
    assert!(other.query("SELECT * FROM t").is_err());
    // The database lives while a connection is open, and goes with the last.
    drop(a);
    drop(b);
    let again = Connection::open_shared_memory("g29_named").unwrap();
    assert!(again.query("SELECT * FROM t").is_err());
}

/// SQLite shares one page cache between shared-cache connections, so a
/// `read_uncommitted` reader sees the writer's uncommitted rows (a dirty
/// read) — and stops seeing them once the writer rolls back. (Python's
/// sqlite3 on `file:x?mode=memory&cache=shared` prints the same counts.)
#[test]
fn read_uncommitted_sees_uncommitted_rows() {
    let cache = SharedCache::new();
    let mut a = Connection::open_shared(&cache).unwrap();
    let mut b = Connection::open_shared(&cache).unwrap();
    a.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(1);")
        .unwrap();
    b.execute("PRAGMA read_uncommitted = 1").unwrap();
    let sum = |b: &Connection| b.query("SELECT count(*), sum(x) FROM t").unwrap().rows[0].clone();
    a.execute("BEGIN").unwrap();
    for i in 2..=500 {
        a.execute(&format!("INSERT INTO t VALUES({i})")).unwrap();
    }
    assert_eq!(sum(&b), [Value::Integer(500), Value::Integer(125250)]);
    a.execute("UPDATE t SET x = -x WHERE x < 3").unwrap();
    assert_eq!(sum(&b), [Value::Integer(500), Value::Integer(125244)]);
    a.execute("ROLLBACK").unwrap();
    assert_eq!(sum(&b), [Value::Integer(1), Value::Integer(1)]);
    // A committed transaction stays visible.
    a.execute("BEGIN").unwrap();
    a.execute("INSERT INTO t VALUES(5)").unwrap();
    assert_eq!(sum(&b), [Value::Integer(2), Value::Integer(6)]);
    a.execute("COMMIT").unwrap();
    assert_eq!(sum(&b), [Value::Integer(2), Value::Integer(6)]);
    // Without read_uncommitted the table lock still applies.
    b.execute("PRAGMA read_uncommitted = 0").unwrap();
    a.execute("BEGIN").unwrap();
    a.execute("INSERT INTO t VALUES(7)").unwrap();
    assert_eq!(
        locked(b.query("SELECT count(*) FROM t")),
        "database table is locked: t"
    );
    a.execute("COMMIT").unwrap();
    assert_eq!(sum(&b), [Value::Integer(3), Value::Integer(13)]);
}

/// `query()` (a `&self` call) picks up schema changes made by another
/// connection, as SQLite re-reads the schema when its cookie moved.
#[test]
fn query_sees_other_connections_schema_changes() {
    let cache = SharedCache::new();
    let mut a = Connection::open_shared(&cache).unwrap();
    let b = Connection::open_shared(&cache).unwrap();
    a.execute_batch("CREATE TABLE n(y); INSERT INTO n VALUES(7);")
        .unwrap();
    assert_eq!(
        b.query("SELECT y FROM n").unwrap().rows[0][0],
        Value::Integer(7)
    );
    a.execute_batch("DROP TABLE n; CREATE TABLE m(z); INSERT INTO m VALUES(8);")
        .unwrap();
    assert!(b.query("SELECT y FROM n").is_err());
    assert_eq!(
        b.query("SELECT z FROM m").unwrap().rows[0][0],
        Value::Integer(8)
    );
    a.execute("CREATE INDEX mz ON m(z)").unwrap();
    assert_eq!(
        b.query("SELECT count(*) FROM sqlite_schema").unwrap().rows[0][0],
        Value::Integer(2)
    );
    assert_eq!(
        b.query("SELECT z FROM m WHERE z = 8").unwrap().rows[0][0],
        Value::Integer(8)
    );
}
