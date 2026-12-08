//! Issue #29: SQL text need not be valid UTF-8. SQLite accepts arbitrary bytes
//! inside string literals (the text value keeps them verbatim), quoted
//! identifiers and comments; the `*_bytes` entry points carry such SQL.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::io::Write;
use std::process::{Command, Stdio};

fn one(r: graphitesql::QueryResult) -> Value {
    r.rows
        .into_iter()
        .next()
        .unwrap()
        .into_iter()
        .next()
        .unwrap()
}

fn text_of(v: Value) -> String {
    match v {
        Value::Text(t) => t.to_str_lossy().into_owned(),
        other => panic!("expected text, got {other:?}"),
    }
}

#[test]
fn non_utf8_string_literal_keeps_its_bytes() {
    let c = Connection::open_memory().unwrap();
    let v = one(c.query_bytes(b"SELECT '\xff\xfe'").unwrap());
    match v {
        Value::Text(t) => assert_eq!(t.as_bytes(), b"\xff\xfe"),
        other => panic!("expected text, got {other:?}"),
    }
    assert_eq!(
        text_of(one(c.query_bytes(b"SELECT hex('\xff\xfe')").unwrap())),
        "FFFE"
    );
    assert_eq!(
        text_of(one(c.query_bytes(b"SELECT typeof('a\xffb')").unwrap())),
        "text"
    );
    // Doubled quotes still escape inside a non-UTF-8 literal.
    assert_eq!(
        text_of(one(c.query_bytes(b"SELECT hex('\xff''\xfe')").unwrap())),
        "FF27FE"
    );
    // Valid UTF-8 through the byte API is identical to the &str API.
    assert_eq!(
        c.query_bytes("SELECT 'h\u{e9}llo'".as_bytes()).unwrap(),
        c.query("SELECT 'h\u{e9}llo'").unwrap()
    );
}

#[test]
fn non_utf8_bytes_in_comments_and_identifiers() {
    let c = Connection::open_memory().unwrap();
    assert_eq!(
        one(c
            .query_bytes(b"SELECT /* \xff\xfe */ 42 -- \x80\n")
            .unwrap()),
        Value::Integer(42)
    );
    // A quoted identifier with non-UTF-8 bytes is usable as an alias.
    let r = c.query_bytes(b"SELECT 1 AS \"a\xffb\"").unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(1));
    assert_eq!(r.columns.len(), 1);
}

#[test]
fn dml_with_non_utf8_literals_and_params() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a, b)").unwrap();
    c.execute_bytes(b"INSERT INTO t VALUES('\xc3\x28', 1)")
        .unwrap();
    let params = graphitesql::exec::eval::Params {
        positional: vec![Value::Integer(2)],
        named: Vec::new(),
    };
    c.execute_params_bytes(b"INSERT INTO t VALUES('x\xff', ?1)", &params)
        .unwrap();
    c.execute_bytes(b"UPDATE t SET b = b + 10 WHERE a = '\xc3\x28'")
        .unwrap();
    let r = c.query("SELECT hex(a), b FROM t ORDER BY b").unwrap();
    assert_eq!(
        r.rows,
        vec![
            vec![Value::Text("78FF".into()), Value::Integer(2)],
            vec![Value::Text("C328".into()), Value::Integer(11)],
        ]
    );
    let r = c
        .query_params_bytes(b"SELECT b FROM t WHERE a = 'x\xff' AND b = ?1", &params)
        .unwrap();
    assert_eq!(r.rows, vec![vec![Value::Integer(2)]]);
    c.execute_batch_bytes(b"DELETE FROM t WHERE a = '\xc3\x28'; INSERT INTO t VALUES('\xfe', 3);")
        .unwrap();
    let r = c.query("SELECT hex(a) FROM t ORDER BY b").unwrap();
    assert_eq!(
        r.rows,
        vec![
            vec![Value::Text("78FF".into())],
            vec![Value::Text("FE".into())]
        ]
    );
    // Schema text cannot carry non-UTF-8 bytes in graphitesql: refused, not altered.
    assert!(
        c.execute_bytes(b"CREATE TABLE u(a DEFAULT '\xff')")
            .is_err()
    );
    // The data written must pass the real sqlite3 integrity check.
    let dir = std::env::temp_dir().join(format!("g29bytes{}", std::process::id()));
    let _ = std::fs::remove_file(&dir);
    c.execute(&format!("VACUUM INTO '{}'", dir.display()))
        .unwrap();
    if let Ok(out) = Command::new("sqlite3")
        .arg(&dir)
        .arg("PRAGMA integrity_check; SELECT hex(a) FROM t ORDER BY b;")
        .output()
    {
        assert_eq!(String::from_utf8_lossy(&out.stdout), "ok\n78FF\nFE\n");
    }
    let _ = std::fs::remove_file(&dir);
}

#[test]
fn differential_against_sqlite3() {
    let sql: &[u8] = b"SELECT hex('\xff\xfe'), length('\xff\xfe'), typeof('\x80'), hex('a\xc3''b'), hex(upper('\xe9x'));";
    let Ok(mut child) = Command::new("sqlite3")
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
    else {
        return; // no oracle installed
    };
    child.stdin.take().unwrap().write_all(sql).unwrap();
    let out = child.wait_with_output().unwrap();
    let expect = String::from_utf8_lossy(&out.stdout).trim_end().to_string();
    let c = Connection::open_memory().unwrap();
    let r = c.query_bytes(sql).unwrap();
    let got = r.rows[0]
        .iter()
        .map(|v| match v {
            Value::Integer(i) => i.to_string(),
            Value::Text(t) => t.to_str_lossy().into_owned(),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>()
        .join("|");
    assert_eq!(got, expect);
}
