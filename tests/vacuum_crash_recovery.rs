//! Crash safety of an in-place `VACUUM`.
//!
//! SQLite's `VACUUM` builds a compact copy in a scratch database and then copies
//! it over the main database *inside an ordinary write transaction*
//! (`sqlite3BtreeCopyFile`), so the rewrite is journaled (rollback mode) or
//! appended to the `-wal` (WAL mode) like any other commit. A power loss at any
//! instant therefore leaves either the old or the new image — never a torn mix.
//!
//! This suite drives `VACUUM` through a fault-injecting VFS that "kills" every
//! file at the Nth mutating I/O operation (write / truncate / sync, counted
//! across the database, its journal and its `-wal`), optionally tearing the
//! fatal write in half. It sweeps every injection point of a clean VACUUM, in
//! both journal modes, then reopens with a clean `StdVfs` and asserts:
//!   (a) `PRAGMA integrity_check` is `ok` (also via the real `sqlite3` when on
//!       `PATH`);
//!   (b) the logical contents are unchanged (VACUUM never changes them);
//!   (c) the file is either the old image (its free pages intact) or the new,
//!       compacted one (no free pages).

#![cfg(feature = "std")]

use graphitesql::vfs::std_file::StdVfs;
use graphitesql::vfs::{File, LockLevel, OpenFlags, Vfs};
use graphitesql::{Connection, Value};
use std::cell::Cell;
use std::process::Command;
use std::rc::Rc;

/// When the fault trips: the `nth` mutating op (1-based) across all files of
/// the database, optionally tearing that op if it is a write.
#[derive(Clone, Copy, Debug)]
struct Plan {
    nth: u32,
    torn: bool,
}

#[derive(Default)]
struct State {
    /// Only ops issued once armed (i.e. by the VACUUM itself) are counted.
    armed: Cell<bool>,
    seen: Cell<u32>,
    dead: Cell<bool>,
}

struct FaultVfs {
    inner: StdVfs,
    plan: Option<Plan>,
    state: Rc<State>,
}

impl Vfs for FaultVfs {
    fn open(&self, path: &str, flags: OpenFlags) -> graphitesql::Result<Box<dyn File>> {
        let inner = self.inner.open(path, flags)?;
        Ok(Box::new(FaultFile {
            inner,
            plan: self.plan,
            state: Rc::clone(&self.state),
        }))
    }
    fn delete(&self, path: &str) -> graphitesql::Result<()> {
        // After the crash nothing reaches the disk — not even an unlink.
        if self.state.dead.get() {
            return Ok(());
        }
        self.inner.delete(path)
    }
    fn exists(&self, path: &str) -> graphitesql::Result<bool> {
        self.inner.exists(path)
    }
}

struct FaultFile {
    inner: Box<dyn File>,
    plan: Option<Plan>,
    state: Rc<State>,
}

fn dead() -> graphitesql::Error {
    graphitesql::Error::Io("fault-injected crash".into())
}

impl FaultFile {
    /// Count one mutating op; `Ok(true)` when this op is the fatal one.
    fn gate(&self) -> graphitesql::Result<bool> {
        if self.state.dead.get() {
            return Err(dead());
        }
        if !self.state.armed.get() {
            return Ok(false);
        }
        let n = self.state.seen.get() + 1;
        self.state.seen.set(n);
        Ok(self.plan.is_some_and(|p| p.nth == n))
    }
}

impl File for FaultFile {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> graphitesql::Result<()> {
        if self.state.dead.get() {
            return Err(dead());
        }
        self.inner.read_exact_at(buf, offset)
    }
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> graphitesql::Result<()> {
        if self.gate()? {
            if self.plan.is_some_and(|p| p.torn) && buf.len() > 1 {
                self.inner.write_all_at(&buf[..buf.len() / 2], offset)?;
            }
            self.state.dead.set(true);
            return Err(dead());
        }
        self.inner.write_all_at(buf, offset)
    }
    fn truncate(&mut self, size: u64) -> graphitesql::Result<()> {
        if self.gate()? {
            self.state.dead.set(true);
            return Err(dead());
        }
        self.inner.truncate(size)
    }
    fn sync(&mut self) -> graphitesql::Result<()> {
        if self.gate()? {
            self.state.dead.set(true);
            return Err(dead());
        }
        self.inner.sync()
    }
    fn size(&self) -> graphitesql::Result<u64> {
        if self.state.dead.get() {
            return Err(dead());
        }
        self.inner.size()
    }
    fn lock(&self, level: LockLevel) -> graphitesql::Result<()> {
        self.inner.lock(level)
    }
    fn unlock(&self, level: LockLevel) -> graphitesql::Result<()> {
        self.inner.unlock(level)
    }
}

struct Scratch {
    dir: std::path::PathBuf,
}

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir()
            .join(format!("gsql-vaccrash-{}", std::process::id()))
            .join(tag);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Scratch { dir }
    }
    fn path(&self, name: &str) -> String {
        self.dir.join(name).to_str().unwrap().to_string()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn one(conn: &Connection, sql: &str) -> String {
    sql.split(';')
        .filter(|q| !q.trim().is_empty())
        .map(|q| one_stmt(conn, q))
        .collect::<Vec<_>>()
        .join("\n")
}

fn one_stmt(conn: &Connection, sql: &str) -> String {
    let res = conn.query(sql).unwrap();
    res.rows
        .iter()
        .map(|r| {
            r.iter()
                .map(|v| match v {
                    Value::Null => "NULL".to_string(),
                    Value::Integer(i) => i.to_string(),
                    Value::Real(f) => f.to_string(),
                    Value::Text(s) => s.to_string(),
                    Value::Blob(b) => format!("blob:{}", b.len()),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The logical contents VACUUM must preserve.
const CONTENT: &str = "SELECT count(*), sum(a), sum(length(b)), group_concat(c, ',') FROM \
                       (SELECT * FROM t ORDER BY a); SELECT count(*) FROM t INDEXED BY tb \
                       WHERE b > ''; PRAGMA user_version";

/// Build a database with plenty of free pages (so VACUUM visibly shrinks it).
/// Returns `(contents, freelist_count)` before the VACUUM.
fn build(db: &str, wal: bool) -> (String, String) {
    let vfs = StdVfs::new();
    let mut c = Connection::create_vfs(&vfs, db, 1024).unwrap();
    c.execute_batch(
        "PRAGMA user_version=42;
         CREATE TABLE t(a INTEGER PRIMARY KEY, b TEXT, c INT);
         CREATE INDEX tb ON t(b);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<300)
         INSERT INTO t SELECT i, printf('%.*c', 40 + i % 60, 'x') || i, i * 7 FROM n;
         DELETE FROM t WHERE a % 3 <> 0;",
    )
    .unwrap();
    if wal {
        c.execute("PRAGMA journal_mode=WAL").unwrap();
        // Leave committed frames so the next open runs in the WAL write path.
        c.execute("UPDATE t SET c = c + 1 WHERE a = 3").unwrap();
    }
    let content = one(&c, CONTENT);
    let free = one(&c, "PRAGMA freelist_count");
    assert_ne!(free, "0", "the seed database should have free pages");
    (content, free)
}

/// Run VACUUM through a `FaultVfs` armed with `plan`. Returns the number of
/// mutating ops the VACUUM issued and whether it succeeded.
fn vacuum_through(db: &str, plan: Option<Plan>) -> (u32, bool) {
    let vfs = FaultVfs {
        inner: StdVfs::new(),
        plan,
        state: Rc::new(State::default()),
    };
    let mut conn = Connection::open_vfs(&vfs, db).unwrap();
    vfs.state.armed.set(true);
    let ok = conn.execute("VACUUM").is_ok();
    vfs.state.armed.set(false);
    drop(conn);
    (vfs.state.seen.get(), ok)
}

fn have_sqlite3() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Reopen cleanly and check the invariants. Returns whether the VACUUM's new
/// image is the one that survived.
fn check_recovered(db: &str, content: &str, free_before: &str, what: &str) -> bool {
    let vfs = StdVfs::new();
    let mut c = Connection::open_vfs(&vfs, db).unwrap();
    assert_eq!(one(&c, "PRAGMA integrity_check"), "ok", "{what}");
    assert_eq!(one(&c, CONTENT), content, "{what}: contents changed");
    let free = one(&c, "PRAGMA freelist_count");
    assert!(
        free == free_before || free == "0",
        "{what}: freelist_count {free} is neither the old ({free_before}) nor the new (0)"
    );
    // Fold any WAL into the main file so the real sqlite3 reads it directly.
    let _ = c.execute("PRAGMA wal_checkpoint(TRUNCATE)");
    drop(c);
    if have_sqlite3() {
        let out = Command::new("sqlite3")
            .arg(db)
            .arg("PRAGMA integrity_check")
            .output()
            .expect("spawn sqlite3");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            "ok",
            "{what}: sqlite3 integrity_check: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    free == "0"
}

fn sweep(wal: bool) {
    let mode = if wal { "wal" } else { "rollback" };
    // A clean run first: how many mutating ops does the VACUUM issue?
    let total = {
        let s = Scratch::new(&format!("{mode}_clean"));
        let db = s.path("t.db");
        let (content, free) = build(&db, wal);
        let (ops, ok) = vacuum_through(&db, None);
        assert!(ok, "clean VACUUM failed");
        assert!(check_recovered(&db, &content, &free, "clean run"));
        ops
    };
    assert!(total > 3, "VACUUM issued too few ops ({total})");
    let (mut old, mut new) = (0, 0);
    for nth in 1..=total {
        for torn in [false, true] {
            let s = Scratch::new(&format!("{mode}_{nth}_{torn}"));
            let db = s.path("t.db");
            let (content, free) = build(&db, wal);
            let (_, ok) = vacuum_through(&db, Some(Plan { nth, torn }));
            let what = format!("{mode} crash at op {nth}/{total} torn={torn}");
            let is_new = check_recovered(&db, &content, &free, &what);
            if !ok {
                if is_new {
                    new += 1;
                } else {
                    old += 1;
                }
            }
        }
    }
    // Both outcomes must actually occur across the sweep: early crashes roll
    // back, crashes after the commit point keep the new image.
    assert!(old > 0, "{mode}: no crash point recovered the old image");
    assert!(new > 0 || wal, "{mode}: no crash point kept the new image");
}

#[test]
fn vacuum_crash_rollback_journal_mode() {
    sweep(false);
}

#[test]
fn vacuum_crash_wal_mode() {
    sweep(true);
}
