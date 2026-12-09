//! Parameterized queries with explicit params (`?N`) run on the VM and return
//! the rows sqlite3 does (expected values verified against sqlite3 3.55).

#![cfg(feature = "std")]

use graphitesql::{Connection, Params, Value};

/// (query, bound params, expected rows).
type Case = (&'static str, Vec<Value>, Vec<Vec<Value>>);

fn rows_params(c: &Connection, sql: &str, ps: Vec<Value>) -> Vec<Vec<Value>> {
    let params = Params {
        positional: ps,
        named: Vec::new(),
    };
    c.query_params(sql, &params).unwrap().rows
}

#[test]
fn explicit_parameterized_queries_match_sqlite3() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a INTEGER, b TEXT)").unwrap();
    for (a, b) in [(1, "x"), (2, "y"), (3, "x"), (4, "z")] {
        c.execute(&format!("INSERT INTO t VALUES ({a}, '{b}')"))
            .unwrap();
    }
    let i = Value::Integer;
    let t = |s: &str| Value::Text(s.into());
    let cases: &[Case] = &[
        ("SELECT a FROM t WHERE a = ?1", vec![i(3)], vec![vec![i(3)]]),
        (
            "SELECT a, b FROM t WHERE a > ?1 ORDER BY a",
            vec![i(1)],
            vec![vec![i(2), t("y")], vec![i(3), t("x")], vec![i(4), t("z")]],
        ),
        (
            "SELECT a FROM t WHERE b = ?1 ORDER BY a",
            vec![t("x")],
            vec![vec![i(1)], vec![i(3)]],
        ),
        (
            "SELECT a FROM t ORDER BY a LIMIT ?1",
            vec![i(2)],
            vec![vec![i(1)], vec![i(2)]],
        ),
        (
            "SELECT count(*) FROM t WHERE a >= ?1",
            vec![i(2)],
            vec![vec![i(3)]],
        ),
        (
            "SELECT a FROM t WHERE a BETWEEN ?1 AND ?2 ORDER BY a",
            vec![i(2), i(3)],
            vec![vec![i(2)], vec![i(3)]],
        ),
    ];
    for (sql, ps, want) in cases {
        assert_eq!(&rows_params(&c, sql, ps.clone()), want, "for: {sql}");
    }
}
