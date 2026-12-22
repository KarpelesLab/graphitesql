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
//!   connection open in another;
//! * a WAL commit writes page 1 only when it changed it, with SQLite's
//!   change counter, so the log holds the same frames as SQLite's;
//! * the last connection to close checkpoints the log and deletes it, and
//!   only the last one — in this process or another.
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
    // A writer in another process holds the file exclusively (SQLite's
    // EXCLUSIVE: the PENDING byte and the SHARED range, on a second open file
    // description standing in for the other process): a PASSIVE checkpoint
    // cannot take the checkpoint lock, so it reports SQLITE_BUSY with nothing
    // counted, and copies nothing.
    let f = std::fs::File::options()
        .read(true)
        .write(true)
        .open(&db)
        .unwrap();
    let ex = oscall::fs::LockKind::Exclusive;
    oscall::fs::lock_range(&f, 0x4000_0000, 1, ex).unwrap();
    oscall::fs::lock_range(&f, 0x4000_0002, 510, ex).unwrap();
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
    drop(f);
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

/// The frames of a `-wal` image: page number, commit size (0 when not a
/// commit frame) and page bytes, in log order.
fn wal_frames(wal: &[u8]) -> Vec<(u32, u32, Vec<u8>)> {
    let be = |b: &[u8]| u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    let ps = be(&wal[8..12]) as usize;
    let mut out = Vec::new();
    let mut off = 32;
    while off + 24 + ps <= wal.len() {
        let h = &wal[off..off + 24];
        out.push((
            be(&h[0..4]),
            be(&h[4..8]),
            wal[off + 24..off + 24 + ps].to_vec(),
        ));
        off += 24 + ps;
    }
    out
}

#[test]
fn wal_commits_write_page_one_only_when_it_changed() {
    if !sqlite3_available() {
        return;
    }
    // Commits that leave page 1 alone (row changes on a page that has
    // room), ones that change it (a schema change, a header field, a grown
    // database, a fresh freelist page), and a rolled-back transaction that
    // had changed it: SQLite then re-reads page 1, so its next change
    // counter starts over from the committed one.
    let script = "PRAGMA journal_mode=wal;\n\
                  CREATE TABLE t(a INTEGER PRIMARY KEY, b);\n\
                  INSERT INTO t VALUES(1, 'one');\n\
                  INSERT INTO t VALUES(2, 'two');\n\
                  UPDATE t SET b = 'uno' WHERE a = 1;\n\
                  PRAGMA user_version = 7;\n\
                  INSERT INTO t VALUES(3, 'three');\n\
                  INSERT INTO t SELECT a + 10, zeroblob(3000) FROM t;\n\
                  INSERT INTO t VALUES(4, 'four');\n\
                  BEGIN;\nCREATE TABLE u(x);\nROLLBACK;\n\
                  INSERT INTO t VALUES(5, 'five');\n\
                  CREATE INDEX i ON t(b);\n\
                  BEGIN;\nINSERT INTO t VALUES(6, 'six');\nDELETE FROM t WHERE a = 2;\nCOMMIT;\n\
                  .shell cp main.db-wal wal.copy\n\
                  .shell wc -c < main.db-wal\n";
    let (g, s) = (scratch("page1_g"), scratch("page1_s"));
    assert_eq!(graphite(&g, script), sqlite(&s, script));
    let gw = wal_frames(&std::fs::read(g.join("wal.copy")).unwrap());
    let sw = wal_frames(&std::fs::read(s.join("wal.copy")).unwrap());
    let shape = |f: &[(u32, u32, Vec<u8>)]| -> Vec<(u32, u32)> {
        f.iter().map(|(p, c, _)| (*p, *c)).collect()
    };
    assert_eq!(shape(&gw), shape(&sw), "frame sequence");
    // Every frame carries the same page image, page 1 (change counter,
    // version-valid-for, SQLite version) included.
    for (i, (a, b)) in gw.iter().zip(&sw).enumerate() {
        assert!(a.2 == b.2, "frame {} (page {}) differs", i + 1, a.0);
    }
    // Both closed their last connection: no log left behind.
    assert_eq!(listing(&g), listing(&s));
    for d in [g, s] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn data_version_sees_a_foreign_commit_that_leaves_page_one_alone() {
    let d = scratch("dv_page1");
    let db = path(&d, "main.db");
    let dv = |c: &Connection| ints(c, "PRAGMA data_version")[0];
    let mut a = Connection::create(&db).unwrap();
    a.execute("PRAGMA journal_mode=wal").unwrap();
    a.execute("CREATE TABLE t(x)").unwrap();
    a.execute("INSERT INTO t VALUES(1)").unwrap();
    let v0 = dv(&a);
    // Another connection in this process...
    let mut b = Connection::open(&db).unwrap();
    b.execute("INSERT INTO t VALUES(2)").unwrap();
    let v1 = dv(&a);
    assert_ne!(v1, v0);
    assert_eq!(dv(&a), v1);
    // ... and another process.
    assert_eq!(graphite(&d, "INSERT INTO t VALUES(3);\n"), "");
    let v2 = dv(&a);
    assert_ne!(v2, v1);
    assert_eq!(ints(&a, "SELECT x FROM t"), [1, 2, 3]);
    // Its own commits leave it alone.
    a.execute("INSERT INTO t VALUES(4)").unwrap();
    assert_eq!(dv(&a), v2);
    drop((a, b));
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn data_version_counts_each_wal_open() {
    if !sqlite3_available() {
        return;
    }
    // SQLite's first read on a freshly opened WAL always finds the
    // wal-index header changed (its copy starts zeroed) and resets the page
    // cache, which `PRAGMA data_version` counts: once at open on a WAL
    // database, once more each time the connection enters WAL mode.
    let scripts = [
        "PRAGMA data_version;\nCREATE TABLE t(x);\nPRAGMA data_version;\n\
         PRAGMA journal_mode=WAL;\nPRAGMA data_version;\n\
         INSERT INTO t VALUES(1);\nPRAGMA data_version;\n\
         PRAGMA wal_checkpoint(TRUNCATE);\nPRAGMA data_version;\n\
         PRAGMA journal_mode=DELETE;\nPRAGMA data_version;\n\
         PRAGMA journal_mode=WAL;\nPRAGMA data_version;\n\
         VACUUM;\nPRAGMA data_version;\n",
        // A WAL database, from the first statement on (its -wal was deleted
        // by the last close of the session above).
        "PRAGMA data_version;\nPRAGMA journal_mode=WAL;\nSELECT count(*) FROM t;\n\
         PRAGMA data_version;\n",
        "SELECT count(*) FROM t;\nPRAGMA data_version;\n",
    ];
    let (g, s) = (scratch("dv_walopen_g"), scratch("dv_walopen_s"));
    for script in scripts {
        assert_eq!(graphite(&g, script), sqlite(&s, script), "{script}");
    }
    assert_eq!(sqlite(&s, "PRAGMA data_version;\n"), "2\n");
    for d in [g, s] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn data_version_follows_another_connection_into_wal() {
    // The values sqlite3 gives through its C API for the same two
    // connections: following the other connection's switch counts its
    // commit (the header rewrite) and the WAL this one then opens.
    let d = scratch("dv_follow");
    let db = path(&d, "main.db");
    let dv = |c: &Connection| ints(c, "PRAGMA data_version")[0];
    let mut a = Connection::create(&db).unwrap();
    a.execute("CREATE TABLE t(x)").unwrap();
    let mut b = Connection::open(&db).unwrap();
    assert_eq!((dv(&a), dv(&b)), (1, 1));
    b.execute("PRAGMA journal_mode=wal").unwrap();
    assert_eq!((dv(&a), dv(&b)), (3, 2));
    b.execute("INSERT INTO t VALUES(1)").unwrap();
    assert_eq!((dv(&a), dv(&b)), (4, 2));
    a.execute("INSERT INTO t VALUES(2)").unwrap();
    assert_eq!((dv(&a), dv(&b)), (4, 3));
    drop((a, b));
    let _ = std::fs::remove_dir_all(d);
}

/// `sum(v)` and the row count of table `t`.
fn sum_count(c: &Connection) -> (i64, i64) {
    let r = c.query("SELECT sum(v), count(*) FROM t").unwrap();
    match (&r.rows[0][0], &r.rows[0][1]) {
        (Value::Integer(s), Value::Integer(n)) => (*s, *n),
        other => panic!("{other:?}"),
    }
}

fn integrity(c: &Connection) -> String {
    match &c.query("PRAGMA integrity_check").unwrap().rows[0][0] {
        Value::Text(t) => t.to_string(),
        v => panic!("{v:?}"),
    }
}

#[test]
fn cached_pages_follow_other_processes_through_checkpoints() {
    // This connection keeps the pages it read in its cache between
    // statements while the log is unchanged. Other processes update rows in
    // place (page 1 untouched), checkpoint the frames into the main file and
    // truncate or restart the log, or delete it at their last close: every
    // change must still be seen.
    let d = scratch("cachefollow");
    let db = path(&d, "main.db");
    let mut a = Connection::create(&db).unwrap();
    a.execute("PRAGMA journal_mode=wal").unwrap();
    a.execute("CREATE TABLE t(k INTEGER PRIMARY KEY, v)")
        .unwrap();
    a.execute(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<3000) \
         INSERT INTO t SELECT x, x FROM c",
    )
    .unwrap();
    let mut want = 3000 * 3001 / 2;
    assert_eq!(sum_count(&a), (want, 3000));
    // Commit, then a TRUNCATE checkpoint: the log is empty again, and only
    // the main file shows the change.
    graphite(
        &d,
        "UPDATE t SET v=v+1 WHERE k=1500;\nPRAGMA wal_checkpoint(TRUNCATE);\n",
    );
    assert_eq!(size(&d, "main.db-wal"), Some(0));
    want += 1;
    assert_eq!(sum_count(&a), (want, 3000));
    // A RESTART checkpoint, then a commit into the restarted log.
    graphite(
        &d,
        "UPDATE t SET v=v+1 WHERE k=10;\nPRAGMA wal_checkpoint(RESTART);\n\
         UPDATE t SET v=v+1 WHERE k=2990;\n",
    );
    want += 2;
    assert_eq!(sum_count(&a), (want, 3000));
    // Frames appended to the log this connection already follows.
    graphite(&d, "UPDATE t SET v=v+1 WHERE k=2000;\n");
    want += 1;
    assert_eq!(sum_count(&a), (want, 3000));
    if sqlite3_available() {
        // sqlite3 checkpoints and deletes the log when it closes (this
        // connection holds no lock between transactions).
        sqlite(&d, "UPDATE t SET v=v+1 WHERE k=2999;\n");
        want += 1;
        assert_eq!(sum_count(&a), (want, 3000));
        sqlite(
            &d,
            "UPDATE t SET v=v+1 WHERE k=7;\nPRAGMA wal_checkpoint(TRUNCATE);\n\
             UPDATE t SET v=v+1 WHERE k=1;\n",
        );
        want += 2;
        assert_eq!(sum_count(&a), (want, 3000));
    }
    // This connection's own writes on top, then a clean database.
    a.execute("UPDATE t SET v=v+1 WHERE k=3000").unwrap();
    want += 1;
    assert_eq!(sum_count(&a), (want, 3000));
    assert_eq!(integrity(&a), "ok");
    drop(a);
    if sqlite3_available() {
        assert_eq!(
            sqlite(&d, "SELECT sum(v) FROM t;\nPRAGMA integrity_check;\n"),
            format!("{want}\nok\n")
        );
    }
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn cached_pages_follow_log_restarts_in_process() {
    // A small autocheckpoint makes the writer checkpoint the whole log and
    // restart it every few commits; a second connection reads in between,
    // sometimes inside a read transaction that must keep its snapshot.
    let d = scratch("cacherestart");
    let db = path(&d, "main.db");
    let mut a = Connection::create(&db).unwrap();
    a.execute("PRAGMA journal_mode=wal").unwrap();
    a.execute("PRAGMA wal_autocheckpoint=3").unwrap();
    a.execute("CREATE TABLE t(k INTEGER PRIMARY KEY, v)")
        .unwrap();
    a.execute(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<2000) \
         INSERT INTO t SELECT x, 0 FROM c",
    )
    .unwrap();
    let mut b = Connection::open(&db).unwrap();
    let mut want = 0i64;
    for i in 0..60i64 {
        // Now and then several commits (and so a checkpoint and a restart)
        // pass before the reader looks again.
        for j in 0..if i % 5 == 0 { 5 } else { 1 } {
            let k = (i * 977 + j * 131) % 2000 + 1;
            a.execute(&format!("UPDATE t SET v=v+1 WHERE k={k}"))
                .unwrap();
            want += 1;
        }
        assert_eq!(sum_count(&a).0, want, "writer after commit {i}");
        assert_eq!(sum_count(&b).0, want, "reader after commit {i}");
        if i % 7 == 0 {
            b.execute("BEGIN").unwrap();
            assert_eq!(sum_count(&b).0, want);
            a.execute("UPDATE t SET v=v+1 WHERE k=1").unwrap();
            assert_eq!(sum_count(&b).0, want, "pinned snapshot");
            b.execute("COMMIT").unwrap();
            want += 1;
            assert_eq!(sum_count(&b).0, want);
        }
    }
    assert_eq!(integrity(&a), "ok");
    assert_eq!(integrity(&b), "ok");
    drop((a, b));
    let _ = std::fs::remove_dir_all(d);
}

#[test]
fn last_connection_to_close_deletes_the_log() {
    if !sqlite3_available() {
        return;
    }
    // One session in each engine: the log is gone afterwards.
    let script = "PRAGMA journal_mode=wal;\nCREATE TABLE t(x);\nINSERT INTO t VALUES(1);\n";
    let (g, s) = (scratch("lastclose_g"), scratch("lastclose_s"));
    assert_eq!(graphite(&g, script), sqlite(&s, script));
    assert_eq!(listing(&g), listing(&s));
    assert_eq!(listing(&g), ["main.db"]);

    // Two connections in this process: the first to close leaves the log.
    let d = scratch("lastclose_inproc");
    let db = path(&d, "main.db");
    let mut a = Connection::create(&db).unwrap();
    a.execute("PRAGMA journal_mode=wal").unwrap();
    a.execute("CREATE TABLE t(x)").unwrap();
    a.execute("INSERT INTO t VALUES(1)").unwrap();
    let mut b = Connection::open(&db).unwrap();
    b.execute("INSERT INTO t VALUES(2)").unwrap();
    drop(a);
    assert!(size(&d, "main.db-wal").unwrap() > 0);
    b.execute("INSERT INTO t VALUES(3)").unwrap();
    drop(b);
    assert_eq!(listing(&d), ["main.db"]);
    assert_eq!(
        sqlite(
            &d,
            "PRAGMA journal_mode;\nSELECT * FROM t;\nPRAGMA integrity_check;\n"
        ),
        "wal\n1\n2\n3\nok\n"
    );

    // Another process that closes while this one has the log open leaves
    // it; this one, closing last, deletes it.
    let mut a = Connection::open(&db).unwrap();
    a.execute("INSERT INTO t VALUES(4)").unwrap();
    assert_eq!(
        graphite(&d, "INSERT INTO t VALUES(5);\nSELECT count(*) FROM t;\n"),
        "5\n"
    );
    assert!(size(&d, "main.db-wal").unwrap() > 0);
    assert_eq!(ints(&a, "SELECT x FROM t"), [1, 2, 3, 4, 5]);
    a.execute("INSERT INTO t VALUES(6)").unwrap();
    drop(a);
    assert_eq!(listing(&d), ["main.db"]);

    // A connection that has not opened the log (there was none) does not
    // keep it: another process closing last deletes it, after copying every
    // frame into the database, which this connection then reads.
    let a = Connection::open(&db).unwrap();
    assert_eq!(graphite(&d, "INSERT INTO t VALUES(7);\n"), "");
    assert_eq!(listing(&d), ["main.db"]);
    assert_eq!(ints(&a, "SELECT x FROM t"), [1, 2, 3, 4, 5, 6, 7]);
    drop(a);
    assert_eq!(
        sqlite(&d, "SELECT count(*) FROM t;\nPRAGMA integrity_check;\n"),
        "7\nok\n"
    );
    for d in [g, s, d] {
        let _ = std::fs::remove_dir_all(d);
    }
}
