//! Non-correlated `IN (SELECT col)`: a *computed* (NONE-affinity) candidate and
//! a *bare-column* candidate (which carries its column's affinity) both follow
//! SQLite's `combine(left_aff, col_aff)` comparison rule. Results match sqlite3.
#![cfg(feature = "std")]
use graphitesql::{Connection, Value};

fn setup() -> Connection {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(x)").unwrap();
    c.execute("INSERT INTO t VALUES(1),(2),(3)").unwrap();
    c
}
fn one(c: &Connection, sql: &str) -> Value {
    c.query(sql).unwrap().rows[0][0].clone()
}

#[test]
fn computed_in_select() {
    let c = setup();
    // computed candidate column
    assert_eq!(
        one(&c, "SELECT 2 IN (SELECT x+0 FROM t)"),
        Value::Integer(1)
    );
    assert_eq!(
        one(&c, "SELECT 9 IN (SELECT x+0 FROM t)"),
        Value::Integer(0)
    );
    assert_eq!(
        one(&c, "SELECT 5 NOT IN (SELECT x*10 FROM t)"),
        Value::Integer(1)
    );
    // empty candidate set → IN is false, NOT IN is true (even structurally)
    assert_eq!(
        one(&c, "SELECT 1 IN (SELECT x+0 FROM t WHERE 0)"),
        Value::Integer(0)
    );
    assert_eq!(
        one(&c, "SELECT 1 NOT IN (SELECT x+0 FROM t WHERE 0)"),
        Value::Integer(1)
    );
    // in WHERE position, as a filter
    let rows = c
        .query("SELECT x FROM t WHERE x IN (SELECT x+0 FROM t WHERE x<>2) ORDER BY x")
        .unwrap()
        .rows;
    assert_eq!(rows, vec![vec![Value::Integer(1)], vec![Value::Integer(3)]]);
}

#[test]
fn bare_column_in_select() {
    // A bare-column candidate (x, not computed) compares under its column affinity.
    let c = setup();
    // Untyped column x → NONE affinity; left literal 2 (NONE) → no coercion needed.
    assert_eq!(one(&c, "SELECT 2 IN (SELECT x FROM t)"), Value::Integer(1));
    assert_eq!(one(&c, "SELECT 9 IN (SELECT x FROM t)"), Value::Integer(0));
    assert_eq!(
        one(&c, "SELECT 9 NOT IN (SELECT x FROM t)"),
        Value::Integer(1)
    );
}

/// `combine(left_aff, candidate_col_aff)` must hold: a bare-column candidate
/// carries its column affinity, so the result matches sqlite3 for every affinity
/// combo — including the cases where a plain `IN (list)` would diverge
/// (TEXT-left × untyped-candidate must NOT coerce → no match).
#[test]
fn bare_column_in_select_affinity_combos_match_sqlite3() {
    let mut c = Connection::open_memory().unwrap();
    for s in [
        "CREATE TABLE li(x INTEGER)",
        "INSERT INTO li VALUES(1)",
        "CREATE TABLE lt(x TEXT)",
        "INSERT INTO lt VALUES('1')",
        "CREATE TABLE ln(x)",
        "INSERT INTO ln VALUES(1)",
        "CREATE TABLE lr(x REAL)",
        "INSERT INTO lr VALUES(1)",
        "CREATE TABLE ct(y TEXT)",
        "INSERT INTO ct VALUES('1')",
        "CREATE TABLE ci(y INTEGER)",
        "INSERT INTO ci VALUES(1)",
        "CREATE TABLE cn(y)",
        "INSERT INTO cn VALUES(1)",
        "CREATE TABLE cf(y TEXT)",
        "INSERT INTO cf VALUES('1.0')",
    ] {
        c.execute(s).unwrap();
    }
    // (query, expected count) — the exact shapes the sqlite3 oracle pins down.
    let cases = [
        ("SELECT count(*) FROM ln WHERE x IN (SELECT y FROM ct)", 0), // none/text
        ("SELECT count(*) FROM lt WHERE x IN (SELECT y FROM cn)", 0), // text/none
        ("SELECT count(*) FROM li WHERE x IN (SELECT y FROM ct)", 1), // int/text
        ("SELECT count(*) FROM ln WHERE x IN (SELECT y FROM cn)", 1), // none/none
        ("SELECT count(*) FROM lt WHERE x IN (SELECT y FROM ci)", 1), // text/int
        ("SELECT count(*) FROM li WHERE x IN (SELECT y FROM ci)", 1), // int/int
        ("SELECT count(*) FROM lr WHERE x IN (SELECT y FROM ct)", 1), // real/text
        ("SELECT count(*) FROM li WHERE x IN (SELECT y FROM cf)", 1), // int/'1.0'
        (
            "SELECT count(*) FROM li WHERE x NOT IN (SELECT y FROM ct)",
            0,
        ), // NOT IN
    ];
    for (q, want) in cases {
        let v = c.query(q).unwrap().rows[0][0].clone();
        assert_eq!(v, Value::Integer(want), "result diverged: {q}");
    }
}
