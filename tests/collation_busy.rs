//! Collating sequences and running statements, through the Rust API: a
//! sequence cannot be replaced or removed while a statement of the
//! connection runs (`SQLITE_BUSY`, "unable to delete/modify collation
//! sequence due to active statements"), and an index the planner stopped
//! using because the connection lacked its sequence stays unused after the
//! sequence is registered, until the schema is reloaded.
//!
//! The expected values are SQLite 3.55.0's, from the same sequences run
//! through the C API (`tests/capi/api_diff.c`, which `tests/capi/run.sh`
//! checks against the real library).

use graphitesql::{Connection, TextEncoding, Value};

const BUSY: &str = "unable to delete/modify collation sequence due to active statements";

fn busy(r: graphitesql::Result<impl core::fmt::Debug>) {
    let e = r.unwrap_err();
    assert_eq!(e.code(), 5, "{e}");
    assert!(e.to_string().contains(BUSY), "{e}");
}

#[test]
fn replace_while_running_is_busy() {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES('a'), ('b');")
        .unwrap();
    c.try_create_collation("x", |a, b| b.cmp(a)).unwrap();
    {
        let mut s = c.prepare("SELECT a FROM t").unwrap();
        let mut rows = s.query().unwrap();
        assert!(rows.next().unwrap().is_some());
        // New names are fine; existing ones (and the built-ins) are not.
        c.try_create_collation("y", |a, b| a.cmp(b)).unwrap();
        busy(c.try_create_collation("x", |a, b| a.cmp(b)));
        busy(c.try_create_collation("NOCASE", |a, b| a.cmp(b)));
        busy(
            c.try_create_collation_with_encoding("binary", TextEncoding::Utf16Be, |a, b| a.cmp(b)),
        );
        c.try_create_collation_with_encoding("x", TextEncoding::Utf16Le, |a, b| a.cmp(b))
            .unwrap();
        c.try_create_collation_with_encoding("rtrim", TextEncoding::Utf16Be, |a, b| a.cmp(b))
            .unwrap();
        busy(c.try_remove_collation("X"));
        busy(c.try_remove_collation_encoding("x", TextEncoding::Utf8));
        assert_eq!(c.try_remove_collation("missing"), Ok(false));
        // The infallible forms leave the registration unchanged.
        c.create_collation("x", |a, b| a.cmp(b));
        assert!(!c.remove_collation("x"));
        while rows.next().unwrap().is_some() {}
        // Finished: no longer running.
        c.try_create_collation("y", |a, b| b.cmp(a)).unwrap();
    }
    // `x` is still the reversing comparator.
    let r = c.query("SELECT a FROM t ORDER BY a COLLATE x").unwrap();
    assert_eq!(
        r.rows,
        [[Value::Text("b".into())], [Value::Text("a".into())]]
    );
    assert_eq!(c.try_remove_collation("x"), Ok(true));
    // A statement whose rows are dropped unread is reset.
    let s = c.prepare("SELECT a FROM t").unwrap();
    drop(s);
    c.try_create_collation("y", |a, b| a.cmp(b)).unwrap();
}

fn plan(c: &Connection) -> String {
    let r = c.query("EXPLAIN QUERY PLAN SELECT a FROM t").unwrap();
    match &r.rows[0][3] {
        Value::Text(t) => t.to_string(),
        v => panic!("{v:?}"),
    }
}

#[test]
fn deactivated_index_stays_until_reload() {
    let mut c = Connection::open_memory().unwrap();
    c.create_collation("mc", |a, b| b.cmp(a));
    c.execute_batch("CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2), (3, 4); CREATE INDEX i ON t(a COLLATE mc);")
        .unwrap();
    assert_eq!(plan(&c), "SCAN t USING COVERING INDEX i");
    assert!(c.remove_collation("mc"));
    assert_eq!(plan(&c), "SCAN t");
    // Registering the sequence again does not re-activate the index ...
    c.create_collation("mc", |a, b| b.cmp(a));
    assert_eq!(plan(&c), "SCAN t");
    // ... nor does DDL of this connection that leaves the index alone.
    c.execute("CREATE TABLE u(z)").unwrap();
    assert_eq!(plan(&c), "SCAN t");
    let r = c.query("SELECT a FROM t ORDER BY a COLLATE mc").unwrap();
    assert_eq!(r.rows, [[Value::Integer(1)], [Value::Integer(3)]]);
}

#[test]
fn reload_reactivates_the_index() {
    let dir = std::env::temp_dir().join(format!("graphite-coll-busy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("reload.db");
    let _ = std::fs::remove_file(&file);
    let file = file.to_str().unwrap();
    let mut a = Connection::create(file).unwrap();
    let b = Connection::open(file).unwrap();
    a.create_collation("mc", |x, y| y.cmp(x));
    a.execute_batch("CREATE TABLE t(a, b); INSERT INTO t VALUES(1, 2), (3, 4); CREATE INDEX i ON t(a COLLATE mc);")
        .unwrap();
    assert_eq!(plan(&b), "SCAN t");
    b.create_collation("mc", |x, y| y.cmp(x));
    assert_eq!(plan(&b), "SCAN t");
    // Another connection's schema change: `b` reloads its schema.
    a.execute("CREATE TABLE u(z)").unwrap();
    b.query("SELECT count(*) FROM u").unwrap();
    assert_eq!(plan(&b), "SCAN t USING COVERING INDEX i");
    drop((a, b));
    let _ = std::fs::remove_dir_all(&dir);
}
