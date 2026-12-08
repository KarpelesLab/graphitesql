//! Two CTE / derived-table shapes checked against SQLite 3.55:
//!
//! * A recursive CTE's recursive terms are the trailing compound arms that name
//!   the CTE, joined by the last arm's UNION / UNION ALL. When a non-recursive
//!   arm follows a recursive one, or an anchor arm names the CTE, SQLite reports
//!   `circular reference: NAME` (graphite used to loop forever).
//! * `*` over a single derived table / CTE whose result repeats a column name
//!   is not ambiguous; only two same-named FROM sources are.

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};

fn err(c: &mut Connection, sql: &str) -> String {
    c.query(sql).unwrap_err().to_string()
}

#[test]
fn recursive_terms_must_trail() {
    let mut c = Connection::open_memory().unwrap();
    for sql in [
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<2 UNION ALL SELECT 9) SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<2 UNION SELECT n+2 FROM r WHERE n<2) SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT n FROM r UNION ALL SELECT 1) SELECT * FROM r",
    ] {
        assert!(err(&mut c, sql).contains("circular reference: r"), "{sql}");
    }
    // Two trailing recursive arms with the same operator are fine.
    let r = c
        .query(
            "WITH RECURSIVE r(n) AS (SELECT 1 UNION SELECT n+1 FROM r WHERE n<3 \
             UNION SELECT n+10 FROM r WHERE n<3) SELECT count(*) FROM r",
        )
        .unwrap();
    assert_eq!(r.rows[0][0], Value::Integer(5));
}

#[test]
fn star_over_repeated_column_names() {
    let mut c = Connection::open_memory().unwrap();
    let one = |c: &mut Connection, sql: &str| c.query(sql).unwrap().rows[0].len();
    assert_eq!(one(&mut c, "SELECT * FROM (SELECT 1 x, 2 x) b"), 2);
    assert_eq!(
        one(&mut c, "SELECT * FROM (SELECT 1 x, 2 x) b, (SELECT 3 y) c"),
        3
    );
    assert_eq!(one(&mut c, "SELECT * FROM (SELECT 1 x), (SELECT 1 x)"), 2);
    assert_eq!(
        one(
            &mut c,
            "WITH a AS (SELECT 1), b AS (SELECT * FROM a, a AS a2) SELECT * FROM b, (SELECT 2)"
        ),
        3
    );
    // Two FROM sources sharing a name remain ambiguous.
    assert!(
        err(&mut c, "SELECT * FROM (SELECT 1 x) b, (SELECT 1 x) b")
            .contains("ambiguous column name: *.b.x")
    );
    c.execute("CREATE TABLE t(x)").unwrap();
    assert!(err(&mut c, "SELECT * FROM t, t").contains("ambiguous column name: main.t.x"));
}
