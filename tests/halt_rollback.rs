//! `sqlite3VdbeHalt`'s end of a statement, differential against the
//! `sqlite3` 3.55 CLI on `PATH`:
//!
//!   * an autocommit write statement whose implicit commit is BUSY (another
//!     connection holds SHARED) is rolled back whole: it leaves no pending
//!     change for the next statement to commit and no RESERVED/PENDING lock
//!     behind — another process can read and then write right away;
//!   * a COMMIT / RELEASE that is BUSY keeps the transaction open, to be
//!     retried; so does an empty one (`vdbeCommit` takes EXCLUSIVE first);
//!   * a statement that fails inside a transaction undoes itself alone
//!     (`OR ABORT`), keeps its changes (`OR FAIL`) or rolls the transaction
//!     back (`OR ROLLBACK`); one that ran without a statement journal keeps
//!     what it wrote (FTS5 commands that flush and then fail) — never the
//!     earlier statements' changes lost.
//!
//! The scripts use the shells' `.connection` slots (two connections in one
//! process on one file); both shells run each and must print the same.

#![cfg(feature = "std")]

use graphitesql::{Connection, Error, Value};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3."))
}

/// A scratch directory (under `TMPDIR`), removed on drop.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let d = std::env::temp_dir().join(format!("gsql-halt-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Scratch(d)
    }

    fn file(&self, name: &str) -> String {
        self.0.join(name).to_string_lossy().into_owned()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run `script` (with `DB` standing for a fresh database file) through
/// `program`, returning stdout and stderr merged in order.
fn run(program: &str, dir: &Scratch, tag: &str, script: &str) -> String {
    let db = dir.file(&format!("{tag}.db"));
    for suffix in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{db}{suffix}"));
    }
    let script = script.replace("DB", &db);
    let out = Command::new("sh")
        .arg("-c")
        .arg(format!("\"{program}\" 2>&1"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(script.as_bytes())?;
            c.wait_with_output()
        })
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn diff(tag: &str, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 not on PATH: {tag} skipped");
        return;
    }
    let dir = Scratch::new(tag);
    let want = run("sqlite3", &dir, &format!("{tag}-s"), script);
    let got = run(
        env!("CARGO_BIN_EXE_graphitesql"),
        &dir,
        &format!("{tag}-g"),
        script,
    );
    assert_eq!(
        got, want,
        "{tag}: graphitesql (left) differs from sqlite3 (right)"
    );
}

const TWO: &str = "
.open DB
CREATE TABLE t(x); INSERT INTO t VALUES(1);
.connection 1
.open DB
.connection 0
";

#[test]
fn autocommit_write_busy_at_commit_rolls_back() {
    diff(
        "autocommit",
        &format!(
            "{TWO}
.connection 1
BEGIN; SELECT * FROM t;
.connection 0
INSERT INTO t VALUES(0);
SELECT 'changes', changes(), total_changes();
UPDATE t SET x = x + 100;
CREATE TABLE u(y);
SELECT 'changes', changes(), total_changes();
.connection 1
COMMIT;
.connection 0
INSERT INTO t VALUES(2);
SELECT * FROM t;
SELECT name FROM sqlite_schema;
PRAGMA integrity_check;
"
        ),
    );
}

#[test]
fn commit_release_and_empty_commits_stay_open_on_busy() {
    diff(
        "commit",
        &format!(
            "{TWO}
.connection 1
BEGIN; SELECT * FROM t;
.connection 0
BEGIN; INSERT INTO t VALUES(5);
COMMIT;
INSERT INTO t VALUES(6);
SAVEPOINT s; INSERT INTO t VALUES(7);
RELEASE s;
.connection 1
COMMIT;
BEGIN; SELECT count(*) FROM t;
.connection 0
COMMIT;
SAVEPOINT s2; INSERT INTO t VALUES(8);
RELEASE s2;
SELECT 'still in transaction';
INSERT INTO t VALUES(9);
.connection 1
COMMIT;
.connection 0
RELEASE s2;
.connection 1
BEGIN; SELECT count(*) FROM t;
.connection 0
BEGIN IMMEDIATE;
COMMIT;
ROLLBACK;
DELETE FROM t WHERE 0;
UPDATE t SET x = x WHERE x = 1000;
.connection 1
COMMIT;
.connection 0
SELECT * FROM t;
PRAGMA integrity_check;
"
        ),
    );
}

#[test]
fn failed_statement_in_a_transaction_keeps_the_earlier_changes() {
    diff(
        "stmt",
        "
.open DB
CREATE TABLE t(x UNIQUE);
INSERT INTO t VALUES(1);
BEGIN;
INSERT INTO t VALUES(2);
INSERT INTO t VALUES(3), (1);
INSERT INTO t VALUES(1);
UPDATE t SET x = x + 1;
SELECT 'abort', changes(), x FROM t;
INSERT OR FAIL INTO t VALUES(4), (1), (5);
SELECT 'fail', changes(), x FROM t;
COMMIT;
SELECT 'committed', x FROM t;
BEGIN;
INSERT INTO t VALUES(10);
INSERT OR ROLLBACK INTO t VALUES(11), (1);
SELECT 'rollback', x FROM t;
COMMIT;
BEGIN;
INSERT INTO t VALUES(20);
UPDATE OR ROLLBACK t SET x = 1 WHERE x = 20;
SELECT 'rollback', x FROM t;
INSERT INTO t VALUES(21);
SELECT 'autocommit again', x FROM t;
PRAGMA integrity_check;
",
    );
}

#[test]
fn failed_fts_statement_in_a_transaction() {
    for module in ["fts5", "fts4", "fts3"] {
        let check = "INSERT INTO f(f) VALUES('integrity-check');";
        diff(
            &format!("fts-{module}"),
            &format!(
                "
.open DB
CREATE TABLE t(x UNIQUE);
CREATE VIRTUAL TABLE f USING {module}(a);
INSERT INTO f(rowid, a) VALUES(1, 'one'), (2, 'two');
BEGIN;
INSERT INTO t VALUES(1);
INSERT INTO f(rowid, a) VALUES(3, 'three');
INSERT INTO f(f) VALUES('nonsense');
INSERT INTO f(f, rank) VALUES('rank', 'nope(');
INSERT INTO f(f, rowid, a) VALUES('delete', 7, 'zz');
UPDATE f SET a = a || 'x', rowid = rowid + 1;
INSERT INTO f(rowid, a) VALUES(1, 'dup');
INSERT INTO f(rowid, a) VALUES(4, 'four'), (1, 'dup');
INSERT OR FAIL INTO f(rowid, a) SELECT 10, 'ten' UNION ALL SELECT 1, 'dup';
SELECT rowid, a FROM f;
COMMIT;
SELECT x FROM t;
SELECT rowid, a FROM f WHERE f MATCH 'one OR two OR three OR four OR ten';
{check}
PRAGMA integrity_check;
BEGIN;
INSERT INTO f(rowid, a) VALUES(30, 'thirty');
INSERT OR ROLLBACK INTO f(rowid, a) SELECT 31, 'x' UNION ALL SELECT 1, 'dup';
SELECT count(*) FROM f;
{check}
"
            ),
        );
    }
}

fn rows(c: &Connection, sql: &str) -> Vec<i64> {
    c.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref v => panic!("{v:?}"),
        })
        .collect()
}

/// Through the Rust API: after B's failed autocommit INSERT nothing is
/// pending and no lock is held — another process (the `sqlite3` CLI) reads
/// while A still holds SHARED, and writes once A is done.
#[test]
fn busy_autocommit_write_leaves_no_lock_behind() {
    let dir = Scratch::new("api");
    let db = dir.file("t.db");
    {
        let mut c = Connection::create(&db).unwrap();
        c.execute("CREATE TABLE t(x)").unwrap();
        c.execute("INSERT INTO t VALUES (1)").unwrap();
    }
    let mut a = Connection::open(&db).unwrap();
    let mut b = Connection::open(&db).unwrap();
    a.execute("BEGIN").unwrap();
    assert_eq!(rows(&a, "SELECT x FROM t"), [1]);
    let total = b.total_changes();
    assert!(matches!(
        b.execute("INSERT INTO t VALUES (0)"),
        Err(Error::Busy)
    ));
    assert!(b.is_autocommit());
    assert_eq!(b.changes(), 0);
    assert_eq!(b.total_changes(), total);
    assert_eq!(rows(&b, "SELECT x FROM t"), [1]);
    let sqlite = sqlite3_available();
    if sqlite {
        // No PENDING lock left: a new reader gets in.
        let out = Command::new("sqlite3")
            .arg(&db)
            .arg("SELECT count(*) FROM t;")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "1");
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    a.execute("COMMIT").unwrap();
    if sqlite {
        // No RESERVED lock left: another process writes.
        let out = Command::new("sqlite3")
            .arg(&db)
            .arg("INSERT INTO t VALUES(9);")
            .output()
            .unwrap();
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
    b.execute("INSERT INTO t VALUES (2)").unwrap();
    let want: &[i64] = if sqlite { &[1, 9, 2] } else { &[1, 2] };
    assert_eq!(rows(&a, "SELECT x FROM t"), want);
    drop((a, b));
    if sqlite {
        let out = Command::new("sqlite3")
            .arg(&db)
            .arg("PRAGMA integrity_check;")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ok");
    }
}

/// The rollback hook fires for the rolled-back autocommit statement, the
/// commit hook does not (`vdbeCommit` takes EXCLUSIVE before calling it).
#[test]
fn busy_autocommit_write_hooks() {
    use std::cell::Cell;
    use std::rc::Rc;
    let dir = Scratch::new("hooks");
    let db = dir.file("t.db");
    {
        let mut c = Connection::create(&db).unwrap();
        c.execute("CREATE TABLE t(x)").unwrap();
    }
    let mut a = Connection::open(&db).unwrap();
    let mut b = Connection::open(&db).unwrap();
    let (commits, rollbacks) = (Rc::new(Cell::new(0)), Rc::new(Cell::new(0)));
    let c2 = Rc::clone(&commits);
    b.register_commit_hook(move || {
        c2.set(c2.get() + 1);
        0
    });
    let r2 = Rc::clone(&rollbacks);
    b.register_rollback_hook(move || r2.set(r2.get() + 1));
    a.execute("BEGIN").unwrap();
    rows(&a, "SELECT count(*) FROM t");
    assert!(matches!(
        b.execute("INSERT INTO t VALUES (0)"),
        Err(Error::Busy)
    ));
    assert_eq!((commits.get(), rollbacks.get()), (0, 1));
    a.execute("COMMIT").unwrap();
    b.execute("INSERT INTO t VALUES (1)").unwrap();
    assert_eq!((commits.get(), rollbacks.get()), (1, 1));
}
