//! Two-table `RIGHT JOIN` / `FULL JOIN` where the left table can be sought by
//! rowid. The rows — including null-padding of the left side for an unmatched
//! right row, and the no-ORDER-BY row order — are byte-identical to `sqlite3`
//! (the expected values below were verified against the sqlite3 3.55 CLI).

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};

fn setup() -> Connection {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE a(k INTEGER PRIMARY KEY, x)")
        .unwrap();
    c.execute("INSERT INTO a VALUES(1,'a1'),(2,'a2'),(3,'a3')")
        .unwrap();
    c.execute("CREATE TABLE b(p, y)").unwrap();
    c.execute("INSERT INTO b VALUES(1,'b1'),(2,'b2'),(9,'b9')")
        .unwrap();
    c
}

/// graphite's rows for `sql` == `expected` (sqlite3's answer).
fn both(c: &Connection, sql: &str, expected: Vec<Vec<Value>>) {
    let v = c.query(sql).unwrap_or_else(|e| panic!("`{sql}`: {e}"));
    assert_eq!(v.rows, expected, "mismatch for `{sql}`");
}

fn i(n: i64) -> Value {
    Value::Integer(n)
}
fn t(s: &str) -> Value {
    Value::Text(s.into())
}

#[test]
fn right_join_seek_matches_expected() {
    let c = setup();
    // The preserved right row `b9` (p=9) has no matching `a`, so `a.x` is NULL.
    both(
        &c,
        "SELECT a.x, b.y FROM a RIGHT JOIN b ON a.k = b.p ORDER BY b.p",
        vec![
            vec![t("a1"), t("b1")],
            vec![t("a2"), t("b2")],
            vec![Value::Null, t("b9")],
        ],
    );
    // A reordered projection (right columns first, plus the sought key) is correct
    // — output columns resolve by name regardless of the internal FROM swap.
    both(
        &c,
        "SELECT b.y, a.x, a.k FROM a RIGHT JOIN b ON a.k = b.p ORDER BY b.p",
        vec![
            vec![t("b1"), t("a1"), i(1)],
            vec![t("b2"), t("a2"), i(2)],
            vec![t("b9"), Value::Null, Value::Null],
        ],
    );
    // A WHERE over the joined row filters the null-padded row out.
    both(
        &c,
        "SELECT a.x FROM a RIGHT JOIN b ON a.k = b.p WHERE a.x IS NOT NULL ORDER BY b.p",
        vec![vec![t("a1")], vec![t("a2")]],
    );
}

#[test]
fn right_join_wildcard_keeps_left_then_right_column_order() {
    // A bare `SELECT *` lists the columns as sqlite does: `(a.k, a.x, b.p, b.y)`.
    let c = setup();
    let q = "SELECT * FROM a RIGHT JOIN b ON a.k = b.p ORDER BY b.p";
    let v = c.query(q).unwrap();
    assert_eq!(v.columns, vec!["k", "x", "p", "y"]);
    let expected = vec![
        vec![i(1), t("a1"), i(1), t("b1")],
        vec![i(2), t("a2"), i(2), t("b2")],
        vec![Value::Null, Value::Null, i(9), t("b9")],
    ];
    assert_eq!(v.rows, expected);
}

#[test]
fn full_join_seek_matches_expected() {
    // A two-table FULL join. The rows, including the no-ORDER-BY order, are
    // byte-identical to sqlite: the
    // left-join rows first (a3 unmatched → NULL b), then the unmatched right row
    // (b9 → NULL a).
    let c = setup();
    both(
        &c,
        "SELECT a.x, b.y FROM a FULL JOIN b ON a.k = b.p",
        vec![
            vec![t("a1"), t("b1")],
            vec![t("a2"), t("b2")],
            vec![t("a3"), Value::Null],
            vec![Value::Null, t("b9")],
        ],
    );
    // Full explicit projection with ORDER BY.
    both(
        &c,
        "SELECT a.k, a.x, b.p, b.y FROM a FULL JOIN b ON a.k = b.p ORDER BY b.p, a.k",
        vec![
            vec![i(3), t("a3"), Value::Null, Value::Null],
            vec![i(1), t("a1"), i(1), t("b1")],
            vec![i(2), t("a2"), i(2), t("b2")],
            vec![Value::Null, Value::Null, i(9), t("b9")],
        ],
    );
    // A function over a left column is null-rewritten in the anti-join arm:
    // `coalesce(a.x,'none')` is 'none' for the unmatched right row.
    both(
        &c,
        "SELECT coalesce(a.x,'none'), b.y FROM a FULL JOIN b ON a.k = b.p ORDER BY b.p",
        vec![
            vec![t("a3"), Value::Null],
            vec![t("a1"), t("b1")],
            vec![t("a2"), t("b2")],
            vec![t("none"), t("b9")],
        ],
    );
    // A WHERE over the joined row filters both arms.
    both(
        &c,
        "SELECT a.x, b.y FROM a FULL JOIN b ON a.k = b.p WHERE b.y IS NOT NULL ORDER BY b.p",
        vec![
            vec![t("a1"), t("b1")],
            vec![t("a2"), t("b2")],
            vec![Value::Null, t("b9")],
        ],
    );
}

#[test]
fn full_join_wildcard_matches_expected() {
    // A bare `SELECT *` FULL join.
    let c = setup();
    both(
        &c,
        "SELECT * FROM a FULL JOIN b ON a.k = b.p ORDER BY b.p, a.k",
        vec![
            vec![i(3), t("a3"), Value::Null, Value::Null],
            vec![i(1), t("a1"), i(1), t("b1")],
            vec![i(2), t("a2"), i(2), t("b2")],
            vec![Value::Null, Value::Null, i(9), t("b9")],
        ],
    );
}
