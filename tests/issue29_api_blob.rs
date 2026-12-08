//! Issue #29: incremental BLOB I/O in the Rust API (`graphitesql::Blob`, the
//! counterpart of `sqlite3_blob_*`), with SQLite's (vdbeblob.c) error semantics.
//! The expected messages are SQLite 3.55's.

#![cfg(feature = "std")]

use graphitesql::{Blob, Connection, Error, Value};
use std::process::Command;

fn setup() -> Connection {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(
        "CREATE TABLE t(a, b, c, d);
         CREATE INDEX ib ON t(b);
         INSERT INTO t VALUES(x'01020304', x'03', NULL, 'hello');
         INSERT INTO t VALUES(5, 1.5, 'txt', x'');
         CREATE VIEW v AS SELECT * FROM t;
         CREATE TABLE w(a PRIMARY KEY, b) WITHOUT ROWID;
         CREATE TABLE g(a, b AS (a + 1));",
    )
    .unwrap();
    c
}

fn open_err(c: &Connection, table: &str, col: &str, row: i64, w: bool) -> String {
    match Blob::open(c, "main", table, col, row, w) {
        Ok(_) => "ok".into(),
        Err(e) => e.to_string(),
    }
}

#[test]
fn open_errors_match_sqlite() {
    let c = setup();
    for (table, col, row, w, msg) in [
        ("nope", "a", 1, false, "no such table: main.nope"),
        ("v", "a", 1, false, "cannot open view: v"),
        ("w", "b", 1, false, "cannot open table without rowid: w"),
        (
            "g",
            "a",
            1,
            false,
            "cannot open table with generated columns: g",
        ),
        ("t", "zz", 1, false, "no such column: \"zz\""),
        ("t", "a", 9, false, "no such rowid: 9"),
        ("t", "c", 1, false, "cannot open value of type null"),
        ("t", "a", 2, false, "cannot open value of type integer"),
        ("t", "b", 2, false, "cannot open value of type real"),
        ("t", "b", 1, true, "cannot open indexed column for writing"),
        ("t", "rowid", 1, false, "no such column: \"rowid\""),
        ("t", "b", 1, false, "ok"),
        ("t", "d", 2, true, "ok"),
    ] {
        let got = open_err(&c, table, col, row, w);
        // graphite prefixes generic errors with "error: "; compare the message.
        assert_eq!(
            got.trim_start_matches("error: "),
            msg,
            "{table}.{col}#{row}"
        );
    }
}

#[test]
fn read_write_and_bounds() {
    let mut c = setup();
    let mut b = Blob::open(&c, "main", "t", "a", 1, true).unwrap();
    assert_eq!(b.len(), 4);
    let mut buf = [0u8; 4];
    b.read_at(&c, &mut buf, 0).unwrap();
    assert_eq!(buf, [1, 2, 3, 4]);
    let mut two = [0u8; 2];
    b.read_at(&c, &mut two, 2).unwrap();
    assert_eq!(two, [3, 4]);
    // Out of range (no resizing, ever).
    assert!(b.read_at(&c, &mut buf, 1).is_err());
    assert!(b.write_at(&mut c, b"xyz", 2).is_err());
    b.write_at(&mut c, b"\xaa\xbb", 1).unwrap();
    assert_eq!(
        c.query("SELECT hex(a), typeof(a) FROM t WHERE rowid = 1")
            .unwrap()
            .rows[0],
        [Value::Text("01AABB04".into()), Value::Text("blob".into())]
    );
    // A text value is addressed by its bytes and stays text.
    let mut t = Blob::open(&c, "main", "t", "d", 1, true).unwrap();
    assert_eq!(t.len(), 5);
    t.write_at(&mut c, b"J", 0).unwrap();
    assert_eq!(
        c.query("SELECT d, typeof(d) FROM t WHERE rowid = 1")
            .unwrap()
            .rows[0],
        [Value::Text("Jello".into()), Value::Text("text".into())]
    );
    // Writing through a read-only handle.
    let mut ro = Blob::open(&c, "main", "t", "a", 1, false).unwrap();
    assert_eq!(
        ro.write_at(&mut c, b"q", 0).unwrap_err().to_string(),
        "error: attempt to write a readonly database"
    );
    // An empty value opens with length 0.
    let e = Blob::open(&c, "main", "t", "d", 2, false).unwrap();
    assert_eq!(e.len(), 0);
    e.close().unwrap();
}

#[test]
fn row_changes_expire_the_handle_until_reopen() {
    let mut c = setup();
    c.execute("INSERT INTO t VALUES(x'0a0b', NULL, NULL, 'second')")
        .unwrap();
    let mut b = Blob::open(&c, "main", "t", "a", 1, false).unwrap();
    let mut buf = [0u8; 2];
    // An unrelated row changing leaves the handle alone.
    c.execute("UPDATE t SET c = 1 WHERE rowid = 3").unwrap();
    b.read_at(&c, &mut buf, 0).unwrap();
    // Any change to the row (even another column) expires it: SQLITE_ABORT.
    c.execute("UPDATE t SET c = 2 WHERE rowid = 1").unwrap();
    let err = b.read_at(&c, &mut buf, 0).unwrap_err();
    assert_eq!(err, Error::Abort("query aborted".into()));
    assert_eq!(err.code(), 4);
    assert_eq!(b.len(), 0);
    // reopen() moves (and revives) the handle.
    b.reopen(&c, 3).unwrap();
    assert_eq!(b.len(), 2);
    b.read_at(&c, &mut buf, 0).unwrap();
    assert_eq!(buf, [0x0a, 0x0b]);
    assert_eq!(b.rowid(), 3);
    // reopen() onto an unusable row fails and leaves the handle aborted.
    assert_eq!(
        b.reopen(&c, 2).unwrap_err().to_string(),
        "error: cannot open value of type integer"
    );
    assert!(matches!(b.read_at(&c, &mut buf, 0), Err(Error::Abort(_))));
    b.reopen(&c, 1).unwrap();
    // DELETE and DROP TABLE expire it too.
    c.execute("DELETE FROM t WHERE rowid = 1").unwrap();
    assert!(matches!(b.read_at(&c, &mut buf, 0), Err(Error::Abort(_))));
    b.reopen(&c, 3).unwrap();
    c.execute("DROP VIEW v").unwrap();
    c.execute("DROP TABLE t").unwrap();
    assert!(matches!(b.read_at(&c, &mut buf, 0), Err(Error::Abort(_))));
    // A handle is bound to its own connection.
    let other = setup();
    let b2 = Blob::open(&other, "main", "t", "a", 1, false).unwrap();
    assert!(b2.read_at(&c, &mut buf, 0).is_err());
}

#[test]
fn writes_join_an_open_transaction() {
    let mut c = setup();
    let mut b = Blob::open(&c, "main", "t", "a", 1, true).unwrap();
    c.execute("BEGIN").unwrap();
    b.write_at(&mut c, b"\xff", 0).unwrap();
    assert_eq!(
        c.query("SELECT hex(a) FROM t WHERE rowid = 1")
            .unwrap()
            .rows[0][0],
        Value::Text("FF020304".into())
    );
    c.execute("ROLLBACK").unwrap();
    assert_eq!(
        c.query("SELECT hex(a) FROM t WHERE rowid = 1")
            .unwrap()
            .rows[0][0],
        Value::Text("01020304".into())
    );
    // ROLLBACK trips the writable handle, as in SQLite.
    let mut buf = [0u8; 1];
    assert_eq!(
        b.read_at(&c, &mut buf, 0).unwrap_err(),
        Error::Abort("abort due to ROLLBACK".into())
    );
    // A read-only handle survives a rollback that left its row alone.
    let ro = Blob::open(&c, "main", "t", "a", 1, false).unwrap();
    c.execute("BEGIN").unwrap();
    c.execute("INSERT INTO t VALUES(1, 2, 3, 4)").unwrap();
    c.execute("ROLLBACK").unwrap();
    ro.read_at(&c, &mut buf, 0).unwrap();
    assert_eq!(buf, [1]);
}

fn tmp_db(tag: &str) -> String {
    let p = std::env::temp_dir().join(format!("g29blob_{tag}_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&p);
    let _ = std::fs::remove_file(format!("{}-journal", p.display()));
    p.to_str().unwrap().to_string()
}

/// SQLite keeps the write transaction of a writable handle open until the
/// handle is closed: in autocommit mode neither the blob's writes nor other
/// statements run meanwhile are committed before then.
#[test]
fn autocommit_writes_commit_when_the_handle_closes() {
    let path = tmp_db("ac");
    let mut a = Connection::create(&path).unwrap();
    a.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(x'01020304');")
        .unwrap();
    let b = Connection::open(&path).unwrap();
    let hex = |c: &Connection| c.query("SELECT hex(x), count(*) FROM t").unwrap().rows[0].clone();
    let mut h = Blob::open(&a, "main", "t", "x", 1, true).unwrap();
    assert!(a.is_autocommit());
    h.write_at(&mut a, b"\xab", 0).unwrap();
    // The writer sees its own change; another connection does not.
    assert_eq!(
        a.query("SELECT hex(x) FROM t").unwrap().rows[0][0],
        Value::Text("AB020304".into())
    );
    assert_eq!(hex(&b)[0], Value::Text("01020304".into()));
    // An autocommit statement run meanwhile is not committed either.
    a.execute("INSERT INTO t VALUES(2)").unwrap();
    assert_eq!(hex(&b)[1], Value::Integer(1));
    // COMMIT / SAVEPOINT are refused while the writable handle is open.
    a.execute("BEGIN").unwrap();
    assert_eq!(
        a.execute("COMMIT").unwrap_err().to_string(),
        "error: cannot commit transaction - SQL statements in progress"
    );
    assert_eq!(
        a.execute("SAVEPOINT s").unwrap_err().to_string(),
        "error: cannot open savepoint - SQL statements in progress"
    );
    h.finish(&mut a).unwrap();
    // Closing the handle does not end the explicit transaction.
    assert!(!a.is_autocommit());
    assert_eq!(hex(&b)[1], Value::Integer(1));
    a.execute("COMMIT").unwrap();
    assert_eq!(hex(&b), [Value::Text("AB020304".into()), Value::Integer(2)]);

    // A dropped handle commits at the connection's next statement.
    let mut h = Blob::open(&a, "main", "t", "x", 1, true).unwrap();
    h.write_at(&mut a, b"\xcd", 0).unwrap();
    drop(h);
    assert_eq!(hex(&b)[0], Value::Text("AB020304".into()));
    a.execute("SELECT 1").ok();
    a.execute("PRAGMA user_version").unwrap();
    assert_eq!(hex(&b)[0], Value::Text("CD020304".into()));
    drop(a);
    drop(b);
    if let Ok(out) = Command::new("sqlite3")
        .arg(&path)
        .arg("PRAGMA integrity_check; SELECT hex(x) FROM t;")
        .output()
    {
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\nCD020304\n32\n");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn attached_and_temp_databases() {
    let path = tmp_db("att");
    let mut c = Connection::open_memory().unwrap();
    c.execute(&format!("ATTACH '{path}' AS aux")).unwrap();
    c.execute_batch(
        "CREATE TABLE aux.t(x, y); INSERT INTO aux.t VALUES(x'0102', 'aux');
         CREATE INDEX aux.ty ON t(y);
         CREATE TEMP TABLE tt(x); INSERT INTO tt VALUES(x'0909');
         CREATE TABLE t(x); INSERT INTO t VALUES(x'0505');",
    )
    .unwrap();
    // Explicit schema names.
    let mut h = Blob::open(&c, "aux", "t", "x", 1, true).unwrap();
    assert_eq!(h.database(), "aux");
    h.write_at(&mut c, b"\xff", 1).unwrap();
    h.finish(&mut c).unwrap();
    assert_eq!(
        c.query("SELECT hex(x) FROM aux.t").unwrap().rows[0][0],
        Value::Text("01FF".into())
    );
    assert_eq!(
        Blob::open(&c, "aux", "t", "y", 1, true)
            .unwrap_err()
            .to_string(),
        "error: cannot open indexed column for writing"
    );
    let mut t = Blob::open(&c, "temp", "tt", "x", 1, true).unwrap();
    t.write_at(&mut c, b"\x08", 0).unwrap();
    t.finish(&mut c).unwrap();
    assert_eq!(
        c.query("SELECT hex(x) FROM temp.tt").unwrap().rows[0][0],
        Value::Text("0809".into())
    );
    // An empty schema name searches temp, main, then attached databases.
    let mut buf = [0u8; 2];
    let any = Blob::open(&c, "", "t", "x", 1, false).unwrap();
    assert_eq!(any.database(), "main");
    any.read_at(&c, &mut buf, 0).unwrap();
    assert_eq!(buf, [5, 5]);
    assert_eq!(
        Blob::open(&c, "", "nope", "x", 1, false)
            .unwrap_err()
            .to_string(),
        "error: no such table: nope"
    );
    assert_eq!(
        Blob::open(&c, "zz", "t", "x", 1, false)
            .unwrap_err()
            .to_string(),
        "error: no such table: zz.t"
    );
    // Detaching the database expires a handle on it.
    let h = Blob::open(&c, "aux", "t", "x", 1, false).unwrap();
    c.execute("DETACH aux").unwrap();
    assert!(matches!(h.read_at(&c, &mut buf, 0), Err(Error::Abort(_))));
    drop(c);
    if let Ok(out) = Command::new("sqlite3")
        .arg(&path)
        .arg("PRAGMA integrity_check; SELECT hex(x) FROM t;")
        .output()
    {
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n01FF\n");
    }
    let _ = std::fs::remove_file(&path);
}

#[test]
fn large_overflow_value_on_disk_passes_integrity_check() {
    let path = std::env::temp_dir().join(format!("g29blob_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_file(format!("{}-journal", path.display()));
    let mut c = Connection::create(path.to_str().unwrap()).unwrap();
    c.execute("CREATE TABLE f(id INTEGER PRIMARY KEY, data BLOB, tag TEXT)")
        .unwrap();
    c.execute("INSERT INTO f VALUES(7, zeroblob(20000), 'x')")
        .unwrap();
    let mut b = Blob::open(&c, "main", "f", "data", 7, true).unwrap();
    assert_eq!(b.len(), 20000);
    let chunk: Vec<u8> = (0..=255u8).cycle().take(5000).collect();
    for off in (0..20000).step_by(5000) {
        b.write_at(&mut c, &chunk, off).unwrap();
    }
    let mut back = vec![0u8; 20000];
    b.read_at(&c, &mut back, 0).unwrap();
    assert_eq!(&back[15000..], &chunk[..]);
    b.close().unwrap();
    drop(c);
    if let Ok(out) = Command::new("sqlite3")
        .arg(&path)
        .arg("PRAGMA integrity_check; SELECT length(data), hex(substr(data, 5001, 3)), tag FROM f;")
        .output()
    {
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n20000|000102|x\n");
    }
    let _ = std::fs::remove_file(&path);
}
