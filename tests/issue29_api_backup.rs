//! Issue #29: the online backup API (`graphitesql::Backup`, the counterpart of
//! `sqlite3_backup_*`), following SQLite's backup.c semantics. Every destination
//! file is checked with the real `sqlite3`'s `PRAGMA integrity_check`.

#![cfg(feature = "std")]

use graphitesql::{Backup, BackupStep, Connection, Error, Value};
use std::path::PathBuf;
use std::process::Command;

fn tmp(name: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("g29bk_{}_{name}", std::process::id()));
    for sfx in ["", "-journal", "-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{sfx}", p.display()));
    }
    p
}

fn sqlite3(path: &PathBuf, sql: &str) -> Option<String> {
    let out = Command::new("sqlite3").arg(path).arg(sql).output().ok()?;
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn assert_integrity(path: &PathBuf) {
    if let Some(out) = sqlite3(path, "PRAGMA integrity_check;") {
        assert_eq!(out, "ok\n", "{}", path.display());
    }
}

fn fill(c: &mut Connection, rows: i64) {
    c.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT, w BLOB)")
        .unwrap();
    c.execute("CREATE INDEX tv ON t(v)").unwrap();
    c.execute("BEGIN").unwrap();
    for i in 0..rows {
        c.execute(&format!(
            "INSERT INTO t VALUES({i}, 'row {i} {}', randomblob(200))",
            "x".repeat((i % 50) as usize)
        ))
        .unwrap();
    }
    c.execute("COMMIT").unwrap();
}

fn digest(c: &Connection) -> Vec<Vec<Value>> {
    c.query("SELECT id, v, hex(w) FROM t ORDER BY id")
        .unwrap()
        .rows
}

#[test]
fn incremental_file_to_file() {
    let (sp, dp) = (tmp("src1.db"), tmp("dst1.db"));
    let mut src = Connection::create(sp.to_str().unwrap()).unwrap();
    fill(&mut src, 300);
    let mut dest = Connection::create(dp.to_str().unwrap()).unwrap();
    dest.execute("CREATE TABLE old(x)").unwrap();
    let cookie_before = dest.query("PRAGMA schema_version").unwrap().rows[0][0].clone();
    {
        let mut b = Backup::new(&mut dest, "main", &src, "main").unwrap();
        assert_eq!(b.step(3).unwrap(), BackupStep::More);
        let total = b.pagecount();
        assert!(total > 10);
        assert_eq!(b.remaining(), total - 3);
        let mut steps = 1;
        while b.step(7).unwrap() == BackupStep::More {
            steps += 1;
        }
        assert_eq!(b.remaining(), 0);
        assert!(steps > 1);
        b.finish().unwrap();
    }
    assert_eq!(digest(&dest), digest(&src));
    assert!(dest.query("SELECT * FROM old").is_err());
    // backup.c bumps the destination schema cookie past its old value.
    let Value::Integer(before) = cookie_before else {
        panic!()
    };
    assert_eq!(
        dest.query("PRAGMA schema_version").unwrap().rows[0][0],
        Value::Integer(before + 1)
    );
    drop(dest);
    assert_integrity(&dp);
    if let Some(out) = sqlite3(&dp, "SELECT count(*), sum(length(w)) FROM t;") {
        assert_eq!(out, "300|60000\n");
    }
}

#[test]
fn page_size_is_adopted_by_file_and_empty_memory_destinations() {
    let sp = tmp("src2.db");
    let _ = sqlite3(
        &sp,
        "PRAGMA page_size=1024; CREATE TABLE t(id INTEGER PRIMARY KEY, v, w); \
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<200) \
         INSERT INTO t SELECT i, 'v'||i, zeroblob(100) FROM n;",
    );
    if !sp.exists() {
        return; // no oracle to build a 1024-byte-page source
    }
    let src = Connection::open(sp.to_str().unwrap()).unwrap();

    // A file destination with a different page size (and data) takes 1024.
    let dp = tmp("dst2.db");
    let mut dest = Connection::create(dp.to_str().unwrap()).unwrap();
    dest.execute("CREATE TABLE z(q)").unwrap();
    dest.execute("INSERT INTO z VALUES(1)").unwrap();
    Backup::new(&mut dest, "main", &src, "main")
        .unwrap()
        .step(-1)
        .unwrap();
    assert_eq!(
        dest.query("PRAGMA page_size").unwrap().rows[0][0],
        Value::Integer(1024)
    );
    assert_eq!(
        dest.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(200)
    );
    dest.execute("INSERT INTO t VALUES(1000, 'after', x'00')")
        .unwrap();
    drop(dest);
    assert_integrity(&dp);
    assert_eq!(
        sqlite3(&dp, "PRAGMA page_size; SELECT count(*) FROM t;").as_deref(),
        Some("1024\n201\n")
    );

    // A fresh in-memory destination adopts it too …
    let mut mem = Connection::open_memory().unwrap();
    assert_eq!(
        Backup::new(&mut mem, "main", &src, "main")
            .unwrap()
            .step(-1)
            .unwrap(),
        BackupStep::Done
    );
    assert_eq!(
        mem.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(200)
    );
    let image = mem.serialize().unwrap();
    let ip = tmp("img2.db");
    std::fs::write(&ip, image).unwrap();
    assert_integrity(&ip);

    // … but a non-empty in-memory destination cannot change its page size.
    let mut mem = Connection::open_memory().unwrap();
    mem.execute("CREATE TABLE keep(x)").unwrap();
    let err = Backup::new(&mut mem, "main", &src, "main")
        .unwrap()
        .step(-1)
        .unwrap_err();
    assert_eq!(
        err,
        Error::Error("attempt to write a readonly database".into())
    );
    assert!(mem.query("SELECT * FROM keep").is_ok());
}

#[test]
fn wal_source_and_wal_destination() {
    let (sp, dp) = (tmp("src3.db"), tmp("dst3.db"));
    let mut src = Connection::create(sp.to_str().unwrap()).unwrap();
    src.execute("PRAGMA journal_mode=WAL").unwrap();
    fill(&mut src, 120);
    src.execute("UPDATE t SET v = 'changed' WHERE id % 7 = 0")
        .unwrap();
    let mut dest = Connection::create(dp.to_str().unwrap()).unwrap();
    dest.execute("PRAGMA journal_mode=WAL").unwrap();
    dest.execute("CREATE TABLE gone(x)").unwrap();
    while Backup::new(&mut dest, "main", &src, "main")
        .unwrap()
        .step(-1)
        .unwrap()
        != BackupStep::Done
    {}
    assert_eq!(digest(&dest), digest(&src));
    assert_eq!(
        dest.query("PRAGMA journal_mode").unwrap().rows[0][0],
        Value::Text("wal".into())
    );
    drop(dest);
    drop(src);
    assert_integrity(&dp);
    if let Some(out) = sqlite3(&dp, "SELECT count(*) FROM t WHERE v = 'changed';") {
        assert_eq!(out, "18\n");
    }
}

#[test]
fn source_modified_between_steps_restarts() {
    let (sp, dp) = (tmp("src4.db"), tmp("dst4.db"));
    let mut src = Connection::create(sp.to_str().unwrap()).unwrap();
    fill(&mut src, 200);
    let mut other = Connection::open(sp.to_str().unwrap()).unwrap();
    let mut dest = Connection::create(dp.to_str().unwrap()).unwrap();
    {
        let mut b = Backup::new(&mut dest, "main", &src, "main").unwrap();
        assert_eq!(b.step(2).unwrap(), BackupStep::More);
        // Another connection commits to the source mid-backup.
        other
            .execute("INSERT INTO t VALUES(9999, 'late', x'01')")
            .unwrap();
        other.execute("DELETE FROM t WHERE id < 50").unwrap();
        while b.step(5).unwrap() == BackupStep::More {}
    }
    assert_eq!(digest(&dest), digest(&src));
    assert_eq!(
        dest.query("SELECT v FROM t WHERE id = 9999").unwrap().rows[0][0],
        Value::Text("late".into())
    );
    drop(dest);
    assert_integrity(&dp);
}

#[test]
fn busy_source_and_locked_destination() {
    let (sp, dp) = (tmp("src5.db"), tmp("dst5.db"));
    let mut src = Connection::create(sp.to_str().unwrap()).unwrap();
    fill(&mut src, 50);
    let mut dest = Connection::create(dp.to_str().unwrap()).unwrap();
    dest.execute("CREATE TABLE d(x)").unwrap();
    dest.execute("INSERT INTO d VALUES(1)").unwrap();
    let mut dest_peer = Connection::open(dp.to_str().unwrap()).unwrap();

    // The source has uncommitted writes: SQLITE_BUSY.
    src.execute("BEGIN").unwrap();
    src.execute("INSERT INTO t VALUES(500, 'pending', x'')")
        .unwrap();
    {
        let mut b = Backup::new(&mut dest, "main", &src, "main").unwrap();
        assert_eq!(b.step(-1).unwrap_err(), Error::Busy);
    }
    src.execute("ROLLBACK").unwrap();

    // Mid-backup the destination is write-locked against other connections,
    // and abandoning the backup leaves it unchanged.
    {
        let mut b = Backup::new(&mut dest, "main", &src, "main").unwrap();
        assert_eq!(b.step(1).unwrap(), BackupStep::More);
        assert!(dest_peer.execute("INSERT INTO d VALUES(2)").is_err());
        b.finish().unwrap();
    }
    dest_peer.execute("INSERT INTO d VALUES(3)").unwrap();
    assert_eq!(
        dest.query("SELECT group_concat(x) FROM d").unwrap().rows[0][0],
        Value::Text("1,3".into())
    );
    // A destination inside a transaction is "in use".
    dest.execute("BEGIN").unwrap();
    assert!(Backup::new(&mut dest, "main", &src, "main").is_err());
    dest.execute("COMMIT").unwrap();
    // An unknown database name.
    assert_eq!(
        Backup::new(&mut dest, "aux", &src, "main")
            .err()
            .unwrap()
            .to_string(),
        "error: unknown database aux"
    );
    drop(dest);
    drop(dest_peer);
    assert_integrity(&dp);
}

/// Any schema name works on either side (backup.c `findBtree`): attached
/// databases and `temp`, which is created on demand as a destination and
/// reads as empty as a source.
#[test]
fn attached_and_temp_databases() {
    let (ap, bp) = (tmp("att_src.db"), tmp("att_dst.db"));
    let mut a = Connection::open_memory().unwrap();
    a.execute(&format!("ATTACH '{}' AS aux", ap.display()))
        .unwrap();
    a.execute_batch(
        "CREATE TABLE aux.t(id INTEGER PRIMARY KEY, v TEXT);
         INSERT INTO aux.t SELECT value, 'v' || value FROM generate_series(1, 400);
         CREATE TEMP TABLE tt(x); INSERT INTO tt VALUES('temp row');",
    )
    .unwrap();
    let mut b = Connection::open_memory().unwrap();
    b.execute(&format!("ATTACH '{}' AS other", bp.display()))
        .unwrap();
    b.execute("CREATE TABLE other.junk(x)").unwrap();
    // aux (attached) -> other (attached), incrementally.
    {
        let mut bk = Backup::new(&mut b, "other", &a, "aux").unwrap();
        while bk.step(3).unwrap() == BackupStep::More {}
        bk.finish().unwrap();
    }
    assert_eq!(
        b.query("SELECT count(*), max(v) FROM other.t")
            .unwrap()
            .rows[0],
        [Value::Integer(400), Value::Text("v99".into())]
    );
    assert!(b.query("SELECT * FROM other.junk").is_err());
    // temp (source) -> main; main -> temp (destination, created on demand).
    {
        let mut bk = Backup::new(&mut b, "main", &a, "temp").unwrap();
        assert_eq!(bk.step(-1).unwrap(), BackupStep::Done);
    }
    assert_eq!(
        b.query("SELECT x FROM main.tt").unwrap().rows[0][0],
        Value::Text("temp row".into())
    );
    let mut c = Connection::open_memory().unwrap();
    {
        let mut bk = Backup::new(&mut c, "temp", &b, "other").unwrap();
        assert_eq!(bk.step(-1).unwrap(), BackupStep::Done);
    }
    assert_eq!(
        c.query("SELECT count(*) FROM temp.t").unwrap().rows[0][0],
        Value::Integer(400)
    );
    // A temp source that does not exist yet is an empty database.
    let fresh = Connection::open_memory().unwrap();
    {
        let mut bk = Backup::new(&mut c, "temp", &fresh, "temp").unwrap();
        assert_eq!(bk.step(-1).unwrap(), BackupStep::Done);
    }
    assert!(c.query("SELECT * FROM temp.t").is_err());
    drop(b);
    assert_integrity(&bp);
    if let Some(out) = sqlite3(&bp, "SELECT count(*) FROM t;") {
        assert_eq!(out, "400\n");
    }
}
