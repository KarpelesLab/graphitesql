//! Rows handed out as the program produces them (`Statement::query` /
//! `Rows::next`), as `sqlite3_step` does:
//!
//! - an `INSERT` / `UPDATE` / `DELETE … RETURNING` computes its rows before
//!   the first is handed out, but halts — commits in autocommit mode (the
//!   commit hook, the FTS modules' commit-time statements and their
//!   authorizer calls), sets `changes()` — only once stepped past its last
//!   row, or reset (dropped: `sqlite3VdbeHalt` commits then too);
//! - an `EXPLAIN` is stepped row by row, and the halt of the `EXPLAIN` of an
//!   INSERT / UPDATE / DELETE sets `changes()` to 0.
//!
//! The authorizer order is checked against the `sqlite3` CLI's `.auth on`
//! output; the C API side (other statements between the rows, a pending
//! COMMIT, …) is covered by `tests/capi/api_diff.c` against SQLite itself.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::cell::RefCell;
use std::process::Command;
use std::rc::Rc;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// `sql` (dot-commands included) run by the `sqlite3` CLI on a fresh
/// in-memory database.
fn sqlite3(sql: &str) -> String {
    use std::io::Write;
    let mut child = Command::new("sqlite3")
        .arg(":memory:")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let o = child.wait_with_output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

type Log = Rc<RefCell<Vec<String>>>;

fn hooked(db: &Connection) -> Log {
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let l = log.clone();
    db.register_commit_hook(move || {
        l.borrow_mut().push("commit".into());
        0
    });
    log
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r:?}"),
        Value::Text(t) => t.to_string(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

fn scratch(name: &str) -> String {
    let dir = std::env::temp_dir().join(format!("returning_steps-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p.to_str().unwrap().to_owned()
}

fn count(db: &Connection, sql: &str) -> i64 {
    match db.query(sql).unwrap().rows[0][0] {
        Value::Integer(n) => n,
        ref v => panic!("{v:?}"),
    }
}

#[test]
fn commit_hook_fires_past_the_last_row() {
    let path = scratch("hook.db");
    let mut db = Connection::create(&path).unwrap();
    db.execute("CREATE TABLE t(a INTEGER PRIMARY KEY, b)")
        .unwrap();
    let other = Connection::open(&path).unwrap();
    let log = hooked(&db);
    let mut st = db
        .prepare_mut("INSERT INTO t(b) VALUES('x'), ('y'), ('z') RETURNING a, b")
        .unwrap();
    let mut rows = st.query().unwrap();
    for want in ["1|x", "2|y", "3|z"] {
        let row = rows.next().unwrap().unwrap();
        let got: Vec<String> = row.to_vec().iter().map(text).collect();
        log.borrow_mut().push(got.join("|"));
        // Made, not committed: the other connection sees none of them.
        assert_eq!(count(&other, "SELECT count(*) FROM t"), 0);
        assert_eq!(count(rows.connection(), "SELECT count(*) FROM t"), 3);
        assert!(rows.connection().is_autocommit());
        // `changes()` is set by the halt.
        assert_eq!(rows.connection().changes(), 0, "{want}");
        assert_eq!(rows.connection().total_changes(), 0);
    }
    assert!(rows.next().unwrap().is_none());
    assert_eq!(rows.connection().changes(), 3);
    assert_eq!(rows.connection().total_changes(), 3);
    drop(rows);
    drop(st);
    assert_eq!(*log.borrow(), ["1|x", "2|y", "3|z", "commit"]);
    assert_eq!(count(&other, "SELECT count(*) FROM t"), 3);
    assert_eq!(
        db.query("PRAGMA integrity_check").unwrap().rows[0][0],
        Value::Text("ok".into())
    );
    drop((db, other));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn reset_after_the_first_row_commits() {
    let path = scratch("reset.db");
    let mut db = Connection::create(&path).unwrap();
    db.execute("CREATE TABLE t(a INTEGER PRIMARY KEY, b)")
        .unwrap();
    db.execute("INSERT INTO t(b) VALUES('x'), ('y'), ('z')")
        .unwrap();
    let other = Connection::open(&path).unwrap();
    let log = hooked(&db);
    let mut st = db
        .prepare_mut("UPDATE t SET b = b || '!' RETURNING b")
        .unwrap();
    for run in 1..=2 {
        let mut rows = st.query().unwrap();
        assert!(rows.next().unwrap().is_some());
        assert_eq!(log.borrow().len(), run - 1);
        // (`sqlite3_reset`: `sqlite3VdbeHalt` with no error commits.)
        drop(rows);
        assert_eq!(log.borrow().len(), run);
        assert_eq!(st.connection().changes(), 3);
        assert_eq!(st.connection().total_changes(), 3 + 3 * run as i64);
    }
    drop(st);
    let got: Vec<String> = other
        .query("SELECT b FROM t ORDER BY a")
        .unwrap()
        .rows
        .iter()
        .map(|r| text(&r[0]))
        .collect();
    assert_eq!(got, ["x!!", "y!!", "z!!"]);
    if sqlite3_available() {
        let want = sqlite3(
            "CREATE TABLE t(a INTEGER PRIMARY KEY, b); \
             INSERT INTO t(b) VALUES('x'), ('y'), ('z'); \
             UPDATE t SET b = b || '!' RETURNING b; \
             UPDATE t SET b = b || '!' RETURNING b; \
             SELECT b FROM t ORDER BY a;",
        );
        assert!(want.ends_with("x!!\ny!!\nz!!\n"), "{want}");
    }
    drop((db, other));
    let _ = std::fs::remove_file(&path);
}

#[test]
fn autocommit_state_while_rows_are_pending() {
    let mut db = Connection::open_memory().unwrap();
    db.execute("CREATE TABLE t(a)").unwrap();
    db.execute("BEGIN").unwrap();
    let log = hooked(&db);
    let mut st = db
        .prepare_mut("INSERT INTO t VALUES(1), (2) RETURNING a")
        .unwrap();
    let mut rows = st.query().unwrap();
    assert!(rows.next().unwrap().is_some());
    assert!(!rows.connection().is_autocommit());
    assert_eq!(rows.connection().changes(), 0);
    assert!(rows.next().unwrap().is_some());
    assert!(rows.next().unwrap().is_none());
    assert_eq!(rows.connection().changes(), 2);
    drop(rows);
    drop(st);
    // Inside the transaction nothing committed.
    assert!(log.borrow().is_empty());
    db.execute("COMMIT").unwrap();
    assert_eq!(*log.borrow(), ["commit"]);
    assert!(db.is_autocommit());

    // A deferred foreign key fails the step past the last row (the rows
    // were handed out), rolling the statement back.
    db.execute_batch(
        "PRAGMA foreign_keys=ON; CREATE TABLE p(id PRIMARY KEY); \
         CREATE TABLE c(x REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    )
    .unwrap();
    let mut st = db
        .prepare_mut("INSERT INTO c VALUES(1), (2) RETURNING x")
        .unwrap();
    let mut rows = st.query().unwrap();
    assert!(rows.next().unwrap().is_some());
    assert!(rows.next().unwrap().is_some());
    let e = rows.next().unwrap_err();
    assert!(
        e.to_string().contains("FOREIGN KEY constraint failed"),
        "{e}"
    );
    drop(rows);
    drop(st);
    assert_eq!(count(&db, "SELECT count(*) FROM c"), 0);
    assert_eq!(db.changes(), 0);
}

/// The `.auth on` lines of the `sqlite3` CLI and the rows, in order.
fn auth_order(module: &str) {
    if !sqlite3_available() {
        return;
    }
    const ACTIONS: [&str; 34] = [
        "",
        "CREATE_INDEX",
        "CREATE_TABLE",
        "CREATE_TEMP_INDEX",
        "CREATE_TEMP_TABLE",
        "CREATE_TEMP_TRIGGER",
        "CREATE_TEMP_VIEW",
        "CREATE_TRIGGER",
        "CREATE_VIEW",
        "DELETE",
        "DROP_INDEX",
        "DROP_TABLE",
        "DROP_TEMP_INDEX",
        "DROP_TEMP_TABLE",
        "DROP_TEMP_TRIGGER",
        "DROP_TEMP_VIEW",
        "DROP_TRIGGER",
        "DROP_VIEW",
        "INSERT",
        "PRAGMA",
        "READ",
        "SELECT",
        "TRANSACTION",
        "UPDATE",
        "ATTACH",
        "DETACH",
        "ALTER_TABLE",
        "REINDEX",
        "ANALYZE",
        "CREATE_VTABLE",
        "DROP_VTABLE",
        "FUNCTION",
        "SAVEPOINT",
        "RECURSIVE",
    ];
    let setup = format!("CREATE VIRTUAL TABLE f USING {module}(a); INSERT INTO f VALUES('x y');");
    let sql = "INSERT INTO f VALUES('a b'), ('c d') RETURNING a, rowid;";
    let want = sqlite3(&format!("{setup}\n.auth on\n{sql}"));

    let mut db = Connection::open_memory().unwrap();
    db.execute_batch(&setup).unwrap();
    let log: Log = Rc::new(RefCell::new(Vec::new()));
    let l = log.clone();
    db.set_authorizer(move |op, a1, a2, a3, a4| {
        let q = |s: Option<&str>| match s {
            Some(s) => format!("'{}'", s.replace('\'', "''")),
            None => "NULL".into(),
        };
        l.borrow_mut().push(format!(
            "authorizer: {} {} {} {} {} -> OK",
            ACTIONS[op as usize],
            q(a1),
            q(a2),
            q(a3),
            q(a4)
        ));
        0
    });
    let mut st = db.prepare_mut(sql).unwrap();
    let mut rows = st.query().unwrap();
    while let Some(row) = rows.next().unwrap() {
        let cells: Vec<String> = row.to_vec().iter().map(text).collect();
        log.borrow_mut().push(cells.join("|"));
    }
    drop(rows);
    drop(st);
    let mut got = log.borrow().join("\n");
    got.push('\n');
    assert_eq!(got, want, "{module}");
    db.set_authorizer(|_, _, _, _, _| 0);
    assert_eq!(count(&db, "SELECT count(*) FROM f"), 3);
}

#[test]
fn fts5_insert_returning_authorizer_order() {
    auth_order("fts5");
}

#[test]
fn fts4_insert_returning_authorizer_order() {
    auth_order("fts4");
}

#[test]
fn explain_is_stepped() {
    let mut db = Connection::open_memory().unwrap();
    db.execute("CREATE TABLE t(a)").unwrap();
    db.execute("INSERT INTO t VALUES(1)").unwrap();
    let whole = db.query("EXPLAIN INSERT INTO t VALUES(2)").unwrap();
    let mut st = db.prepare_mut("EXPLAIN INSERT INTO t VALUES(2)").unwrap();
    let mut rows = st.query().unwrap();
    let mut stepped = Vec::new();
    while let Some(r) = rows.next().unwrap() {
        // (Not running the INSERT.)
        assert_eq!(r.len(), 8);
        stepped.push(r.to_vec());
    }
    // The halt of the EXPLAIN of an INSERT, whose program counts its
    // changes, sets `changes()` to 0.
    assert_eq!(rows.connection().changes(), 0);
    drop(rows);
    assert_eq!(stepped, whole.rows);
    assert_eq!(count(st.connection(), "SELECT count(*) FROM t"), 1);
    drop(st);

    // Stepped once, then reset: halted too.
    db.execute("INSERT INTO t VALUES(3)").unwrap();
    assert_eq!(db.changes(), 1);
    let mut st = db.prepare_mut("EXPLAIN UPDATE t SET a = a + 1").unwrap();
    let mut rows = st.query().unwrap();
    assert!(rows.next().unwrap().is_some());
    assert_eq!(rows.connection().changes(), 1);
    drop(rows);
    assert_eq!(st.connection().changes(), 0);
    drop(st);
    // Never stepped: never ran, nothing halts.
    db.execute("INSERT INTO t VALUES(4)").unwrap();
    let mut st = db.prepare_mut("EXPLAIN QUERY PLAN DELETE FROM t").unwrap();
    drop(st.query().unwrap());
    assert_eq!(st.connection().changes(), 1);
    // ... and an EXPLAIN of a read leaves changes() alone.
    let mut st = db.prepare_mut("EXPLAIN SELECT * FROM t").unwrap();
    let mut rows = st.query().unwrap();
    while rows.next().unwrap().is_some() {}
    assert_eq!(rows.connection().changes(), 1);
}

#[test]
fn shared_cache_select_holds_its_table_lock_while_stepped() {
    use graphitesql::{Error, SharedCache};
    let cache = SharedCache::new();
    let mut a = Connection::open_shared(&cache).unwrap();
    let mut b = Connection::open_shared(&cache).unwrap();
    a.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(1), (2), (3)")
        .unwrap();
    {
        let mut st_a = a.prepare("SELECT x FROM t").unwrap();
        let mut rows = st_a.query().unwrap();
        assert!(rows.next().unwrap().is_some());
        // (SQLite: `database table is locked: t`, SQLITE_LOCKED_SHAREDCACHE.)
        match b.execute("INSERT INTO t VALUES(4)") {
            Err(Error::Locked(m)) => assert_eq!(m, "database table is locked: t"),
            r => panic!("{r:?}"),
        }
        while rows.next().unwrap().is_some() {}
        drop(rows);
        b.execute("INSERT INTO t VALUES(5)").unwrap();
        // Reset after a row: the lock goes with it.
        let mut rows = st_a.query().unwrap();
        assert!(rows.next().unwrap().is_some());
        drop(rows);
        b.execute("INSERT INTO t VALUES(6)").unwrap();
    }
    // A pending RETURNING holds its write lock until it halts.
    let mut st = a
        .prepare_mut("INSERT INTO t VALUES(7), (8) RETURNING x")
        .unwrap();
    let mut rows = st.query().unwrap();
    assert!(rows.next().unwrap().is_some());
    assert!(matches!(
        b.query("SELECT count(*) FROM t"),
        Err(Error::Locked(_))
    ));
    while rows.next().unwrap().is_some() {}
    drop(rows);
    drop(st);
    assert_eq!(count(&b, "SELECT count(*) FROM t"), 7);
}
