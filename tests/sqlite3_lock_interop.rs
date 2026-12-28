//! graphitesql and sqlite3 **processes** on one database (rollback-journal
//! mode) coordinate through SQLite's byte-range lock protocol exactly as two
//! sqlite3 processes do:
//!
//! * a writer holding `RESERVED` lets the other side's readers in, and
//!   refuses its writers (`database is locked`);
//! * a writer holding `PENDING` (a commit waiting for readers) shuts out new
//!   readers;
//! * `EXCLUSIVE` keeps everyone out;
//! * a rollback journal next to a live `RESERVED` holder is not hot;
//! * a writer killed mid-transaction leaves a hot journal the other side
//!   rolls back.
//!
//! Each side is a long-lived CLI process driven over its stdin (the
//! `graphitesql` CLI or the `sqlite3` 3.55 CLI on `PATH`), plus — where one
//! side has to hold a read transaction while the other acts — a `Connection`
//! in this test process.

#![cfg(all(feature = "std", unix))]

use graphitesql::{Connection, Error, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Whether a sqlite3 CLI is on `PATH`. With `GRAPHITESQL_REQUIRE_SQLITE3`
/// set (as the macOS CI job does) a missing one fails the test instead of
/// skipping it, so the job cannot pass without having run anything.
fn sqlite3_available() -> bool {
    let found = Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3."));
    assert!(
        found || std::env::var_os("GRAPHITESQL_REQUIRE_SQLITE3").is_none(),
        "GRAPHITESQL_REQUIRE_SQLITE3 is set but no sqlite3 CLI is on PATH"
    );
    found
}

fn gsql_bin() -> &'static str {
    env!("CARGO_BIN_EXE_graphitesql")
}

/// A scratch directory, removed on drop.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("gsql-interop-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }

    fn db(&self) -> String {
        self.0.join("t.db").to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Which CLI a [`Cli`] runs.
#[derive(Clone, Copy, Debug)]
enum Side {
    Gsql,
    Sqlite,
}

impl Side {
    fn program(self) -> &'static str {
        match self {
            Side::Gsql => gsql_bin(),
            Side::Sqlite => "sqlite3",
        }
    }

    fn other(self) -> Side {
        match self {
            Side::Gsql => Side::Sqlite,
            Side::Sqlite => Side::Gsql,
        }
    }
}

/// A CLI process fed SQL over its stdin, one batch at a time.
struct Cli {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    errors: Arc<Mutex<String>>,
    seq: u32,
}

impl Cli {
    fn spawn(side: Side, db: &str) -> Cli {
        let mut child = Command::new(side.program())
            .arg(db)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let out = child.stdout.take().unwrap();
        let mut err = child.stderr.take().unwrap();
        let (tx, lines) = channel();
        std::thread::spawn(move || {
            for l in BufReader::new(out).lines() {
                let Ok(l) = l else { break };
                if tx.send(l).is_err() {
                    break;
                }
            }
        });
        let errors = Arc::new(Mutex::new(String::new()));
        let e2 = Arc::clone(&errors);
        std::thread::spawn(move || {
            let mut buf = [0u8; 512];
            while let Ok(n) = err.read(&mut buf) {
                if n == 0 {
                    break;
                }
                e2.lock()
                    .unwrap()
                    .push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        });
        Cli {
            child,
            stdin,
            lines,
            errors,
            seq: 0,
        }
    }

    /// Run `sql`, wait for it to finish, and return `(stdout lines, stderr)`.
    fn run(&mut self, sql: &str) -> (Vec<String>, String) {
        self.seq += 1;
        let marker = format!("done-{}", self.seq);
        let stdin = self.stdin.as_mut().unwrap();
        // A dot-command, so the marker prints even while the database is
        // locked (any SQL statement would need the schema).
        writeln!(stdin, "{sql}\n.print {marker}").unwrap();
        stdin.flush().unwrap();
        let mut out = Vec::new();
        loop {
            let l = self
                .lines
                .recv_timeout(Duration::from_secs(30))
                .expect("CLI did not answer");
            if l == marker {
                break;
            }
            out.push(l);
        }
        // stderr is a separate pipe: let it catch up.
        std::thread::sleep(Duration::from_millis(50));
        let err = std::mem::take(&mut *self.errors.lock().unwrap());
        (out, err)
    }

    /// `run`, which must succeed.
    fn ok(&mut self, sql: &str) -> Vec<String> {
        let (out, err) = self.run(sql);
        assert!(err.is_empty(), "{sql}: unexpected error: {err}");
        out
    }

    /// `run`, which must fail with "database is locked".
    fn locked(&mut self, sql: &str) {
        let (_, err) = self.run(sql);
        assert!(
            err.contains("locked") || err.contains("busy"),
            "{sql}: expected `database is locked`, got: {err:?}"
        );
    }

    fn kill(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn quit(mut self) {
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

fn setup(s: &Scratch) -> String {
    let db = s.db();
    let mut c = Connection::create(&db).unwrap();
    c.execute("CREATE TABLE t(x)").unwrap();
    c.execute("INSERT INTO t VALUES (1)").unwrap();
    db
}

/// `SELECT count(*)` through a fresh CLI process of `side`.
fn count_via(side: Side, db: &str) -> Result<String, String> {
    let out = Command::new(side.program())
        .arg(db)
        .arg("SELECT count(*) FROM t;")
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    if err.is_empty() && out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        Err(err)
    }
}

fn integrity(db: &str) -> String {
    let out = Command::new("sqlite3")
        .arg(db)
        .arg("PRAGMA integrity_check;")
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The bytes of SQLite's lock protocol (`os.h`).
const PENDING_BYTE: u64 = 0x4000_0000;
const RESERVED_BYTE: u64 = PENDING_BYTE + 1;
const SHARED_FIRST: u64 = PENDING_BYTE + 2;
const SHARED_SIZE: u64 = 510;

/// Whether an open-file-description lock (what graphitesql takes through
/// `oscall`) on `len` bytes at `off` of `f` can be had, of `kind`; let go at
/// once if it can.
fn ofd_free(f: &std::fs::File, off: u64, len: u64, kind: oscall::fs::LockKind) -> bool {
    let free = oscall::fs::try_lock_range(f, off, len, kind).unwrap();
    if free {
        oscall::fs::unlock_range(f, off, len).unwrap();
    }
    free
}

/// What the whole interop rests on: the open-file-description locks
/// graphitesql takes (`F_OFD_SETLK`, on Linux and macOS) and the POSIX
/// record locks sqlite3's unix VFS takes (`F_SETLK`) on the same bytes
/// conflict, both ways, byte by byte — as Linux documents, and as macOS does
/// by keeping both kinds of lock in the one list it has per file. Checked
/// here at the level of the locks themselves, so a platform where they do
/// not meet fails with a message that says so rather than with a confusing
/// protocol test.
#[test]
fn ofd_locks_and_sqlite3_record_locks_conflict() {
    use oscall::fs::LockKind::{Exclusive, Shared};
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("ofd-posix");
    let db = setup(&s);
    let f = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&db)
        .unwrap();
    let mut w = Cli::spawn(Side::Sqlite, &db);

    // sqlite3's locks stop ours. RESERVED (with SHARED under it):
    w.ok("BEGIN IMMEDIATE; INSERT INTO t VALUES (2);");
    assert!(
        !ofd_free(&f, RESERVED_BYTE, 1, Exclusive),
        "sqlite3's RESERVED record lock does not stop an OFD lock on the byte: \
         OFD and POSIX locks do not conflict on this platform"
    );
    assert!(
        !ofd_free(&f, SHARED_FIRST, SHARED_SIZE, Exclusive),
        "sqlite3's SHARED read lock does not stop an exclusive OFD lock"
    );
    assert!(ofd_free(&f, SHARED_FIRST, SHARED_SIZE, Shared));
    assert!(ofd_free(&f, PENDING_BYTE, 1, Exclusive));
    w.ok("COMMIT;");
    // ...EXCLUSIVE (with PENDING):
    w.ok("BEGIN EXCLUSIVE; INSERT INTO t VALUES (3);");
    assert!(
        !ofd_free(&f, SHARED_FIRST, SHARED_SIZE, Shared),
        "sqlite3's EXCLUSIVE record lock does not stop an OFD read lock"
    );
    assert!(!ofd_free(&f, PENDING_BYTE, 1, Shared));
    w.ok("COMMIT;");
    // ...and nothing once it is done.
    assert!(ofd_free(&f, PENDING_BYTE, 1, Exclusive));
    assert!(ofd_free(&f, RESERVED_BYTE, 1, Exclusive));
    assert!(ofd_free(&f, SHARED_FIRST, SHARED_SIZE, Exclusive));

    // Ours stop sqlite3's. A read lock on the SHARED range lets it read and
    // take RESERVED, but not commit:
    assert!(oscall::fs::try_lock_range(&f, SHARED_FIRST, SHARED_SIZE, Shared).unwrap());
    assert_eq!(w.ok("SELECT count(*) FROM t;"), ["3"]);
    w.ok("BEGIN; INSERT INTO t VALUES (4);");
    w.locked("COMMIT;");
    w.ok("ROLLBACK;");
    oscall::fs::unlock_range(&f, SHARED_FIRST, SHARED_SIZE).unwrap();
    // RESERVED keeps its writers out, not its readers:
    assert!(oscall::fs::try_lock_range(&f, RESERVED_BYTE, 1, Exclusive).unwrap());
    w.locked("BEGIN IMMEDIATE;");
    assert_eq!(w.ok("SELECT count(*) FROM t;"), ["3"]);
    oscall::fs::unlock_range(&f, RESERVED_BYTE, 1).unwrap();
    // PENDING shuts its new readers out:
    assert!(oscall::fs::try_lock_range(&f, PENDING_BYTE, 1, Exclusive).unwrap());
    w.locked("SELECT count(*) FROM t;");
    oscall::fs::unlock_range(&f, PENDING_BYTE, 1).unwrap();
    // An exclusive lock on the SHARED range keeps it out altogether:
    assert!(oscall::fs::try_lock_range(&f, SHARED_FIRST, SHARED_SIZE, Exclusive).unwrap());
    w.locked("SELECT count(*) FROM t;");
    oscall::fs::unlock_range(&f, SHARED_FIRST, SHARED_SIZE).unwrap();
    assert_eq!(w.ok("SELECT count(*) FROM t;"), ["3"]);
    w.quit();
    assert_eq!(integrity(&db), "ok");
}

fn reserved_lets_readers_in(writer: Side) {
    let s = Scratch::new(&format!("reserved-{writer:?}"));
    let db = setup(&s);
    let reader = writer.other();
    let mut w = Cli::spawn(writer, &db);
    w.ok("BEGIN IMMEDIATE; INSERT INTO t VALUES (2);");
    // The other side reads (the committed state) while RESERVED is held...
    assert_eq!(count_via(reader, &db).unwrap(), "1");
    let mut r = Cli::spawn(reader, &db);
    assert_eq!(r.ok("BEGIN; SELECT count(*) FROM t;"), ["1"]);
    // ...but cannot write.
    r.locked("INSERT INTO t VALUES (3);");
    r.ok("COMMIT;");
    let mut r2 = Cli::spawn(reader, &db);
    r2.locked("BEGIN IMMEDIATE;");
    r2.quit();
    // The writer commits; the other side sees it and can write again.
    w.ok("COMMIT;");
    assert_eq!(r.ok("SELECT count(*) FROM t;"), ["2"]);
    r.ok("INSERT INTO t VALUES (3);");
    assert_eq!(w.ok("SELECT count(*) FROM t;"), ["3"]);
    w.quit();
    r.quit();
    assert_eq!(integrity(&db), "ok");
}

#[test]
fn graphitesql_reserved_lets_sqlite3_read() {
    if sqlite3_available() {
        reserved_lets_readers_in(Side::Gsql);
    }
}

#[test]
fn sqlite3_reserved_lets_graphitesql_read() {
    if sqlite3_available() {
        reserved_lets_readers_in(Side::Sqlite);
    }
}

#[test]
fn sqlite3_reserved_with_a_journal_is_not_hot() {
    // sqlite3 writes its journal as it dirties pages, under RESERVED: a
    // graphitesql reader must read the old state and leave the journal alone.
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("live-journal");
    let db = setup(&s);
    let mut w = Cli::spawn(Side::Sqlite, &db);
    w.ok(
        "BEGIN; INSERT INTO t SELECT value FROM generate_series(1, 2000); UPDATE t SET x = x + 1;",
    );
    let journal = format!("{db}-journal");
    assert!(std::fs::metadata(&journal).is_ok_and(|m| m.len() > 0));
    let c = Connection::open(&db).unwrap();
    match c.query("SELECT count(*), sum(x) FROM t").unwrap().rows[0][..] {
        [Value::Integer(1), Value::Integer(1)] => {}
        ref r => panic!("reader saw {r:?}"),
    }
    drop(c);
    assert_eq!(count_via(Side::Gsql, &db).unwrap(), "1");
    w.ok("COMMIT;");
    w.quit();
    assert_eq!(count_via(Side::Gsql, &db).unwrap(), "2001");
    assert_eq!(integrity(&db), "ok");
}

/// `writer` reaches PENDING: its COMMIT is refused while a reader in this
/// process holds a read transaction, and it keeps PENDING.
fn pending_shuts_out_new_readers(writer: Side) {
    let s = Scratch::new(&format!("pending-{writer:?}"));
    let db = setup(&s);
    let mut holder = Connection::open(&db).unwrap();
    holder.execute("BEGIN").unwrap();
    assert_eq!(
        holder.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(1)
    );
    let mut w = Cli::spawn(writer, &db);
    w.ok("BEGIN; INSERT INTO t VALUES (2);");
    w.locked("COMMIT;");
    // The writer now holds PENDING: a new reader on the other side is refused.
    let other = writer.other();
    let e = count_via(other, &db).unwrap_err();
    assert!(e.contains("locked"), "{e}");
    // The reader already in keeps reading; once it ends, the commit goes through.
    assert_eq!(
        holder.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(1)
    );
    holder.execute("COMMIT").unwrap();
    w.ok("COMMIT;");
    w.quit();
    assert_eq!(count_via(other, &db).unwrap(), "2");
    assert_eq!(integrity(&db), "ok");
}

#[test]
fn graphitesql_pending_shuts_out_sqlite3_readers() {
    if sqlite3_available() {
        pending_shuts_out_new_readers(Side::Gsql);
    }
}

#[test]
fn sqlite3_pending_shuts_out_graphitesql_readers() {
    if sqlite3_available() {
        pending_shuts_out_new_readers(Side::Sqlite);
    }
}

#[test]
fn sqlite3_reader_blocks_a_graphitesql_commit() {
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("reader-blocks");
    let db = setup(&s);
    let mut r = Cli::spawn(Side::Sqlite, &db);
    assert_eq!(r.ok("BEGIN; SELECT count(*) FROM t;"), ["1"]);
    let mut c = Connection::open(&db).unwrap();
    c.execute("BEGIN").unwrap();
    c.execute("INSERT INTO t VALUES (2)").unwrap();
    assert!(matches!(c.execute("COMMIT"), Err(Error::Busy)));
    // Repeatable read on the sqlite3 side.
    assert_eq!(r.ok("SELECT count(*) FROM t;"), ["1"]);
    r.ok("COMMIT;");
    c.execute("COMMIT").unwrap();
    assert_eq!(r.ok("SELECT count(*) FROM t;"), ["2"]);
    r.quit();
}

#[test]
fn graphitesql_waits_for_sqlite3_through_the_busy_handler() {
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("busy-wait");
    let db = setup(&s);
    let mut c = Connection::open(&db).unwrap();
    c.execute("PRAGMA busy_timeout=10000").unwrap();
    let mut w = Cli::spawn(Side::Sqlite, &db);
    w.ok("BEGIN EXCLUSIVE; INSERT INTO t VALUES (2);");
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(400));
        w.ok("COMMIT;");
        w
    });
    let start = Instant::now();
    c.execute("INSERT INTO t VALUES (3)").unwrap();
    assert!(start.elapsed() >= Duration::from_millis(200));
    t.join().unwrap().quit();
    assert_eq!(
        c.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(3)
    );
}

fn exclusive_blocks_both(writer: Side) {
    let s = Scratch::new(&format!("exclusive-{writer:?}"));
    let db = setup(&s);
    let other = writer.other();
    // The other side's long-lived process opens (and reads) first.
    let mut o = Cli::spawn(other, &db);
    assert_eq!(o.ok("SELECT count(*) FROM t;"), ["1"]);
    let mut w = Cli::spawn(writer, &db);
    w.ok("BEGIN EXCLUSIVE; INSERT INTO t VALUES (2);");
    // A fresh process is refused too, at its first statement.
    let e = count_via(other, &db).unwrap_err();
    assert!(e.contains("locked"), "{e}");
    o.locked("SELECT count(*) FROM t;");
    o.locked("INSERT INTO t VALUES (3);");
    w.ok("COMMIT;");
    o.ok("INSERT INTO t VALUES (3);");
    o.quit();
    w.quit();
    assert_eq!(count_via(other, &db).unwrap(), "3");
    assert_eq!(integrity(&db), "ok");
}

#[test]
fn graphitesql_exclusive_blocks_sqlite3() {
    if sqlite3_available() {
        exclusive_blocks_both(Side::Gsql);
    }
}

#[test]
fn sqlite3_exclusive_blocks_graphitesql() {
    if sqlite3_available() {
        exclusive_blocks_both(Side::Sqlite);
    }
}

#[test]
fn graphitesql_rolls_back_a_killed_sqlite3_writer() {
    // A small page cache makes sqlite3 spill dirty pages into the database
    // file before COMMIT: killed then, it leaves the file half-written and a
    // hot journal.
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("kill-sqlite3");
    let db = setup(&s);
    let mut c = Connection::open(&db).unwrap();
    c.execute("INSERT INTO t SELECT value FROM generate_series(1, 5000)")
        .unwrap();
    drop(c);
    let before = count_via(Side::Gsql, &db).unwrap();
    let mut w = Cli::spawn(Side::Sqlite, &db);
    w.ok("PRAGMA cache_size=5; BEGIN; UPDATE t SET x = x + 1000000; \
         INSERT INTO t SELECT value FROM generate_series(1, 5000);");
    w.kill();
    let journal = format!("{db}-journal");
    assert!(std::fs::metadata(&journal).is_ok_and(|m| m.len() > 0));
    let c = Connection::open(&db).unwrap();
    let r = c
        .query("SELECT count(*), max(x) < 1000000 FROM t; ")
        .unwrap();
    assert_eq!(
        r.rows[0],
        [Value::Integer(before.parse().unwrap()), Value::Integer(1)]
    );
    let ic = c.query("PRAGMA integrity_check").unwrap();
    assert_eq!(ic.rows[0][0], Value::Text("ok".into()));
    drop(c);
    assert_eq!(integrity(&db), "ok");
}

#[test]
fn sqlite3_rolls_back_a_killed_graphitesql_writer() {
    // graphitesql writes the database file only inside COMMIT: kill writer
    // processes at random points of a stream of large commits, and after each
    // kill sqlite3 must find either state — never a torn one — rolling a hot
    // journal back if one was left.
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("kill-gsql");
    let db = setup(&s);
    {
        let mut c = Connection::open(&db).unwrap();
        c.execute("CREATE TABLE acct(id INTEGER PRIMARY KEY, bal INTEGER, pad BLOB)")
            .unwrap();
        c.execute(
            "INSERT INTO acct SELECT value, 1000, randomblob(300) FROM generate_series(1, 400)",
        )
        .unwrap();
    }
    let journal = format!("{db}-journal");
    let mut hot = 0;
    for i in 0..12u64 {
        let mut w = Cli::spawn(Side::Gsql, &db);
        // Each transfer keeps the total balance; each commit rewrites many pages.
        let stdin = w.stdin.as_mut().unwrap();
        let mut sql = String::new();
        for k in 0..200u64 {
            sql.push_str(&format!(
                "BEGIN; UPDATE acct SET pad = randomblob(300) WHERE id % 13 = {m}; \
                 UPDATE acct SET bal = bal - 7 WHERE id = {a}; \
                 UPDATE acct SET bal = bal + 7 WHERE id = {b}; COMMIT;\n",
                m = k % 13,
                a = 1 + (k * 31 + i) % 400,
                b = 1 + (k * 17 + 5 + i) % 400,
            ));
        }
        stdin.write_all(sql.as_bytes()).unwrap();
        stdin.flush().unwrap();
        std::thread::sleep(Duration::from_millis(20 + (i * 37) % 150));
        w.kill();
        if std::fs::metadata(&journal).is_ok_and(|m| m.len() > 0) {
            hot += 1;
        }
        let out = Command::new("sqlite3")
            .arg(&db)
            .arg("PRAGMA integrity_check; SELECT sum(bal) FROM acct;")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "ok\n400000\n",
            "iteration {i}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    eprintln!("journals left by killed writers: {hot}");
}

/// `Connection::open` does not touch the file (SQLite reads the header and
/// the schema at the first statement): with a sqlite3 process holding
/// EXCLUSIVE it returns at once, the first statement is refused with
/// `database is locked` (or waits through the busy handler, which `PRAGMA
/// busy_timeout` sets without reading the database), and a later one reads
/// the committed data. Both CLIs report the same.
#[test]
fn graphitesql_opens_without_blocking_while_sqlite3_holds_exclusive() {
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("lazy-open");
    let db = setup(&s);
    let mut w = Cli::spawn(Side::Sqlite, &db);
    w.ok("BEGIN EXCLUSIVE; INSERT INTO t VALUES (2);");
    let start = Instant::now();
    let mut c = Connection::open(&db).unwrap();
    let c2 = Connection::open(&db).unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
    assert!(matches!(
        c.query("SELECT count(*) FROM t"),
        Err(Error::Busy)
    ));
    assert!(matches!(
        c.execute("INSERT INTO t VALUES (9)"),
        Err(Error::Busy)
    ));
    // Statements that do not read the database run (a savepoint opened now
    // goes on once the database is open).
    c.execute("PRAGMA busy_timeout=10000").unwrap();
    c.execute("SAVEPOINT a").unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(1000),
        "{:?}",
        start.elapsed()
    );
    // Each CLI says the same, without waiting.
    for sql in [
        "SELECT count(*) FROM t;",
        "SELECT 1;",
        "INSERT INTO t VALUES (3);",
        "BEGIN IMMEDIATE;",
        "PRAGMA user_version;",
        "PRAGMA busy_timeout=5;",
        ".tables",
        ".schema",
        ".dump",
    ] {
        let run = |side: Side| {
            let t = Instant::now();
            let out = Command::new(side.program())
                .arg(&db)
                .arg(sql)
                .output()
                .unwrap();
            assert!(t.elapsed() < Duration::from_secs(2), "{side:?} {sql}");
            (
                out.status.code(),
                out.stdout,
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        assert_eq!(run(Side::Gsql), run(Side::Sqlite), "{sql}");
    }
    // The busy handler now waits for the commit.
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        w.ok("COMMIT;");
        w
    });
    assert_eq!(
        c.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(2)
    );
    t.join().unwrap().quit();
    c.execute("INSERT INTO t VALUES (3)").unwrap();
    c.execute("RELEASE a").unwrap();
    assert!(c.is_autocommit());
    // The other connection, refused nothing yet, opens on its first statement.
    assert_eq!(
        c2.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(3)
    );
    drop((c, c2));
    assert_eq!(integrity(&db), "ok");
}

/// A file that is not a database opens; each statement that reads it
/// reports `file is not a database` (SQLITE_NOTADB), as sqlite3 does, and
/// once it holds a database the next statement reads it.
#[test]
fn not_a_database_is_reported_at_the_first_statement() {
    let s = Scratch::new("notadb");
    let db = s.db();
    std::fs::write(&db, vec![0x5au8; 4096]).unwrap();
    let mut c = Connection::open(&db).unwrap();
    for _ in 0..2 {
        let e = c.query("SELECT 1").unwrap_err();
        assert_eq!(
            (e.to_string().contains("file is not a database"), e.code()),
            (true, 26),
            "{e}"
        );
    }
    let e = c.execute("CREATE TABLE x(y)").unwrap_err();
    assert_eq!(e.code(), 26);
    // Not reading the database is fine.
    c.execute("PRAGMA foreign_keys=ON").unwrap();
    // The file now holds a database (written in place): the next statement
    // opens it.
    let good = s.0.join("good.db").to_string_lossy().into_owned();
    let mut other = Connection::create(&good).unwrap();
    other
        .execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES (7)")
        .unwrap();
    drop(other);
    std::fs::write(&db, std::fs::read(&good).unwrap()).unwrap();
    assert_eq!(
        c.query("SELECT x FROM t").unwrap().rows[0][0],
        Value::Integer(7)
    );
    c.execute("INSERT INTO t VALUES (8)").unwrap();
    if sqlite3_available() {
        assert_eq!(integrity(&db), "ok");
        // The CLIs agree on a file that is not a database.
        let bad = s.0.join("bad.db").to_string_lossy().into_owned();
        std::fs::write(&bad, vec![0x5au8; 4096]).unwrap();
        for sql in [
            "SELECT 1; SELECT 2;",
            "PRAGMA user_version;",
            ".schema",
            ".dump",
            "VACUUM;",
        ] {
            let run = |side: Side| {
                let out = Command::new(side.program())
                    .arg(&bad)
                    .arg(sql)
                    .output()
                    .unwrap();
                (
                    out.status.code(),
                    out.stdout,
                    String::from_utf8_lossy(&out.stderr).into_owned(),
                )
            };
            assert_eq!(run(Side::Gsql), run(Side::Sqlite), "{sql}");
        }
    }
}

/// `Connection::open_readonly` is lazy too: with a sqlite3 process holding
/// EXCLUSIVE it returns at once, the first statement reports `database is
/// locked`, and once the writer commits the next one reads its data. A
/// read-only open of a file that is not a database reports it at the first
/// statement.
#[test]
fn open_readonly_is_lazy() {
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("lazy-open-ro");
    let db = setup(&s);
    let mut w = Cli::spawn(Side::Sqlite, &db);
    w.ok("BEGIN EXCLUSIVE; INSERT INTO t VALUES (2);");
    let start = Instant::now();
    let c = Connection::open_readonly(&db).unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
    assert!(matches!(
        c.query("SELECT count(*) FROM t"),
        Err(Error::Busy)
    ));
    assert!(start.elapsed() < Duration::from_millis(1000));
    w.ok("COMMIT;");
    w.quit();
    assert_eq!(
        c.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(2)
    );
    drop(c);
    let bad = s.0.join("bad.db").to_string_lossy().into_owned();
    std::fs::write(&bad, vec![0x5au8; 4096]).unwrap();
    let c = Connection::open_readonly(&bad).unwrap();
    let e = c.query("SELECT 1").unwrap_err();
    assert_eq!(e.code(), 26, "{e}");
}

/// A hot journal next to a database another process reads (holds SHARED):
/// rolling it back needs EXCLUSIVE, so SQLite's first statement reports
/// `database is locked` at once (after the busy handler, if any) instead of
/// waiting; once the reader is done the next statement rolls the journal
/// back. The open itself never waits.
#[test]
fn hot_journal_under_a_reader_is_busy_at_the_first_statement() {
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("hot-shared");
    let db = setup(&s);
    {
        let mut c = Connection::open(&db).unwrap();
        c.execute("INSERT INTO t SELECT value FROM generate_series(1, 5000)")
            .unwrap();
    }
    // A hot journal for this database: a sqlite3 writer killed after its
    // page cache spilled, on a copy of the file (whose journal holds the
    // pages of this one).
    let copy = s.0.join("copy.db").to_string_lossy().into_owned();
    std::fs::copy(&db, &copy).unwrap();
    let mut w = Cli::spawn(Side::Sqlite, &copy);
    w.ok("PRAGMA cache_size=5; BEGIN; UPDATE t SET x = x + 1000000; \
         INSERT INTO t SELECT value FROM generate_series(1, 5000);");
    w.kill();
    let hot = std::fs::read(format!("{copy}-journal")).unwrap();
    assert_ne!(hot.first(), Some(&0));
    // A reader holds SHARED; then the hot journal appears.
    let mut r = Cli::spawn(Side::Sqlite, &db);
    r.ok("BEGIN; SELECT count(*) FROM t;");
    std::fs::write(format!("{db}-journal"), &hot).unwrap();
    let start = Instant::now();
    let mut c = Connection::open(&db).unwrap();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "{:?}",
        start.elapsed()
    );
    assert!(matches!(
        c.query("SELECT count(*) FROM t"),
        Err(Error::Busy)
    ));
    assert!(matches!(
        c.execute("INSERT INTO t VALUES (9)"),
        Err(Error::Busy)
    ));
    assert!(
        start.elapsed() < Duration::from_millis(1500),
        "{:?}",
        start.elapsed()
    );
    // Both CLIs say the same, without waiting.
    for sql in ["SELECT count(*) FROM t;", "PRAGMA user_version;", ".tables"] {
        let run = |side: Side| {
            let t = Instant::now();
            let out = Command::new(side.program())
                .arg(&db)
                .arg(sql)
                .output()
                .unwrap();
            assert!(t.elapsed() < Duration::from_secs(2), "{side:?} {sql}");
            (
                out.status.code(),
                out.stdout,
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };
        assert_eq!(run(Side::Gsql), run(Side::Sqlite), "{sql}");
    }
    // The busy handler waits for the reader; the journal is rolled back.
    c.execute("PRAGMA busy_timeout=10000").unwrap();
    let t = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        r.ok("COMMIT;");
        r
    });
    assert_eq!(
        c.query("SELECT count(*), max(x) < 1000000 FROM t")
            .unwrap()
            .rows[0],
        [Value::Integer(5001), Value::Integer(1)]
    );
    t.join().unwrap().quit();
    c.execute("INSERT INTO t VALUES (3)").unwrap();
    drop(c);
    assert_eq!(integrity(&db), "ok");
    assert_eq!(count_via(Side::Sqlite, &db).unwrap(), "5002");
}

/// A database file truncated to 0 bytes after the open and before the
/// first statement is a new, empty database, as for sqlite3 (which reads
/// nothing until then): the statements see no schema, and a write creates
/// it.
#[test]
fn truncated_before_the_first_statement_is_a_new_database() {
    let s = Scratch::new("truncated");
    let db = setup(&s);
    for readonly in [false, true] {
        let c = if readonly {
            Connection::open_readonly(&db).unwrap()
        } else {
            Connection::open(&db).unwrap()
        };
        std::fs::OpenOptions::new()
            .write(true)
            .open(&db)
            .unwrap()
            .set_len(0)
            .unwrap();
        assert_eq!(
            c.query("SELECT count(*) FROM sqlite_schema").unwrap().rows[0][0],
            Value::Integer(0)
        );
        let e = c.query("SELECT * FROM t").unwrap_err();
        assert!(e.to_string().contains("no such table: t"), "{e}");
        if readonly {
            let mut c = c;
            let e = c.execute("CREATE TABLE z(y)").unwrap_err();
            assert!(e.to_string().contains("readonly"), "{e}");
            continue;
        }
        let mut c = c;
        c.execute("CREATE TABLE t(x)").unwrap();
        c.execute("INSERT INTO t VALUES (42)").unwrap();
        assert_eq!(
            c.query("SELECT x FROM t").unwrap().rows[0][0],
            Value::Integer(42)
        );
        drop(c);
        if sqlite3_available() {
            assert_eq!(integrity(&db), "ok");
            assert_eq!(count_via(Side::Sqlite, &db).unwrap(), "1");
        }
    }
}

/// A read transaction checks the file version once, when it takes `SHARED`
/// (`pagerSharedLock`): nothing can commit while it holds the lock — not a
/// sqlite3 process, not another connection of this one — and once it lets
/// the lock go, the next transaction (or autocommit statement) checks again
/// and sees what was committed meanwhile.
#[test]
fn a_read_transaction_checks_the_file_version_once_per_lock() {
    if !sqlite3_available() {
        return;
    }
    let s = Scratch::new("read-txn-version");
    let db = setup(&s);
    let mut c = Connection::open(&db).unwrap();
    let mut sibling = Connection::open(&db).unwrap();
    let count = |c: &Connection| match c.query("SELECT count(*) FROM t").unwrap().rows[0][0] {
        Value::Integer(n) => n,
        ref v => panic!("{v:?}"),
    };
    let mut w = Cli::spawn(Side::Sqlite, &db);
    for round in 0..3 {
        c.execute("BEGIN").unwrap();
        let n = count(&c);
        // Neither can commit while the read transaction holds SHARED...
        w.locked("INSERT INTO t VALUES (0);");
        sibling.execute("BEGIN").unwrap();
        sibling.execute("INSERT INTO t VALUES (0)").unwrap();
        assert!(matches!(sibling.execute("COMMIT"), Err(Error::Busy)));
        sibling.execute("ROLLBACK").unwrap();
        // ...so its statements read the same version (from the cache).
        for _ in 0..3 {
            assert_eq!(count(&c), n, "round {round}");
        }
        c.execute("COMMIT").unwrap();
        // Then both commit, and the next transaction sees both.
        w.ok("INSERT INTO t VALUES (1);");
        sibling.execute("INSERT INTO t VALUES (2)").unwrap();
        c.execute("BEGIN").unwrap();
        assert_eq!(count(&c), n + 2, "round {round}");
        c.execute("COMMIT").unwrap();
        // Autocommit statements each take (and check under) a lock of their
        // own.
        assert_eq!(count(&c), n + 2, "round {round}");
        w.ok("INSERT INTO t VALUES (3);");
        assert_eq!(count(&c), n + 3, "round {round}");
        sibling.execute("INSERT INTO t VALUES (4)").unwrap();
        assert_eq!(count(&c), n + 4, "round {round}");
    }
    w.quit();
    drop((c, sibling));
    assert_eq!(integrity(&db), "ok");
}
