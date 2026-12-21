//! WAL across processes and journal-mode switches, against the sqlite3 3.55
//! CLI where a differential is possible:
//!
//! * a rollback-mode database leaves no `-wal` (or `-journal`) behind;
//! * a WAL-mode database whose `-wal` is absent stays in WAL mode (commits
//!   append frames, the main file is untouched until a checkpoint);
//! * `PRAGMA wal_autocheckpoint` checkpoints at commit, as SQLite does;
//! * a checkpoint takes the checkpoint lock and first follows the frames
//!   another process appended;
//! * entering and leaving WAL mode in one process is followed by a
//!   connection open in another.
//!
//! The "other process" is the `graphitesql` CLI; the long-lived connection
//! is this test process's own.

#![cfg(all(feature = "std", unix))]

use graphitesql::{Connection, Value};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// A fresh scratch directory for one test (and one engine).
fn scratch(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("gwalxp_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Run `bin` on `db` inside `dir` with `input` on stdin; stdout and stderr,
/// concatenated.
fn run_in(bin: &str, dir: &Path, db: &str, input: &str) -> String {
    let mut child = Command::new(bin)
        .arg(db)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let mut s = String::from_utf8_lossy(&out.stdout).into_owned();
    s.push_str(&String::from_utf8_lossy(&out.stderr));
    s
}

fn graphite(dir: &Path, input: &str) -> String {
    run_in(env!("CARGO_BIN_EXE_graphitesql"), dir, "main.db", input)
}

fn sqlite(dir: &Path, input: &str) -> String {
    run_in("sqlite3", dir, "main.db", input)
}

/// The sorted file names in `dir`.
fn listing(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn path(dir: &Path, name: &str) -> String {
    dir.join(name).to_string_lossy().into_owned()
}

fn size(dir: &Path, name: &str) -> Option<u64> {
    std::fs::metadata(dir.join(name)).ok().map(|m| m.len())
}

fn ints(c: &Connection, sql: &str) -> Vec<i64> {
    c.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|r| match r[0] {
            Value::Integer(i) => i,
            ref v => panic!("not an integer: {v:?}"),
        })
        .collect()
}

#[test]
fn rollback_database_leaves_no_companion_files() {
    if !sqlite3_available() {
        return;
    }
    let script = "CREATE TABLE t(x);\nINSERT INTO t VALUES(1);\nSELECT * FROM t;\n";
    let (g, s) = (scratch("nocomp_g"), scratch("nocomp_s"));
    assert_eq!(graphite(&g, script), sqlite(&s, script));
    assert_eq!(listing(&g), listing(&s));
    assert_eq!(listing(&g), ["main.db"]);
    // Through the library too, including a read-only session.
    let api = scratch("nocomp_api");
    let db = path(&api, "api.db");
    {
        let mut c = Connection::create(&db).unwrap();
        c.execute("CREATE TABLE t(x)").unwrap();
    }
    {
        let c = Connection::open(&db).unwrap();
        c.query("SELECT * FROM t").unwrap();
    }
    assert_eq!(listing(&api), ["api.db"]);
    for d in [g, s, api] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn wal_database_without_a_log_stays_in_wal_mode() {
    if !sqlite3_available() {
        return;
    }
    // sqlite3 deletes the -wal when its last connection closes, leaving a
    // WAL-mode file (header bytes 18-19 = 2) with no log at all.
    let setup = "PRAGMA journal_mode=wal;\nCREATE TABLE t(x);\n";
    // (A schema change: it dirties page 1 in sqlite too, so the frame
    // counts line up — graphite rewrites page 1 on every WAL commit.)
    let script = "CREATE TABLE u(y);\n\
                  PRAGMA wal_checkpoint(noop);\n\
                  INSERT INTO t VALUES(1);\n\
                  PRAGMA journal_mode;\n\
                  .shell od -An -tx1 -j18 -N2 main.db\n\
                  SELECT * FROM t;\n";
    let (g, s) = (scratch("emptylog_g"), scratch("emptylog_s"));
    sqlite(&g, setup);
    sqlite(&s, setup);
    assert_eq!(size(&g, "main.db-wal"), None);
    assert_eq!(graphite(&g, script), sqlite(&s, script));

    // While a connection is open the commit lives in the log only.
    let d = scratch("emptylog_api");
    sqlite(&d, setup);
    let before = std::fs::read(d.join("main.db")).unwrap();
    let mut c = Connection::open(&path(&d, "main.db")).unwrap();
    c.execute("INSERT INTO t VALUES(7)").unwrap();
    assert_eq!(std::fs::read(d.join("main.db")).unwrap(), before);
    assert!(size(&d, "main.db-wal").unwrap() > 0);
    drop(c);
    assert_eq!(
        sqlite(&d, "SELECT * FROM t;\nPRAGMA integrity_check;\n"),
        "7\nok\n"
    );
    for d in [g, s, d] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn wal_autocheckpoint_runs_at_commit() {
    if !sqlite3_available() {
        return;
    }
    // Schema changes dirty page 1 in sqlite as well, so both engines write
    // the same frames per commit.
    let mut script = String::from("PRAGMA journal_mode=wal;\nPRAGMA wal_autocheckpoint;\n");
    for n in [10, 0, 7] {
        script.push_str(&format!("PRAGMA wal_autocheckpoint={n};\n"));
        for i in 0..8 {
            script.push_str(&format!(
                "CREATE TABLE t{n}_{i}(x);\nPRAGMA wal_checkpoint(noop);\n"
            ));
        }
        script.push_str(".shell wc -c < main.db-wal\n");
    }
    let (g, s) = (scratch("autockpt_g"), scratch("autockpt_s"));
    assert_eq!(graphite(&g, &script), sqlite(&s, &script));
    for d in [g, s] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn checkpoint_follows_frames_another_process_appended() {
    if !sqlite3_available() {
        return;
    }
    let d = scratch("ckptfollow");
    let db = path(&d, "main.db");
    let mut a = Connection::create(&db).unwrap();
    a.execute("PRAGMA journal_mode=wal").unwrap();
    a.execute("CREATE TABLE t(x)").unwrap();
    a.execute("INSERT INTO t VALUES(1)").unwrap();
    // Another process commits after this connection's last look at the log.
    assert_eq!(graphite(&d, "INSERT INTO t VALUES(2);\n"), "");
    let r = a
        .execute_pragma(
            "PRAGMA wal_checkpoint(TRUNCATE)",
            &graphitesql::Params::default(),
        )
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(0));
    assert_eq!(size(&d, "main.db-wal"), Some(0));
    drop(a);
    assert_eq!(
        sqlite(&d, "SELECT * FROM t;\nPRAGMA integrity_check;\n"),
        "1\n2\nok\n"
    );
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn checkpoint_waits_for_the_checkpoint_lock() {
    let d = scratch("ckptlock");
    let db = path(&d, "main.db");
    let mut a = Connection::create(&db).unwrap();
    a.execute("PRAGMA journal_mode=wal").unwrap();
    a.execute("CREATE TABLE t(x)").unwrap();
    a.execute("INSERT INTO t VALUES(1)").unwrap();
    let before = std::fs::read(d.join("main.db")).unwrap();
    // A writer in another process holds the file exclusively (graphite's
    // whole-file lock; a second open file description stands in for it): a
    // PASSIVE checkpoint cannot take the checkpoint lock, so it reports
    // SQLITE_BUSY with nothing counted, and copies nothing.
    let f = std::fs::File::open(&db).unwrap();
    f.lock().unwrap();
    let r = a
        .execute_pragma(
            "PRAGMA wal_checkpoint(PASSIVE)",
            &graphitesql::Params::default(),
        )
        .unwrap();
    assert_eq!(
        r.rows[0],
        [Value::Integer(1), Value::Integer(-1), Value::Integer(-1)]
    );
    assert_eq!(std::fs::read(d.join("main.db")).unwrap(), before);
    f.unlock().unwrap();
    let r = a
        .execute_pragma(
            "PRAGMA wal_checkpoint(PASSIVE)",
            &graphitesql::Params::default(),
        )
        .unwrap();
    let Value::Integer(log) = r.rows[0][1] else {
        panic!("{:?}", r.rows)
    };
    assert!(log > 0);
    assert_eq!(
        r.rows[0],
        [Value::Integer(0), Value::Integer(log), Value::Integer(log)]
    );
    drop(a);
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn leaving_wal_mode_is_followed_across_processes() {
    if !sqlite3_available() {
        return;
    }
    let d = scratch("leavewal");
    let db = path(&d, "main.db");
    let mut a = Connection::create(&db).unwrap();
    a.execute("PRAGMA journal_mode=wal").unwrap();
    a.execute("CREATE TABLE t(x)").unwrap();
    a.execute("INSERT INTO t VALUES(1)").unwrap();
    assert!(size(&d, "main.db-wal").unwrap() > 0);
    // Another process takes the file out of WAL mode.
    assert_eq!(
        graphite(&d, "PRAGMA journal_mode=delete;\nSELECT * FROM t;\n"),
        "delete\n1\n"
    );
    assert_eq!(listing(&d), ["main.db"]);
    // This connection follows: it reads and writes in rollback mode.
    assert_eq!(ints(&a, "SELECT * FROM t"), [1]);
    a.execute("INSERT INTO t VALUES(2)").unwrap();
    assert_eq!(listing(&d), ["main.db"]);
    assert_eq!(
        sqlite(
            &d,
            "PRAGMA journal_mode;\nSELECT * FROM t;\nPRAGMA integrity_check;\n"
        ),
        "delete\n1\n2\nok\n"
    );
    // ... and back into WAL mode, again from the other process.
    assert_eq!(
        graphite(&d, "PRAGMA journal_mode=wal;\nINSERT INTO t VALUES(3);\n"),
        "wal\n"
    );
    assert_eq!(ints(&a, "SELECT * FROM t"), [1, 2, 3]);
    let main = std::fs::read(d.join("main.db")).unwrap();
    a.execute("INSERT INTO t VALUES(4)").unwrap();
    assert_eq!(std::fs::read(d.join("main.db")).unwrap(), main);
    assert_eq!(ints(&a, "SELECT * FROM t"), [1, 2, 3, 4]);
    drop(a);
    assert_eq!(
        sqlite(
            &d,
            "PRAGMA journal_mode;\nSELECT * FROM t;\nPRAGMA integrity_check;\n"
        ),
        "wal\n1\n2\n3\n4\nok\n"
    );
    let _ = std::fs::remove_dir_all(d);
}
