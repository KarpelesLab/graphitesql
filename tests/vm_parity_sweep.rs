//! VM parity sweep: behaviours the SQLite-port VM (`src/vm`) must share
//! with the real `sqlite3` 3.55.0 before it becomes the default engine.
//!
//! * shared-cache connections take table locks: their programs carry
//!   `OP_TableLock` (`sqlite3TableLock` / `codeTableLocks`), byte-identical
//!   to sqlite3's `EXPLAIN` on a `cache=shared` database, while ordinary
//!   connections' programs carry none;
//! * the locks are enforced when the program runs on the VM.

#![cfg(feature = "std")]

use graphitesql::{Connection, Error, SharedCache, Value};
use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

const SCHEMA: &str = "\
CREATE TABLE t(a INTEGER PRIMARY KEY, b, c TEXT);
CREATE INDEX tb ON t(b);
CREATE TABLE u(x, y);
CREATE INDEX ux ON u(x);
CREATE TABLE p(id INTEGER PRIMARY KEY, v UNIQUE);
CREATE TABLE ch(k, pid REFERENCES p(v));
CREATE TRIGGER tr AFTER INSERT ON u BEGIN INSERT INTO t(b) VALUES(new.x); END;
";

/// Statements whose shared-cache bytecode must match sqlite3's.
const CORPUS: &[&str] = &[
    "SELECT * FROM t",
    "SELECT b FROM t WHERE b > 3",
    "SELECT count(*) FROM u",
    "SELECT * FROM t WHERE b IN (SELECT x FROM u)",
    "SELECT * FROM t, u WHERE t.b = u.x",
    "INSERT INTO t VALUES(1, 2, 'x')",
    "INSERT INTO u VALUES(1, 2)",
    "INSERT INTO t SELECT * FROM t",
    "UPDATE t SET c = 'y' WHERE a = 1",
    "DELETE FROM u WHERE x = 3",
    "DELETE FROM u",
    "INSERT INTO ch VALUES(1, 2)",
];

fn render(rows: &[Vec<Value>]) -> String {
    let mut out = String::new();
    for r in rows {
        let f: Vec<String> = r
            .iter()
            .map(|v| match v {
                Value::Null => String::new(),
                Value::Integer(i) => i.to_string(),
                Value::Text(t) => t.to_string(),
                other => format!("{other:?}"),
            })
            .collect();
        out.push_str(&f.join("|"));
        out.push('\n');
    }
    out
}

fn oracle_explain(sql: &str, fk: bool) -> String {
    let mut script = String::from(".explain off\n");
    if fk {
        script.push_str("PRAGMA foreign_keys=ON;\n");
    }
    script.push_str(SCHEMA);
    script.push_str(&format!("EXPLAIN {sql};\n"));
    let mut child = Command::new("sqlite3")
        .arg("file:vmsweep?mode=memory&cache=shared")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn shared_cache_explain_matches_sqlite3() {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not found; skipping");
        return;
    }
    for fk in [false, true] {
        let cache = SharedCache::new();
        let mut c = Connection::open_shared(&cache).unwrap();
        c.set_use_vm(true);
        if fk {
            c.execute("PRAGMA foreign_keys=ON").unwrap();
        }
        c.execute_batch(SCHEMA).unwrap();
        for sql in CORPUS {
            let want = oracle_explain(sql, fk);
            assert!(want.contains("TableLock"), "oracle locks for {sql}");
            let got = c.query(&format!("EXPLAIN {sql}")).unwrap();
            assert_eq!(render(&got.rows), want, "EXPLAIN {sql} (fk={fk})");
        }
    }
}

#[test]
fn ordinary_connections_take_no_table_locks() {
    let mut c = Connection::open_memory().unwrap();
    c.set_use_vm(true);
    c.execute_batch(SCHEMA).unwrap();
    for sql in CORPUS {
        let got = c.query(&format!("EXPLAIN {sql}")).unwrap();
        assert!(
            !render(&got.rows).contains("TableLock"),
            "no OP_TableLock for {sql}"
        );
    }
}

fn locked(r: graphitesql::Result<impl std::fmt::Debug>) -> String {
    match r {
        Err(Error::Locked(m)) => m,
        other => panic!("expected SQLITE_LOCKED, got {other:?}"),
    }
}

#[test]
fn table_locks_enforced_on_the_vm() {
    let cache = SharedCache::new();
    let mut c0 = Connection::open_shared(&cache).unwrap();
    let mut c1 = Connection::open_shared(&cache).unwrap();
    c0.set_use_vm(true);
    c1.set_use_vm(true);
    c0.execute_batch("CREATE TABLE t(x); CREATE TABLE u(y); INSERT INTO t VALUES(1);")
        .unwrap();
    c1.refresh_schema().unwrap();
    assert!(c1.vm_compiles("SELECT count(*) FROM t"));
    c0.execute("BEGIN").unwrap();
    c0.execute("INSERT INTO t VALUES(2)").unwrap();
    // The writer's table is locked for the other connection's readers.
    assert_eq!(
        locked(c1.query("SELECT count(*) FROM t")),
        "database table is locked: t"
    );
    assert_eq!(
        c1.query("SELECT count(*) FROM u").unwrap().rows,
        [[Value::Integer(0)]]
    );
    // A read inside a transaction holds a read lock against the writer.
    c0.execute("COMMIT").unwrap();
    c1.execute("BEGIN").unwrap();
    assert_eq!(
        c1.query("SELECT count(*) FROM t").unwrap().rows,
        [[Value::Integer(2)]]
    );
    assert_eq!(
        locked(c0.execute("INSERT INTO t VALUES(3)")),
        "database table is locked: t"
    );
    c1.execute("COMMIT").unwrap();
    c0.execute("INSERT INTO t VALUES(3)").unwrap();
    // read_uncommitted skips the read lock (a dirty read).
    c0.execute("BEGIN").unwrap();
    c0.execute("INSERT INTO t VALUES(4)").unwrap();
    c1.execute("PRAGMA read_uncommitted=1").unwrap();
    assert_eq!(
        c1.query("SELECT count(*) FROM t").unwrap().rows,
        [[Value::Integer(4)]]
    );
    c0.execute("ROLLBACK").unwrap();
    assert_eq!(
        c0.query("PRAGMA integrity_check").unwrap().rows,
        [[Value::Text("ok".into())]]
    );
}

/// Session scripts: `(setup, recorded statements)`. Their changesets (taken
/// from the legacy engine, which the session differential suite checks
/// against SQLite's session extension) must come out the same when the DML
/// runs on the VM, which feeds the session through its pre-update hook.
const SESSION_CASES: &[(&str, &str)] = &[
    (
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);",
        "INSERT INTO t VALUES(1, 'x', 2.5); INSERT INTO t(b) VALUES(NULL); \
         UPDATE t SET c = 7 WHERE a = 1; DELETE FROM t WHERE a = 2;",
    ),
    (
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b); INSERT INTO t VALUES(1, 1), (2, 2);",
        "UPDATE t SET a = a + 10; DELETE FROM t;",
    ),
    (
        "CREATE TABLE t(k TEXT PRIMARY KEY, v); INSERT INTO t VALUES('a', 1);",
        "UPDATE t SET v = v + 1; INSERT INTO t VALUES('b', x'00ff');",
    ),
    (
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b); INSERT INTO t VALUES(1, 1); \
         ALTER TABLE t ADD COLUMN c DEFAULT 'dflt';",
        "UPDATE t SET b = 2; DELETE FROM t;",
    ),
    (
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b); CREATE TABLE log(id INTEGER PRIMARY KEY, x); \
         CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO log(x) VALUES(new.b); END;",
        "INSERT INTO t VALUES(1, 'via trigger');",
    ),
];

fn session_changeset(c: &mut Connection, setup: &str, sql: &str) -> String {
    c.execute_batch(setup).unwrap();
    let session = c.create_session();
    session.attach();
    for stmt in sql.split(';').filter(|s| !s.trim().is_empty()) {
        assert!(c.vm_compiles(stmt), "runs on the VM: {stmt}");
        c.execute(stmt).unwrap();
    }
    let bytes = c.session_changeset(&session).unwrap();
    bytes.iter().map(|x| format!("{x:02x}")).collect()
}

#[test]
fn sessions_record_vm_dml() {
    const WANT: &[&str] = &[
        SESSION_WANT_0,
        SESSION_WANT_1,
        SESSION_WANT_2,
        SESSION_WANT_3,
        SESSION_WANT_4,
    ];
    for ((setup, sql), want) in SESSION_CASES.iter().zip(WANT) {
        let mut c = Connection::open_memory().unwrap();
        c.set_use_vm(true);
        assert_eq!(session_changeset(&mut c, setup, sql), *want, "{sql}");
        assert_eq!(
            c.query("PRAGMA integrity_check").unwrap().rows,
            [[Value::Text("ok".into())]]
        );
    }
}

const SESSION_WANT_0: &str = "540301000074001200010000000000000001030178010000000000000007";
const SESSION_WANT_1: &str =
    "54020100740009000100000000000000010100000000000000010900010000000000000002010000000000000002";
const SESSION_WANT_2: &str =
    "5402010074001200030162040200ff170003016101000000000000000100010000000000000002";
const SESSION_WANT_3: &str = "540301000074000900010000000000000001010000000000000001030464666c74";
const SESSION_WANT_4: &str = "5402010074001200010000000000000001030b7669612074726967676572540201006c6f67001201010000000000000001030b7669612074726967676572";
