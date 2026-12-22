//! The row-at-a-time query API: `Connection::prepare`, `Statement::query`,
//! `Rows::next` and the `Row` accessors.

use graphitesql::{Connection, Error, Params, Value, ValueRef};

fn db() -> Connection {
    let mut db = Connection::open_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);\
         INSERT INTO t VALUES(1,'one',1.5),(2,x'00ff',NULL),(3,'three',7);",
    )
    .unwrap();
    db
}

#[test]
fn steps_rows_with_borrowed_columns() {
    let db = db();
    let mut stmt = db.prepare("SELECT a, b, c FROM t ORDER BY a").unwrap();
    assert_eq!(stmt.sql(), "SELECT a, b, c FROM t ORDER BY a");
    let mut rows = stmt.query().unwrap();
    assert_eq!(rows.columns(), ["a", "b", "c"]);
    assert_eq!(rows.column_count(), 3);
    let row = rows.next().unwrap().unwrap();
    assert_eq!(row.len(), 3);
    assert_eq!(row.get_ref(0), Some(ValueRef::Integer(1)));
    assert_eq!(row.get_ref(1), Some(ValueRef::Text("one")));
    assert_eq!(row.get_ref(2), Some(ValueRef::Real(1.5)));
    assert_eq!(row.get_ref(3), None);
    assert_eq!(row.get_bytes(1), Some(&b"one"[..]));
    assert_eq!(row.get_bytes(0), None);
    let row = rows.next().unwrap().unwrap();
    assert_eq!(row.get_ref(1), Some(ValueRef::Blob(&[0, 0xff])));
    assert_eq!(row.get_ref(2), Some(ValueRef::Null));
    assert_eq!(row.get(1), Some(Value::Blob(vec![0, 0xff])));
    let row = rows.next().unwrap().unwrap();
    assert_eq!(
        row.to_vec(),
        vec![
            Value::Integer(3),
            Value::Text("three".into()),
            Value::Integer(7)
        ]
    );
    assert!(rows.next().unwrap().is_none());
    assert!(rows.next().unwrap().is_none());
    // The column names outlive the last row.
    assert_eq!(rows.columns(), ["a", "b", "c"]);
}

#[test]
fn rows_before_a_runtime_error_then_the_error() {
    let db = db();
    let sql = "SELECT column1, CASE WHEN column1=3 THEN json('{') END \
               FROM (VALUES(1),(2),(3),(4))";
    let mut stmt = db.prepare(sql).unwrap();
    let mut rows = stmt.query().unwrap();
    let mut seen = Vec::new();
    let err = loop {
        match rows.next() {
            Ok(Some(r)) => seen.push(r.get(0).unwrap()),
            Ok(None) => panic!("no error"),
            Err(e) => break e,
        }
    };
    assert_eq!(seen, [Value::Integer(1), Value::Integer(2)]);
    assert_eq!(err.to_string(), "error: malformed JSON");
    // Finished: no more rows.
    assert!(rows.next().unwrap().is_none());
    // `query` reports the same error and no rows.
    assert_eq!(
        db.query(sql).unwrap_err().to_string(),
        "error: malformed JSON"
    );
}

#[test]
fn rerun_with_new_bindings() {
    let db = db();
    let mut stmt = db
        .prepare("SELECT b FROM t WHERE a = ?1 OR a = :k")
        .unwrap();
    let mut got = Vec::new();
    for i in 1..=3 {
        stmt.bind(1, Value::Integer(i)).unwrap();
        let mut rows = stmt.query().unwrap();
        while let Some(r) = rows.next().unwrap() {
            got.push(r.get(0).unwrap());
        }
    }
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], Value::Text("one".into()));
    stmt.clear_bindings();
    stmt.bind_name(":k", Value::Integer(3));
    let mut rows = stmt.query().unwrap();
    assert_eq!(
        rows.next().unwrap().unwrap().get(0),
        Some(Value::Text("three".into()))
    );
    drop(rows);
    let mut p = Params::default();
    p.positional.push(Value::Integer(1));
    stmt.bind_params(&p);
    let mut rows = stmt.query().unwrap();
    assert_eq!(
        rows.next().unwrap().unwrap().get_ref(0),
        Some(ValueRef::Text("one"))
    );
    assert!(rows.next().unwrap().is_none());
    drop(rows);
    assert!(matches!(stmt.bind(0, Value::Null), Err(Error::Error(_))));
}

#[test]
fn matches_query_on_every_kind_of_statement() {
    let db = db();
    for sql in [
        "SELECT * FROM t",
        "SELECT a, b FROM t WHERE a > 1 ORDER BY b DESC",
        "SELECT count(*), group_concat(b) FROM t",
        "VALUES(1, 'x'), (2, NULL)",
        "WITH c(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM c WHERE x<50) SELECT x FROM c",
        "PRAGMA table_info(t)",
        "EXPLAIN SELECT * FROM t",
        "EXPLAIN QUERY PLAN SELECT * FROM t WHERE a = 1",
        "SELECT zeroblob(3), 'a' || x'ff'",
        "SELECT 1 WHERE 0",
    ] {
        let want = db.query(sql).unwrap();
        let mut stmt = db.prepare(sql).unwrap();
        let mut rows = stmt.query().unwrap();
        assert_eq!(rows.columns(), want.columns, "{sql}");
        let mut got = Vec::new();
        while let Some(r) = rows.next().unwrap() {
            got.push(r.to_vec());
        }
        assert_eq!(got, want.rows, "{sql}");
    }
}

#[test]
fn zeroblob_and_non_utf8_text() {
    let db = db();
    let mut stmt = db
        .prepare("SELECT zeroblob(3), CAST(x'ff41' AS TEXT)")
        .unwrap();
    let mut rows = stmt.query().unwrap();
    let r = rows.next().unwrap().unwrap();
    assert_eq!(r.get_ref(0), Some(ValueRef::Blob(&[0, 0, 0])));
    assert_eq!(r.get_bytes(0), Some(&[0u8, 0, 0][..]));
    assert_eq!(r.get_bytes(1), Some(&[0xffu8, 0x41][..]));
    assert_eq!(
        r.get(1),
        Some(Value::Text(graphitesql::Text::from_bytes(vec![0xff, 0x41])))
    );
}

#[test]
fn errors_at_prepare_and_at_start() {
    let db = db();
    // A syntax error is reported by `prepare`, located like `query`'s.
    let e = db.prepare("SELEC 1").unwrap_err();
    assert_eq!(e.to_string(), db.query("SELEC 1").unwrap_err().to_string());
    // An unknown table, when the statement starts.
    let mut stmt = db.prepare("SELECT * FROM nosuch").unwrap();
    assert_eq!(
        stmt.query().unwrap_err().to_string(),
        "error: no such table: nosuch"
    );
    // A statement that does not return rows goes through `execute`.
    let mut stmt = db.prepare("INSERT INTO t VALUES(9,9,9)").unwrap();
    assert!(matches!(stmt.query(), Err(Error::Unsupported(_))));
}

/// A `Rows` dropped before its last row releases the read lock, so another
/// connection can write the file.
#[test]
fn dropping_rows_midway_releases_the_lock() {
    let dir = std::env::temp_dir().join(format!(
        "graphitesql_query_streaming_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.db");
    let path = path.to_str().unwrap();
    let mut a = Connection::create(path).unwrap();
    a.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(1),(2),(3);")
        .unwrap();
    let mut b = Connection::open(path).unwrap();
    {
        let mut stmt = a.prepare("SELECT x FROM t").unwrap();
        let mut rows = stmt.query().unwrap();
        assert!(rows.next().unwrap().is_some());
        // Mid-statement: the reader holds SHARED, so the writer cannot commit.
        assert!(b.execute("INSERT INTO t VALUES(4)").is_err());
    }
    b.execute("INSERT INTO t VALUES(5)").unwrap();
    assert_eq!(
        a.query("SELECT count(*) FROM t WHERE x = 5").unwrap().rows,
        vec![vec![Value::Integer(1)]]
    );
    drop((a, b));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Two statements of one connection stepped in turn see the same data.
#[test]
fn interleaved_statements() {
    let db = db();
    let mut s1 = db.prepare("SELECT a FROM t ORDER BY a").unwrap();
    let mut s2 = db.prepare("SELECT a FROM t ORDER BY a DESC").unwrap();
    let mut r1 = s1.query().unwrap();
    let mut r2 = s2.query().unwrap();
    let mut got = Vec::new();
    loop {
        let x = r1.next().unwrap().map(|r| r.get(0).unwrap());
        let y = r2.next().unwrap().map(|r| r.get(0).unwrap());
        if x.is_none() && y.is_none() {
            break;
        }
        got.push((x, y));
    }
    assert_eq!(got.len(), 3);
    assert_eq!(got[0], (Some(Value::Integer(1)), Some(Value::Integer(3))));
    // A query run while another is open.
    assert_eq!(db.query("SELECT count(*) FROM t").unwrap().rows.len(), 1);
}

/// A `PRAGMA` is stepped row by row too.
#[test]
fn pragmas_stream() {
    let db = db();
    let mut stmt = db.prepare("PRAGMA table_info(t)").unwrap();
    for _ in 0..2 {
        let mut rows = stmt.query().unwrap();
        assert_eq!(rows.columns()[1], "name");
        let first = rows.next().unwrap().unwrap();
        assert_eq!(first.get_by_name("name"), Some(Value::Text("a".into())));
        // Dropped midway: the next run starts over.
    }
    let mut rows = stmt.query().unwrap();
    let mut names = Vec::new();
    while let Some(r) = rows.next().unwrap() {
        names.push(r.get(1).unwrap());
    }
    assert_eq!(names.len(), 3);
    drop(rows);
    let mut ic = db.prepare("PRAGMA integrity_check").unwrap();
    let mut rows = ic.query().unwrap();
    assert_eq!(
        rows.next().unwrap().unwrap().get_ref(0),
        Some(ValueRef::Text("ok"))
    );
    assert!(rows.next().unwrap().is_none());
}
