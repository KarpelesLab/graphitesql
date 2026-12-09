//! Rollback-journal modes: after a commit the `-journal` file must be in the
//! state SQLite leaves it in — deleted (DELETE), empty (TRUNCATE), or present
//! with a zeroed header (PERSIST) — and MEMORY/OFF must not write one. The
//! data must survive and the file must pass sqlite3's `integrity_check`.

#![cfg(feature = "std")]

use std::process::Command;

use graphitesql::{Connection, Value};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn tmp(name: &str) -> String {
    let mut p = std::env::temp_dir();
    p.push(format!("graphite_jmode_{}_{}.db", std::process::id(), name));
    p.to_string_lossy().into_owned()
}

fn remove(db: &str) {
    for s in ["", "-journal", "-wal"] {
        let _ = std::fs::remove_file(format!("{db}{s}"));
    }
}

/// The journal's state after `sql` ran: `None` if absent, else its bytes.
fn journal_after(db: &str, run: &dyn Fn(&str)) -> Option<Vec<u8>> {
    remove(db);
    run(db);
    std::fs::read(format!("{db}-journal")).ok()
}

const WORK: &str = "CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT);
INSERT INTO t VALUES(1,'one'),(2,'two');
UPDATE t SET b='uno' WHERE a=1;
INSERT INTO t SELECT a+10, b FROM t;";

fn check_mode(mode: &str) {
    let g = tmp(&format!("{mode}_g"));
    let s = tmp(&format!("{mode}_s"));
    let setup = format!("PRAGMA journal_mode={mode};");

    let graphite = |db: &str| {
        let vfs = graphitesql::vfs::std_file::StdVfs::new();
        let mut c = Connection::create_vfs(&vfs, db, 4096).unwrap();
        c.execute(&setup).unwrap();
        let r = c.query("PRAGMA journal_mode").unwrap();
        assert_eq!(r.rows[0][0], Value::Text(mode.into()), "{mode}: mode set");
        c.execute_batch(WORK).unwrap();
        let r = c.query("PRAGMA journal_mode").unwrap();
        assert_eq!(
            r.rows[0][0],
            Value::Text(mode.into()),
            "{mode}: mode sticks"
        );
    };
    let gj = journal_after(&g, &graphite);

    let have_oracle = sqlite3_available();
    if have_oracle {
        let sqlite = |db: &str| {
            let out = Command::new("sqlite3")
                .arg(db)
                .arg(format!("{setup}\n{WORK}"))
                .output()
                .unwrap();
            assert!(out.status.success());
        };
        let sj = journal_after(&s, &sqlite);
        match (&sj, &gj) {
            (None, None) => {}
            (Some(a), Some(b)) => {
                assert_eq!(a.len(), b.len(), "{mode}: journal sizes differ");
                if !a.is_empty() {
                    assert_eq!(&a[..28], &[0u8; 28], "{mode}: sqlite3 header");
                    assert_eq!(&b[..28], &[0u8; 28], "{mode}: zeroed journal header");
                }
            }
            _ => panic!("{mode}: journal presence differs: sqlite3 {sj:?} vs graphitesql"),
        }
        let out = Command::new("sqlite3")
            .arg(&g)
            .arg("PRAGMA integrity_check; SELECT group_concat(a||b) FROM t;")
            .output()
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "ok\n1uno,2two,11uno,12two",
            "{mode}: content"
        );
    }
    remove(&g);
    remove(&s);
}

#[test]
fn delete_mode_removes_the_journal() {
    check_mode("delete");
}

#[test]
fn truncate_mode_empties_the_journal() {
    check_mode("truncate");
}

#[test]
fn persist_mode_zeroes_the_journal_header() {
    check_mode("persist");
}

#[test]
fn off_mode_writes_no_journal() {
    check_mode("off");
}

#[test]
fn memory_mode_writes_no_journal() {
    check_mode("memory");
}

/// A PERSIST journal left behind does not confuse the next transaction or a
/// later reopen: the stale tail is never replayed.
#[test]
fn persist_journal_reused_across_transactions() {
    let db = tmp("persist_reuse");
    remove(&db);
    {
        let vfs = graphitesql::vfs::std_file::StdVfs::new();
        let mut c = Connection::create_vfs(&vfs, &db, 4096).unwrap();
        c.execute("PRAGMA journal_mode=persist").unwrap();
        c.execute("CREATE TABLE t(a INTEGER PRIMARY KEY, b BLOB)")
            .unwrap();
        c.execute("INSERT INTO t SELECT value, zeroblob(3000) FROM generate_series(1,200)")
            .unwrap();
        // A smaller transaction over the larger persisted journal.
        c.execute("UPDATE t SET b=x'01' WHERE a=7").unwrap();
    }
    let c = Connection::open(&db).unwrap();
    let r = c
        .query("SELECT count(*), hex((SELECT b FROM t WHERE a=7)) FROM t")
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(200));
    assert_eq!(r.rows[0][1], Value::Text("01".into()));
    let r = c.query("PRAGMA integrity_check").unwrap();
    assert_eq!(r.rows[0][0], Value::Text("ok".into()));
    drop(c);
    remove(&db);
}
