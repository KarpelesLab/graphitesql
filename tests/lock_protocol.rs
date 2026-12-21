//! SQLite's transaction lock protocol, as seen through two connections to one
//! file (`lockBtree` / `sqlite3BtreeBeginTrans` / `pager_wait_on_lock`):
//!
//! * `BEGIN IMMEDIATE` takes the write lock at once — waiting for it through
//!   the busy handler — so the statements of the transaction never fail BUSY;
//! * `BEGIN EXCLUSIVE` also shuts new readers out (rollback-journal mode);
//! * a reader that tries to upgrade while another connection holds the write
//!   lock gets BUSY at once, busy handler or not: the writer may be waiting for
//!   that reader to finish, so waiting could only deadlock;
//! * `COMMIT` waits, through the busy handler, for open readers to finish.
//!
//! Connections live on separate threads where one has to wait for another
//! (a `Connection` is not `Send`, so each thread opens its own).

#![cfg(feature = "std")]

use graphitesql::{Connection, Error, Value};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A fresh database file with `t(x)`, removed (with its companions) on drop.
struct TempDb(String);

impl TempDb {
    fn new(tag: &str) -> TempDb {
        let dir = std::env::temp_dir().join(format!("gsql-lockproto-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("{tag}.db")).to_string_lossy().into_owned();
        let db = TempDb(path);
        db.cleanup();
        let mut c = Connection::create(&db.0).unwrap();
        c.execute("CREATE TABLE t(x)").unwrap();
        c.execute("INSERT INTO t VALUES (1)").unwrap();
        db
    }

    fn open(&self) -> Connection {
        Connection::open(&self.0).unwrap()
    }

    fn cleanup(&self) {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0));
        }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn count(c: &Connection) -> i64 {
    match c.query("SELECT count(*) FROM t").unwrap().rows[0][0] {
        Value::Integer(n) => n,
        ref v => panic!("count: {v:?}"),
    }
}

#[test]
fn begin_immediate_takes_the_write_lock_up_front() {
    let db = TempDb::new("immediate");
    let mut a = db.open();
    let mut b = db.open();
    a.execute("BEGIN IMMEDIATE").unwrap();
    // No busy handler on B: the write lock A already holds is refused at once,
    // both for B's own BEGIN IMMEDIATE and for an autocommit write.
    assert!(matches!(b.execute("BEGIN IMMEDIATE"), Err(Error::Busy)));
    assert!(matches!(
        b.execute("INSERT INTO t VALUES (2)"),
        Err(Error::Busy)
    ));
    // A refused BEGIN does not leave B inside a transaction.
    assert!(matches!(
        b.execute("COMMIT"),
        Err(Error::Error(m)) if m.contains("no transaction is active")
    ));
    // A's statements never meet BUSY: the lock is already theirs.
    a.execute("INSERT INTO t VALUES (2)").unwrap();
    a.execute("UPDATE t SET x = x + 10").unwrap();
    a.execute("COMMIT").unwrap();
    b.execute("BEGIN IMMEDIATE").unwrap();
    b.execute("INSERT INTO t VALUES (3)").unwrap();
    b.execute("COMMIT").unwrap();
    assert_eq!(count(&a), 3);
}

#[test]
fn begin_immediate_waits_for_the_writer_through_the_busy_handler() {
    let db = TempDb::new("immediate-wait");
    let path = db.0.clone();
    let (locked_tx, locked_rx) = mpsc::channel();
    let writer = std::thread::spawn(move || {
        let mut a = Connection::open(&path).unwrap();
        a.execute("BEGIN IMMEDIATE").unwrap();
        a.execute("INSERT INTO t VALUES (2)").unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        a.execute("COMMIT").unwrap();
    });
    locked_rx.recv().unwrap();
    let mut b = db.open();
    b.execute("PRAGMA busy_timeout=10000").unwrap();
    let start = Instant::now();
    b.execute("BEGIN IMMEDIATE").unwrap();
    assert!(
        start.elapsed() >= Duration::from_millis(100),
        "BEGIN IMMEDIATE did not wait for the open write transaction"
    );
    // The waiting writer sees the committed row, and its own writes go through.
    assert_eq!(count(&b), 2);
    b.execute("INSERT INTO t VALUES (3)").unwrap();
    b.execute("COMMIT").unwrap();
    writer.join().unwrap();
    assert_eq!(count(&b), 3);
}

#[test]
fn upgrading_a_read_transaction_is_busy_at_once_while_another_writes() {
    // The deadlock case: B holds SHARED (an open read transaction) and wants
    // RESERVED while A holds RESERVED (and will want B gone to commit). SQLite
    // does not run the busy handler here — B gets BUSY immediately.
    let db = TempDb::new("deadlock");
    let mut a = db.open();
    let mut b = db.open();
    b.execute("PRAGMA busy_timeout=5000").unwrap();
    b.execute("BEGIN").unwrap();
    assert_eq!(count(&b), 1); // B now holds SHARED
    a.execute("BEGIN IMMEDIATE").unwrap();
    let start = Instant::now();
    assert!(matches!(
        b.execute("INSERT INTO t VALUES (2)"),
        Err(Error::Busy)
    ));
    assert!(
        start.elapsed() < Duration::from_millis(1000),
        "the upgrade waited on the busy handler instead of failing at once"
    );
    // B's read transaction is intact and still usable; ending it lets A commit.
    assert_eq!(count(&b), 1);
    b.execute("ROLLBACK").unwrap();
    a.execute("INSERT INTO t VALUES (2)").unwrap();
    a.execute("COMMIT").unwrap();
    assert_eq!(count(&b), 2);
}

#[test]
fn commit_waits_for_readers_through_the_busy_handler() {
    let db = TempDb::new("commit-wait");
    let path = db.0.clone();
    let (reading_tx, reading_rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut r = Connection::open(&path).unwrap();
        r.execute("BEGIN").unwrap();
        assert_eq!(count(&r), 1); // holds SHARED
        reading_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        // Repeatable read: the writer cannot have committed under us.
        assert_eq!(count(&r), 1);
        r.execute("COMMIT").unwrap();
    });
    reading_rx.recv().unwrap();
    let mut a = db.open();
    a.execute("PRAGMA busy_timeout=10000").unwrap();
    a.execute("BEGIN IMMEDIATE").unwrap();
    a.execute("INSERT INTO t VALUES (2)").unwrap();
    let start = Instant::now();
    a.execute("COMMIT").unwrap();
    assert!(
        start.elapsed() >= Duration::from_millis(100),
        "COMMIT did not wait for the open reader"
    );
    reader.join().unwrap();
    assert_eq!(count(&a), 2);
}

#[test]
fn commit_without_busy_handler_is_busy_and_can_be_retried() {
    let db = TempDb::new("commit-retry");
    let mut a = db.open();
    let mut r = db.open();
    r.execute("BEGIN").unwrap();
    assert_eq!(count(&r), 1);
    a.execute("BEGIN IMMEDIATE").unwrap();
    a.execute("INSERT INTO t VALUES (2)").unwrap();
    // The reader blocks the commit: BUSY, but the transaction stays open...
    assert!(matches!(a.execute("COMMIT"), Err(Error::Busy)));
    r.execute("COMMIT").unwrap();
    // ...and simply committing again succeeds once the reader is gone.
    a.execute("COMMIT").unwrap();
    assert_eq!(count(&r), 2);
}

#[test]
fn begin_exclusive_shuts_out_new_readers() {
    let db = TempDb::new("exclusive");
    let mut a = db.open();
    let b = db.open();
    a.execute("BEGIN EXCLUSIVE").unwrap();
    assert!(matches!(
        b.query("SELECT count(*) FROM t"),
        Err(Error::Busy)
    ));
    a.execute("COMMIT").unwrap();
    assert_eq!(count(&b), 1);
}

#[test]
fn sqlite3_agrees_on_the_file_after_locked_transactions() {
    // Differential: the file written through the paths above is one stock
    // sqlite3 reads cleanly.
    let db = TempDb::new("differential");
    let mut a = db.open();
    a.execute("BEGIN IMMEDIATE").unwrap();
    a.execute("INSERT INTO t VALUES (2)").unwrap();
    a.execute("COMMIT").unwrap();
    a.execute("BEGIN EXCLUSIVE").unwrap();
    a.execute("INSERT INTO t VALUES (3)").unwrap();
    a.execute("COMMIT").unwrap();
    drop(a);
    let Ok(out) = std::process::Command::new("sqlite3")
        .arg(&db.0)
        .arg("PRAGMA integrity_check; SELECT group_concat(x) FROM t;")
        .output()
    else {
        return; // no sqlite3 on PATH
    };
    assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n1,2,3\n");
}
