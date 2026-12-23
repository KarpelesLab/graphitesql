//! A connection opens its file lazily (at the first statement that needs
//! it): pragmas that reach the b-tree without reading the schema —
//! `journal_mode`, `wal_checkpoint`, `page_count`, `encoding` — open it
//! first, so they act on the file and not on the placeholder.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};

fn tmp(tag: &str) -> String {
    let d = std::env::temp_dir().join(format!("gsql-lazy-pragma-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d.join("t.db").to_string_lossy().into_owned()
}

#[test]
fn first_statement_pragmas_reach_the_file() {
    let db = tmp("jm");
    {
        let mut c = Connection::create(&db).unwrap();
        c.execute_batch("PRAGMA encoding='UTF-16le'; CREATE TABLE t(x); INSERT INTO t VALUES(1)")
            .unwrap();
    }
    let c = Connection::open(&db).unwrap();
    assert_eq!(
        c.query("PRAGMA encoding").unwrap().rows[0][0],
        Value::Text("UTF-16le".into())
    );
    let mut c = Connection::open(&db).unwrap();
    assert_eq!(
        c.query("PRAGMA page_count").unwrap().rows[0][0],
        Value::Integer(2)
    );
    let mut c2 = Connection::open(&db).unwrap();
    let r = c2.execute_pragma("PRAGMA journal_mode=wal", &Default::default());
    assert_eq!(r.unwrap().rows[0][0], Value::Text("wal".into()));
    drop(c2);
    c.execute("INSERT INTO t VALUES(2)").unwrap();
    drop(c);
    let c = Connection::open(&db).unwrap();
    assert_eq!(
        c.query("PRAGMA journal_mode").unwrap().rows[0][0],
        Value::Text("wal".into())
    );
    assert_eq!(
        c.query("SELECT count(*) FROM t").unwrap().rows[0][0],
        Value::Integer(2)
    );
}
