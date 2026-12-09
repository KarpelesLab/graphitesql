//! B5c-2: a *correlated* scalar / `EXISTS` / `NOT EXISTS` subquery in the
//! projection or `WHERE` of a live single-table scan runs on the VDBE — the
//! subquery is re-evaluated per outer row against the current row (an outer
//! column reference resolves to the outer value).
//!
//! Every case is checked against the hard-coded rows the real `sqlite3`
//! returns for the same query.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};

fn i(n: i64) -> Value {
    Value::Integer(n)
}
fn t(s: &str) -> Value {
    Value::Text(s.into())
}

fn setup() -> Connection {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE a(x, k)").unwrap();
    c.execute("INSERT INTO a VALUES(1,10),(2,20),(3,30)")
        .unwrap();
    c.execute("CREATE TABLE b(p, v)").unwrap();
    c.execute("INSERT INTO b VALUES(10,'ten'),(20,'twenty'),(20,'again')")
        .unwrap();
    c
}

/// Run `sql`, asserting it returns `expected` (the rows real sqlite returns).
fn check(c: &Connection, sql: &str, expected: Vec<Vec<Value>>) {
    let v = c.query(sql).unwrap_or_else(|e| panic!("`{sql}`: {e}"));
    assert_eq!(v.rows, expected, "mismatch for `{sql}`");
}

#[test]
fn correlated_scalar_equality() {
    let c = setup();
    // First-matching-row value; a=30 has no match → NULL.
    check(
        &c,
        "SELECT x, (SELECT v FROM b WHERE b.p = a.k) FROM a",
        vec![
            vec![i(1), t("ten")],
            vec![i(2), t("twenty")],
            vec![i(3), Value::Null],
        ],
    );
}

#[test]
fn correlated_scalar_range_aggregate() {
    let c = setup();
    // A correlated range predicate under an aggregate scalar subquery.
    check(
        &c,
        "SELECT x, (SELECT count(*) FROM b WHERE b.p <= a.k) FROM a",
        vec![vec![i(1), i(1)], vec![i(2), i(3)], vec![i(3), i(3)]],
    );
}

#[test]
fn correlated_exists() {
    let c = setup();
    check(
        &c,
        "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.p = a.k)",
        vec![vec![i(1)], vec![i(2)]],
    );
}

#[test]
fn correlated_not_exists() {
    let c = setup();
    check(
        &c,
        "SELECT x FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.p = a.k)",
        vec![vec![i(3)]],
    );
}

#[test]
fn correlated_rowid_reference() {
    let c = setup();
    // The outer row's rowid is correlated into the inner predicate.
    check(
        &c,
        "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.p = a.k AND a.rowid < 3)",
        vec![vec![i(1)], vec![i(2)]],
    );
}

#[test]
fn correlated_scalar_in_where_predicate() {
    let c = setup();
    // A correlated scalar subquery used as a comparison operand in WHERE.
    check(
        &c,
        "SELECT x FROM a WHERE (SELECT v FROM b WHERE b.p = a.k) = 'twenty'",
        vec![vec![i(2)]],
    );
}

#[test]
fn correlated_null_and_empty_inner() {
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE a(x, k)").unwrap();
    c.execute("INSERT INTO a VALUES(1,10),(2,NULL),(3,30)")
        .unwrap();
    c.execute("CREATE TABLE b(p, v)").unwrap();
    c.execute("INSERT INTO b VALUES(10,'ten'),(30,NULL)")
        .unwrap();
    // A NULL outer key matches nothing; a matched inner value that is itself NULL.
    check(
        &c,
        "SELECT x, (SELECT v FROM b WHERE b.p = a.k) FROM a",
        vec![
            vec![i(1), t("ten")],
            vec![i(2), Value::Null],
            vec![i(3), Value::Null],
        ],
    );
    check(
        &c,
        "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.p = a.k)",
        vec![vec![i(1)], vec![i(3)]],
    );
    check(
        &c,
        "SELECT x FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.p = a.k)",
        vec![vec![i(2)]],
    );
}

#[test]
fn correlated_subquery_over_inner_join() {
    let c = setup();
    // A correlated scalar subquery over an INNER join.
    check(
        &c,
        "SELECT a.x, (SELECT count(*) FROM b c WHERE c.p = a.k) \
         FROM a JOIN b ON a.k = b.p ORDER BY a.x, b.v",
        vec![vec![i(1), i(1)], vec![i(2), i(2)], vec![i(2), i(2)]],
    );
    // A correlated EXISTS in the WHERE of a join, referencing BOTH outer sources
    // (a.k and b.v) — exercises the full combined join row.
    check(
        &c,
        "SELECT a.x FROM a JOIN b ON a.k = b.p \
         WHERE EXISTS (SELECT 1 FROM b d WHERE d.p = a.k AND d.v <> b.v) ORDER BY a.x, b.v",
        vec![vec![i(2)], vec![i(2)]],
    );
}

#[test]
fn correlated_subquery_over_outer_join() {
    let c = setup();
    // A correlated scalar subquery over a LEFT join (an unmatched left row still
    // resolves its correlated outer column, e.g. a.k = 30 → 0).
    check(
        &c,
        "SELECT a.x, (SELECT count(*) FROM b c WHERE c.p = a.k) \
         FROM a LEFT JOIN b ON a.k = b.p ORDER BY a.x, b.v",
        vec![
            vec![i(1), i(1)],
            vec![i(2), i(2)],
            vec![i(2), i(2)],
            vec![i(3), i(0)],
        ],
    );
}

#[test]
fn grouped_correlated_over_join() {
    // A group-key-correlated projection subquery over a GROUP BY *join*.
    let mut c = setup();
    c.execute("CREATE TABLE s(m)").unwrap();
    c.execute("INSERT INTO s VALUES(10),(20),(20)").unwrap();
    check(
        &c,
        "SELECT a.k, count(*), (SELECT count(*) FROM b WHERE b.p = a.k) \
         FROM a, s WHERE a.k = s.m GROUP BY a.k",
        vec![vec![i(10), i(1), i(1)], vec![i(20), i(2), i(2)]],
    );
    // A non-key correlated reference (`a.x`) over the join (no well-defined
    // per-group value in general; here every candidate yields 0).
    let q = "SELECT a.k, count(*), (SELECT count(*) FROM b WHERE b.p = a.x) \
             FROM a, s WHERE a.k = s.m GROUP BY a.k";
    assert_eq!(
        c.query(q).unwrap().rows,
        vec![vec![i(10), i(1), i(0)], vec![i(20), i(2), i(0)]],
    );
}

#[test]
fn grouped_correlated_scalar_in_projection() {
    let c = setup();
    // A correlated scalar subquery in a GROUP BY projection, correlated ONLY on the
    // group key (`a.k`): its value is well-defined per group.
    check(
        &c,
        "SELECT k, (SELECT count(*) FROM b WHERE b.p = a.k) FROM a GROUP BY k",
        vec![vec![i(10), i(1)], vec![i(20), i(2)], vec![i(30), i(0)]],
    );
    // Alongside a real aggregate (each distinct key is its own single-row group).
    check(
        &c,
        "SELECT k, count(*), (SELECT count(*) FROM b WHERE b.p = a.k) FROM a GROUP BY k",
        vec![
            vec![i(10), i(1), i(1)],
            vec![i(20), i(1), i(2)],
            vec![i(30), i(1), i(0)],
        ],
    );
    // A correlated EXISTS in the projection.
    check(
        &c,
        "SELECT k, EXISTS(SELECT 1 FROM b WHERE b.p = a.k) FROM a GROUP BY k",
        vec![vec![i(10), i(1)], vec![i(20), i(1)], vec![i(30), i(0)]],
    );
    // A correlated scalar returning the first matching value (NULL when none).
    check(
        &c,
        "SELECT k, (SELECT v FROM b WHERE b.p = a.k) FROM a GROUP BY k",
        vec![
            vec![i(10), t("ten")],
            vec![i(20), t("twenty")],
            vec![i(30), Value::Null],
        ],
    );
}

#[test]
fn grouped_correlated_in_having_and_order_by() {
    // A group-key-correlated subquery in HAVING / ORDER BY. `a` has two rows
    // with k=20, so that group's count(*) is 2.
    let mut c = setup();
    c.execute("INSERT INTO a VALUES(4,20)").unwrap();
    // A correlated scalar subquery in HAVING.
    check(
        &c,
        "SELECT k, count(*) FROM a GROUP BY k HAVING (SELECT count(*) FROM b WHERE b.p = a.k) > 0",
        vec![vec![i(10), i(1)], vec![i(20), i(2)]],
    );
    // A correlated EXISTS in HAVING.
    check(
        &c,
        "SELECT k FROM a GROUP BY k HAVING EXISTS (SELECT 1 FROM b WHERE b.p = a.k)",
        vec![vec![i(10)], vec![i(20)]],
    );
    // A correlated subquery as an ORDER BY key (general path via `has_order`).
    check(
        &c,
        "SELECT k, count(*) FROM a GROUP BY k \
         ORDER BY (SELECT count(*) FROM b WHERE b.p = a.k), k",
        vec![vec![i(30), i(1)], vec![i(10), i(1)], vec![i(20), i(2)]],
    );
    // A non-key correlated reference in HAVING.
    let q = "SELECT k FROM a GROUP BY k HAVING (SELECT count(*) FROM b WHERE b.p = a.x) > 0";
    assert_eq!(c.query(q).unwrap().rows, Vec::<Vec<Value>>::new());
}

#[test]
fn grouped_correlated_nonkey_ref() {
    let c = setup();
    // A correlated subquery in a GROUP BY projection that references a NON-key
    // outer column (`a.x`): the group's representative row is unspecified, but
    // every candidate yields 0 here, so the result is sqlite's.
    let q = "SELECT k, (SELECT count(*) FROM b WHERE b.p = a.x) FROM a GROUP BY k";
    assert_eq!(
        c.query(q).unwrap().rows,
        vec![vec![i(10), i(0)], vec![i(20), i(0)], vec![i(30), i(0)],],
    );
}

#[test]
fn noncorrelated_subqueries_unregressed() {
    let c = setup();
    // A non-correlated scalar subquery.
    check(
        &c,
        "SELECT x FROM a WHERE k > (SELECT min(p) FROM b)",
        vec![vec![i(2)], vec![i(3)]],
    );
    // A non-correlated EXISTS folds too.
    check(
        &c,
        "SELECT x FROM a WHERE EXISTS (SELECT 1 FROM b WHERE p = 10)",
        vec![vec![i(1)], vec![i(2)], vec![i(3)]],
    );
}

#[test]
fn correlated_subquery_over_derived_and_cte_source() {
    let c = setup();
    // A correlated scalar subquery over a *derived-table* source: the derived row
    // is the outer scope, and `d.k` correlates into the inner predicate.
    check(
        &c,
        "SELECT x, (SELECT count(*) FROM b WHERE b.p = d.k) \
         FROM (SELECT * FROM a) d ORDER BY x",
        vec![vec![i(1), i(1)], vec![i(2), i(2)], vec![i(3), i(0)]],
    );
    // A group-key correlated subquery in a GROUP BY projection over a derived source.
    check(
        &c,
        "SELECT k, (SELECT count(*) FROM b WHERE b.p = d.k) \
         FROM (SELECT * FROM a) d GROUP BY k",
        vec![vec![i(10), i(1)], vec![i(20), i(2)], vec![i(30), i(0)]],
    );
    // A correlated EXISTS over a CTE source.
    check(
        &c,
        "WITH d AS (SELECT * FROM a) \
         SELECT x FROM d WHERE EXISTS (SELECT 1 FROM b WHERE b.p = d.k) ORDER BY x",
        vec![vec![i(1)], vec![i(2)]],
    );
}

#[test]
fn correlated_in_select() {
    let c = setup();
    // A correlated `IN (SELECT …)` in WHERE (exact NULL-aware IN semantics). The
    // inner predicate correlates on `a.k`.
    check(
        &c,
        "SELECT x FROM a WHERE 'twenty' IN (SELECT v FROM b WHERE b.p = a.k) ORDER BY x",
        vec![vec![i(2)]],
    );
    // A correlated `IN (SELECT …)` in the projection.
    check(
        &c,
        "SELECT x, k IN (SELECT p FROM b WHERE b.p = a.k) FROM a ORDER BY x",
        vec![vec![i(1), i(1)], vec![i(2), i(1)], vec![i(3), i(0)]],
    );
    // `NOT IN`, correlated inner filter.
    check(
        &c,
        "SELECT x FROM a WHERE k NOT IN (SELECT p FROM b WHERE b.v = 'twenty') ORDER BY x",
        vec![vec![i(1)], vec![i(3)]],
    );
}

#[test]
fn correlated_in_select_null_semantics() {
    // A NULL candidate makes `NOT IN` yield NULL (row excluded) and an unmatched
    // `IN` yield NULL — SQLite's three-valued IN, exactly.
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE a(x, k)").unwrap();
    c.execute("INSERT INTO a VALUES(1,10),(2,20),(3,30)")
        .unwrap();
    c.execute("CREATE TABLE b(p, v)").unwrap();
    c.execute("INSERT INTO b VALUES(10,'ten'),(NULL,'nullp')")
        .unwrap();
    // A NULL in the candidate set kills every `NOT IN` → empty result.
    check(
        &c,
        "SELECT x FROM a WHERE k NOT IN (SELECT p FROM b) ORDER BY x",
        vec![],
    );
    // `IN` is 1 on a match, NULL (not 0) when unmatched but a NULL candidate exists.
    check(
        &c,
        "SELECT x, k IN (SELECT p FROM b) FROM a ORDER BY x",
        vec![
            vec![i(1), i(1)],
            vec![i(2), Value::Null],
            vec![i(3), Value::Null],
        ],
    );
}
