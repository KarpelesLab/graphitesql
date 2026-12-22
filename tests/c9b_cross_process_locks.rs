//! C9b — cross-process file locks: SQLite's byte-range lock protocol.
//!
//! The `StdVfs` drives one process-wide set of OS byte-range locks off its
//! per-path aggregate lock state (`src/vfs/std_file.rs`, `src/vfs/range_lock.rs`),
//! on the bytes sqlite3 locks: the `PENDING` byte (`0x40000000`), the `RESERVED`
//! byte after it and the 510-byte `SHARED` range after that.
//!
//! This test holds those locks in the test process itself — on its own open
//! file description, so it stands in for another process — and spawns real
//! `graphitesql` child processes, asserting they see `SQLITE_BUSY` ("database is
//! locked") exactly when SQLite would. (`tests/sqlite3_lock_interop.rs` does the
//! same against the sqlite3 CLI.)

#![cfg(all(feature = "std", any(unix, windows)))]

use oscall::fs::LockKind;
use std::fs::File;
use std::process::Command;

const PENDING: u64 = 0x4000_0000;
const RESERVED: u64 = PENDING + 1;
const SHARED_FIRST: u64 = PENDING + 2;
const SHARED_SIZE: u64 = 510;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_graphitesql")
}

fn temp_path(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!("graphitesql-c9b-{}-{name}", std::process::id()));
    p.to_string_lossy().into_owned()
}

/// Run one SQL string through a fresh `graphitesql` process; return
/// `(success, combined stdout+stderr)`.
fn run(db: &str, sql: &str) -> (bool, String) {
    let out = Command::new(bin()).arg(db).arg(sql).output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), s)
}

fn cleanup(db: &str) {
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{db}{suffix}"));
    }
}

fn is_locked(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("locked") || m.contains("busy")
}

fn setup(name: &str) -> String {
    let db = temp_path(name);
    cleanup(&db);
    let (ok, _) = run(&db, "CREATE TABLE t(a); INSERT INTO t VALUES(1)");
    assert!(ok, "setup failed");
    db
}

/// A foreign lock holder: its own open file description of `db`.
fn holder(db: &str) -> File {
    File::options().read(true).write(true).open(db).unwrap()
}

/// SQLite's SHARED lock, as `unixLock` takes it.
fn shared(f: &File) {
    oscall::fs::lock_range(f, SHARED_FIRST, SHARED_SIZE, LockKind::Shared).unwrap();
}

/// SQLite's RESERVED lock (on top of SHARED).
fn reserved(f: &File) {
    shared(f);
    oscall::fs::lock_range(f, RESERVED, 1, LockKind::Exclusive).unwrap();
}

/// SQLite's PENDING lock (on top of RESERVED).
fn pending(f: &File) {
    reserved(f);
    oscall::fs::lock_range(f, PENDING, 1, LockKind::Exclusive).unwrap();
}

/// SQLite's EXCLUSIVE lock.
fn exclusive(f: &File) {
    pending(f);
    oscall::fs::unlock_range(f, SHARED_FIRST, SHARED_SIZE).unwrap();
    oscall::fs::lock_range(f, SHARED_FIRST, SHARED_SIZE, LockKind::Exclusive).unwrap();
}

fn count(db: &str) -> String {
    let (ok, msg) = run(db, "SELECT count(*) FROM t");
    assert!(ok, "count failed: {msg}");
    msg.trim().to_string()
}

#[test]
fn foreign_exclusive_lock_blocks_a_writer() {
    let db = setup("exwrite");
    let f = holder(&db);
    exclusive(&f);
    let (ok, msg) = run(&db, "INSERT INTO t VALUES(2)");
    assert!(
        !ok && is_locked(&msg),
        "expected a locked error, got: {msg}"
    );
    // Closing the holder's description releases its locks.
    drop(f);
    let (ok, msg) = run(&db, "INSERT INTO t VALUES(2)");
    assert!(ok, "write must succeed once the lock is released: {msg}");
    assert_eq!(count(&db), "2");
    cleanup(&db);
}

#[test]
fn foreign_shared_lock_blocks_a_commit_but_not_a_reader() {
    let db = setup("shwrite");
    let f = holder(&db);
    shared(&f);
    // The writer gets RESERVED, but its commit cannot have EXCLUSIVE.
    let (ok, msg) = run(&db, "INSERT INTO t VALUES(2)");
    assert!(
        !ok && is_locked(&msg),
        "expected a locked error, got: {msg}"
    );
    // A concurrent reader coexists with the foreign shared lock.
    assert_eq!(count(&db), "1");
    drop(f);
    cleanup(&db);
}

#[test]
fn foreign_reserved_lock_lets_readers_in_but_no_writer() {
    let db = setup("reserved");
    let f = holder(&db);
    reserved(&f);
    // Readers are not blocked by a writer that has only RESERVED.
    assert_eq!(count(&db), "1");
    let (ok, msg) = run(&db, "BEGIN; SELECT count(*) FROM t; COMMIT");
    assert!(ok && msg.trim() == "1", "explicit read txn: {msg}");
    // A second writer is refused.
    let (ok, msg) = run(&db, "BEGIN IMMEDIATE");
    assert!(
        !ok && is_locked(&msg),
        "expected a locked error, got: {msg}"
    );
    let (ok, msg) = run(&db, "INSERT INTO t VALUES(2)");
    assert!(
        !ok && is_locked(&msg),
        "expected a locked error, got: {msg}"
    );
    drop(f);
    let (ok, msg) = run(&db, "INSERT INTO t VALUES(2)");
    assert!(ok, "{msg}");
    cleanup(&db);
}

#[test]
fn foreign_pending_lock_shuts_out_new_readers() {
    let db = setup("pending");
    // Open first: the CLI's open reads the schema.
    let f = holder(&db);
    pending(&f);
    let (ok, msg) = run(&db, "SELECT count(*) FROM t");
    assert!(
        !ok && is_locked(&msg),
        "expected a locked error, got: {msg}"
    );
    drop(f);
    assert_eq!(count(&db), "1");
    cleanup(&db);
}

#[test]
fn foreign_exclusive_lock_blocks_an_autocommit_reader() {
    let db = setup("acread");
    let f = holder(&db);
    exclusive(&f);
    let (ok, msg) = run(&db, "SELECT count(*) FROM t");
    assert!(
        !ok && is_locked(&msg),
        "an autocommit read must be blocked by a foreign exclusive lock, got ok={ok} msg={msg}"
    );
    drop(f);
    assert_eq!(count(&db), "1");
    cleanup(&db);
}

#[test]
fn foreign_exclusive_lock_blocks_an_explicit_read_transaction() {
    let db = setup("exread");
    let f = holder(&db);
    exclusive(&f);
    let (_, msg) = run(&db, "BEGIN; SELECT count(*) FROM t; COMMIT");
    assert!(
        is_locked(&msg),
        "an explicit read txn must be blocked by a foreign exclusive lock, got: {msg}"
    );
    drop(f);
    cleanup(&db);
}

#[test]
fn graphitesql_takes_the_protocol_bytes() {
    // The other direction: while a graphitesql process holds a write
    // transaction, the RESERVED byte is taken (a foreign writer is refused)
    // and the SHARED range is only read-locked (a foreign reader gets in).
    let db = setup("ownbytes");
    let mut child = Command::new(bin())
        .arg(&db)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    use std::io::{BufRead, BufReader, Write};
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    writeln!(
        stdin,
        "BEGIN IMMEDIATE;\nINSERT INTO t VALUES(2);\nSELECT 'ready';"
    )
    .unwrap();
    stdin.flush().unwrap();
    let mut line = String::new();
    while !line.contains("ready") {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "child exited");
    }
    let f = File::options().read(true).write(true).open(&db).unwrap();
    assert!(!oscall::fs::try_lock_range(&f, RESERVED, 1, LockKind::Exclusive).unwrap());
    assert!(oscall::fs::try_lock_range(&f, SHARED_FIRST, SHARED_SIZE, LockKind::Shared).unwrap());
    assert!(!oscall::fs::try_lock_range(&f, SHARED_FIRST, 1, LockKind::Exclusive).unwrap());
    oscall::fs::unlock_range(&f, SHARED_FIRST, SHARED_SIZE).unwrap();
    writeln!(stdin, "COMMIT;").unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success());
    // All released.
    assert!(oscall::fs::try_lock_range(&f, PENDING, 512, LockKind::Exclusive).unwrap());
    drop(f);
    assert_eq!(count(&db), "2");
    cleanup(&db);
}
