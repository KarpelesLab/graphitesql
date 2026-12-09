//! Constant `SELECT` projections, table scans and joins: the VM's rows must
//! equal `sqlite3`'s. (These cases date from the register-engine spike that
//! preceded the VM.)

#![cfg(feature = "std")]

use graphitesql::{Connection, Value};
use std::process::Command;

/// The rows of `sql` as the `sqlite3` CLI prints them (`None` without the
/// oracle).
fn oracle(sql: &str) -> Option<String> {
    let o = Command::new("sqlite3")
        .arg(":memory:")
        .arg(sql)
        .output()
        .ok()?;
    Some(String::from_utf8_lossy(&o.stdout).trim_end().to_string())
}

/// The rows of `sql` on graphitesql, rendered like the `sqlite3` CLI.
fn graphite(c: &Connection, sql: &str) -> String {
    c.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| row.iter().map(render).collect::<Vec<_>>().join("|"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn render(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Text(s) => String::from(s.as_str()),
        Value::Real(r) => graphitesql::func::ops::format_real(*r),
        Value::Blob(b) => b.iter().map(|x| format!("{x:02x}")).collect(),
    }
}

#[test]
fn constant_selects_match_sqlite3() {
    let c = Connection::open_memory().unwrap();
    let queries = [
        "SELECT 1 + 2 * 3",
        "SELECT 10 - 4, 8 / 2, 17 % 5",
        "SELECT 'a' || 'b' || 'c'",
        "SELECT -5, 3.5, 2 + 3.5",
        "SELECT (1 + 2) * (3 + 4)",
        "SELECT 100 / 7, 100.0 / 7",
        "SELECT 1 < 2, 2 <= 2, 3 > 4, 5 = 5, 5 <> 6",
        "SELECT 1 AND 1, 1 AND 0, 0 OR 1, 0 OR 0",
        "SELECT NOT 0, NOT 1, NULL IS NULL, 1 IS NOT NULL",
        "SELECT (1 < 2) AND (3 < 4), (1 > 2) OR (5 = 5)",
        "SELECT CASE WHEN 1 > 2 THEN 'a' WHEN 3 > 2 THEN 'b' ELSE 'c' END",
        "SELECT CASE 5 WHEN 1 THEN 'one' WHEN 5 THEN 'five' ELSE '?' END",
        "SELECT CASE WHEN 0 THEN 1 END, CASE WHEN 1 THEN 2 ELSE 3 END",
        "SELECT CAST(3.9 AS INTEGER), CAST('42' AS INTEGER), CAST(5 AS TEXT)",
        "SELECT CAST('3.14' AS REAL), CAST(7 AS REAL)",
        "SELECT quote(x'01ff'), quote(x'')",
        "SELECT quote(CASE WHEN 1 THEN x'aa' ELSE x'bb' END)",
        "SELECT x'00' IS NULL, x'01' IS NOT NULL",
        "SELECT 12 & 10, 12 | 10, 1 << 4, 256 >> 2",
        "SELECT ~0, ~5, ~-1, +7, +(3 * 2)",
        "SELECT (5 & 3) | 8, ~(1 << 3)",
        "SELECT 6 & NULL, NULL | 1, ~NULL",
        "SELECT 1 IS 1, 1 IS 2, NULL IS NULL, 1 IS NULL, NULL IS 1",
        "SELECT 1 IS NOT 2, NULL IS NOT NULL, 'a' IS 'a', 'a' IS NOT 'b'",
        // `x IS [NOT] TRUE|FALSE` is a truthiness test: NULL is neither true
        // nor false; text/real coerce numerically.
        "SELECT 1 IS TRUE, 0 IS TRUE, NULL IS TRUE, 2 IS TRUE, 'x' IS TRUE, 2.5 IS TRUE",
        "SELECT 1 IS FALSE, 0 IS FALSE, NULL IS FALSE, 0.0 IS FALSE, '' IS FALSE",
        "SELECT 1 IS NOT TRUE, 0 IS NOT TRUE, NULL IS NOT TRUE, NULL IS NOT FALSE",
        "SELECT TRUE IS 1, TRUE IS FALSE, (1 < 2) IS TRUE, (1 > 2) IS FALSE",
        "SELECT 5 BETWEEN 1 AND 10, 5 BETWEEN 6 AND 10, 5 BETWEEN 5 AND 5",
        "SELECT 5 NOT BETWEEN 1 AND 10, 5 NOT BETWEEN 6 AND 10",
        "SELECT 'm' BETWEEN 'a' AND 'z', NULL BETWEEN 1 AND 10",
        "SELECT 'abc' LIKE 'a%', 'abc' LIKE 'A_C', 'abc' LIKE 'x%'",
        "SELECT 'abc' GLOB 'a*', 'abc' GLOB 'A*', 'abc' GLOB '?b?'",
        "SELECT NULL LIKE 'a%', 'abc' NOT LIKE 'a%'",
        "SELECT 2 IN (1,2,3), 5 IN (1,2,3), 2 NOT IN (1,2,3)",
        "SELECT 1 IN (2,3,NULL), 1 IN (1,NULL), NULL IN (1,2)",
        "SELECT 'b' IN ('a','b','c'), 9 IN ()",
        "SELECT '{\"a\":5}' -> '$.a', '{\"a\":5}' ->> '$.a'",
        "SELECT '[1,2,3]' -> 1, '[1,2,3]' ->> 2, '{\"x\":null}' ->> '$.x'",
        // Pure scalar function calls.
        "SELECT abs(-7), abs(3.5), length('hello'), upper('abc'), lower('ABC')",
        "SELECT substr('graphite', 2, 4), replace('a-b-c', '-', '+'), instr('abc','b')",
        "SELECT hex('AB'), quote('it''s'), char(72, 105), unicode('A')",
        "SELECT round(3.14159, 2), sign(-5), abs(length(trim('  x  ')))",
        "SELECT typeof(1), typeof('a'), typeof(2.5), typeof(NULL), typeof(x'00')",
        "SELECT coalesce(NULL, NULL, 3), ifnull(NULL, 'd'), nullif(5, 5), nullif(5, 6)",
        "SELECT max(3, 1, 2), min(3, 1, 2), abs(-2) + length('ab')",
        "SELECT json_type('[1,2]'), json_array_length('[1,2,3]'), json_valid('{')",
        "SELECT upper(substr('hello world', 7)), length(quote('x'))",
        "SELECT 1 WHERE 1=1",
        "SELECT 1, 2 WHERE 'a'='a'",
        "SELECT 1 WHERE 0",
    ];
    for q in queries {
        let Some(want) = oracle(q) else {
            eprintln!("sqlite3 not found; skipping");
            return;
        };
        assert_eq!(graphite(&c, q), want, "VM vs sqlite3 diverged on {q}");
    }
}

#[test]
fn scalar_expressions_match_sqlite3() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 not found; skipping");
        return;
    }
    let queries = [
        "SELECT 1 + 2 * 3",
        "SELECT 'x' || 'y'",
        "SELECT 10 - 4, 8 / 2",
        "SELECT (2 + 3) * 4",
        "SELECT 12 & 10, 12 | 10, 1 << 4, 256 >> 2",
        "SELECT ~0, ~5, +7, (5 & 3) | 8",
        "SELECT 1 IS 1, 1 IS NOT 2, NULL IS NULL",
        "SELECT 5 BETWEEN 1 AND 10, 5 NOT BETWEEN 6 AND 10",
        "SELECT 'abc' LIKE 'a%', 'abc' GLOB '?b?'",
        "SELECT 2 IN (1,2,3), 5 NOT IN (1,2,3)",
        "SELECT abs(-7), length('hello'), upper('abc'), substr('graphite',2,4)",
        "SELECT round(3.14159,2), coalesce(NULL,3), typeof(2.5), max(3,1,2)",
    ];
    let c = Connection::open_memory().unwrap();
    for q in queries {
        let want = oracle(q).unwrap();
        assert_eq!(graphite(&c, q), want, "VM vs sqlite3 diverged on {q}");
    }
}

/// A fresh in-memory graphite connection with the `;`-separated `setup` run.
fn fixture(setup: &str) -> Connection {
    let mut c = Connection::open_memory().unwrap();
    c.execute_batch(setup).unwrap();
    c
}

/// Asserts that every query in `queries` returns, on a connection built from
/// `setup`, exactly the rows (in order) that `sqlite3` returns over the same
/// `setup`. Returns `false` (after a note) when the oracle is unavailable.
fn assert_rows_match_sqlite3(setup: &str, queries: &[&str]) -> bool {
    let c = fixture(setup);
    for q in queries {
        let Some(want) = oracle(&format!("{setup}; {q};")) else {
            eprintln!("sqlite3 not found; skipping");
            return false;
        };
        assert_eq!(graphite(&c, q), want, "VM vs sqlite3 diverged on {q}");
    }
    true
}

/// Like [`assert_rows_match_sqlite3`], but also compares the result column
/// names (the `sqlite3 -header` line).
fn assert_rows_and_columns_match_sqlite3(setup: &str, queries: &[&str]) {
    let c = fixture(setup);
    for q in queries {
        let Ok(o) = Command::new("sqlite3")
            .arg("-header")
            .arg(":memory:")
            .arg(format!("{setup}; {q};"))
            .output()
        else {
            eprintln!("sqlite3 not found; skipping");
            return;
        };
        let want = String::from_utf8_lossy(&o.stdout).trim_end().to_string();
        let r = c.query(q).unwrap();
        let got = format!("{}\n{}", r.columns.join("|"), graphite(&c, q));
        assert_eq!(got, want, "VM vs sqlite3 diverged (columns/rows) on {q}");
    }
}

/// Asserts that `q` fails on graphite and on `sqlite3` (over `setup`).
fn assert_errors_like_sqlite3(setup: &str, q: &str) {
    let c = fixture(setup);
    assert!(c.query(q).is_err(), "expected an error from {q}");
    if let Ok(o) = Command::new("sqlite3")
        .arg(":memory:")
        .arg(format!("{setup}; {q};"))
        .output()
    {
        assert!(!o.status.success(), "sqlite3 accepted {q}");
    }
}

#[test]
fn table_scan_matches_sqlite3() {
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT);\
                 INSERT INTO t(a,b) VALUES (3,'x'),(1,'y'),(2,'z'),(1,'y'),(2,'x')";
    // Plain projections, expressions over columns, WHERE filters, LIMIT/OFFSET,
    // ORDER BY, DISTINCT, aggregates and GROUP BY all match sqlite3 row for row
    // (grouped output comes out in GROUP BY key order, as in SQLite).
    if !assert_rows_match_sqlite3(
        setup,
        &[
            "SELECT a FROM t",
            "SELECT a, b FROM t",
            "SELECT a + 1, b || b FROM t",
            "SELECT a * 2, b || '!' FROM t",
            "SELECT *, a + id FROM t",
            "SELECT CASE WHEN a > 1 THEN 'big' ELSE 'small' END FROM t",
            "SELECT a, b FROM t WHERE a > 1",
            "SELECT id FROM t WHERE b = 'y'",
            "SELECT a FROM t WHERE a >= 2 AND b <> 'z'",
            "SELECT a FROM t WHERE 0",
            "SELECT a FROM t LIMIT 2",
            "SELECT a FROM t LIMIT 0",
            "SELECT a FROM t LIMIT 100",
            "SELECT id FROM t WHERE a >= 1 LIMIT 1",
            "SELECT a FROM t LIMIT 1 OFFSET 1",
            "SELECT a FROM t LIMIT 2 OFFSET 1",
            "SELECT a FROM t LIMIT 5 OFFSET 2",
            "SELECT id FROM t WHERE a >= 1 LIMIT 1 OFFSET 1",
            "SELECT a FROM t ORDER BY a",
            "SELECT a, b FROM t ORDER BY a",
            "SELECT a, b FROM t ORDER BY a DESC",
            "SELECT a, b FROM t ORDER BY b",
            "SELECT a, b FROM t ORDER BY b DESC",
            "SELECT a FROM t ORDER BY a DESC LIMIT 2",
            "SELECT a FROM t ORDER BY a LIMIT 2 OFFSET 1",
            "SELECT a FROM t ORDER BY a DESC LIMIT 2 OFFSET 1",
            // Constant LIMIT/OFFSET *expressions* (not just bare literals):
            // negative LIMIT = unlimited, arithmetic, parens, CAST.
            "SELECT a FROM t ORDER BY a LIMIT -1",
            "SELECT a FROM t ORDER BY a LIMIT 1+1",
            "SELECT a FROM t ORDER BY a LIMIT (3)",
            "SELECT a FROM t ORDER BY a LIMIT 10/2 OFFSET 1+1",
            "SELECT a FROM t ORDER BY a LIMIT 2 OFFSET (1)",
            "SELECT a FROM t ORDER BY a LIMIT CAST('2' AS INT)",
            "SELECT a, b FROM t WHERE a >= 1 ORDER BY a DESC",
            "SELECT a * 2 AS d FROM t ORDER BY d",
            "SELECT a, b FROM t ORDER BY 1 DESC",
            "SELECT a FROM t ORDER BY b DESC, a",
            "SELECT DISTINCT a FROM t",
            "SELECT DISTINCT a > 1 FROM t",
            "SELECT DISTINCT a FROM t ORDER BY a",
            "SELECT DISTINCT b FROM t ORDER BY b",
            "SELECT DISTINCT a FROM t WHERE a >= 1 LIMIT 2",
            "SELECT DISTINCT a FROM t ORDER BY a DESC LIMIT 1 OFFSET 1",
            "SELECT count(*) FROM t",
            "SELECT count(*), count(a), sum(a), avg(a) FROM t",
            "SELECT count(*), sum(a), avg(a), min(a), max(b) FROM t",
            "SELECT min(a), max(a), min(b), max(b) FROM t",
            "SELECT total(a), sum(a) FROM t WHERE a > 100",
            "SELECT count(*) FROM t WHERE a > 1",
            "SELECT sum(a * 2), avg(a + 1) FROM t",
            "SELECT group_concat(b) FROM t",
            "SELECT count(*), min(a) FROM t WHERE b = 'nope'",
            "SELECT a, count(*) FROM t GROUP BY a",
            "SELECT a, count(*), sum(a) FROM t GROUP BY a",
            "SELECT b, count(*) FROM t GROUP BY b",
            "SELECT a, b, count(*) FROM t GROUP BY a, b",
            "SELECT count(*), a FROM t GROUP BY a",
            "SELECT a, max(b), min(b) FROM t WHERE a >= 1 GROUP BY a",
            "SELECT a, group_concat(b) FROM t GROUP BY a",
            // Scalar functions over column values.
            "SELECT upper(b), length(b), abs(a) FROM t",
            "SELECT a, substr(b, 1, 1), typeof(a) FROM t",
            "SELECT b FROM t WHERE length(b) = 1",
            "SELECT coalesce(b, 'none'), round(a * 1.5, 1) FROM t",
            // `t.*` projection expands to all columns (by table name and alias).
            "SELECT t.* FROM t",
            "SELECT t.*, a + 1 FROM t WHERE a > 1",
            "SELECT x.* FROM t x",
            "SELECT x.* FROM t AS x ORDER BY a DESC",
            // Qualified single-table column references (by name and by alias).
            "SELECT t.a, t.b FROM t WHERE t.a > 1 ORDER BY t.id",
            "SELECT x.a FROM t x WHERE x.b = 'y' ORDER BY x.a",
        ],
    ) {
        return;
    }
    // Empty table: the scan loop emits nothing.
    let mut c = fixture(setup);
    c.execute("DELETE FROM t").unwrap();
    assert!(c.query("SELECT a FROM t").unwrap().rows.is_empty());
}

#[test]
fn inner_joins_match_sqlite3() {
    let setup = "CREATE TABLE emp(eid INTEGER PRIMARY KEY, name TEXT, dept INT);\
                 CREATE TABLE dep(did INTEGER PRIMARY KEY, dname TEXT);\
                 INSERT INTO emp(name,dept) VALUES ('a',1),('b',2),('c',1),('d',9);\
                 INSERT INTO dep(dname) VALUES ('eng'),('sales');\
                 CREATE TABLE loc(lid INTEGER PRIMARY KEY, dept INT, city TEXT);\
                 INSERT INTO loc(dept,city) VALUES (1,'NYC'),(2,'LA'),(1,'SF');\
                 CREATE TABLE p(id INTEGER PRIMARY KEY, v);\
                 CREATE TABLE q(id INTEGER PRIMARY KEY, w);\
                 INSERT INTO p(id,v) VALUES (1,'a'),(2,'b');\
                 INSERT INTO q(id,w) VALUES (1,'x'),(2,'y')";
    // Explicit JOIN ... ON, comma joins, CROSS, projections, WHERE, ORDER BY,
    // LIMIT and aggregates over the join, for 2, 3 and 4 tables — including
    // the raw row order of unordered joins (the planner's join order).
    if !assert_rows_match_sqlite3(
        setup,
        &[
            "SELECT name, dname FROM emp JOIN dep ON dept = did",
            "SELECT name, dname FROM emp, dep WHERE dept = did",
            "SELECT name, dname FROM emp CROSS JOIN dep",
            "SELECT name, dname FROM emp INNER JOIN dep ON dept = did ORDER BY name",
            "SELECT name, dname FROM emp JOIN dep ON dept = did ORDER BY name",
            "SELECT name, dname FROM emp JOIN dep ON dept = did WHERE name <> 'a'",
            "SELECT name FROM emp JOIN dep ON dept = did ORDER BY dname, name",
            "SELECT count(*) FROM emp JOIN dep ON dept = did",
            "SELECT dname, count(*) FROM emp JOIN dep ON dept = did GROUP BY dname",
            "SELECT name || ':' || dname FROM emp JOIN dep ON dept = did",
            "SELECT name||'/'||dname FROM emp, dep WHERE dept = did ORDER BY 1",
            "SELECT * FROM emp JOIN dep ON dept = did",
            "SELECT name, dname FROM emp JOIN dep ON dept = did LIMIT 2",
            // 3- and 4-table inner joins (explicit ON, comma, CROSS), raw and ordered.
            "SELECT emp.name, dep.dname, loc.city FROM emp JOIN dep ON emp.dept = dep.did \
             JOIN loc ON loc.dept = emp.dept",
            "SELECT emp.name, dep.dname, loc.city FROM emp JOIN dep ON emp.dept = dep.did \
             JOIN loc ON loc.dept = emp.dept ORDER BY emp.name, loc.city",
            "SELECT emp.name, loc.city FROM emp, dep, loc \
             WHERE emp.dept = dep.did AND loc.dept = emp.dept",
            "SELECT count(*) FROM emp JOIN dep ON emp.dept = dep.did JOIN loc ON loc.dept = emp.dept",
            "SELECT emp.name FROM emp CROSS JOIN dep CROSS JOIN loc ORDER BY emp.name LIMIT 5",
            "SELECT emp.name, dep.dname, loc.city FROM emp JOIN dep ON emp.dept = dep.did \
             JOIN loc ON loc.dept = emp.dept JOIN dep d2 ON d2.did = emp.dept",
            // Shared column names: a *qualified* reference disambiguates them.
            "SELECT v, w FROM p JOIN q ON p.id = q.id",
            "SELECT p.id, v, w FROM p JOIN q ON p.id = q.id ORDER BY p.id",
            "SELECT v FROM p JOIN q ON p.id = q.id WHERE q.id = 1",
            "SELECT name, dname FROM emp LEFT JOIN dep ON dept = did ORDER BY name",
        ],
    ) {
        return;
    }
    // A *bare* reference to a shared name is ambiguous.
    assert_errors_like_sqlite3(setup, "SELECT id FROM p JOIN q ON p.id = q.id");
}

#[test]
fn compound_selects_match_sqlite3() {
    assert_rows_match_sqlite3(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT);\
         INSERT INTO t(a) VALUES (3),(1),(2),(1),(4)",
        &[
            "SELECT a FROM t WHERE a > 1 UNION ALL SELECT a FROM t WHERE a = 1",
            "SELECT a FROM t UNION SELECT a FROM t ORDER BY a",
            "SELECT a FROM t WHERE a >= 2 INTERSECT SELECT a FROM t WHERE a <= 3 ORDER BY a",
            "SELECT a FROM t EXCEPT SELECT a FROM t WHERE a = 1 ORDER BY a",
            "SELECT a FROM t WHERE a < 3 UNION ALL SELECT a*10 FROM t WHERE a > 2 ORDER BY 1",
        ],
    );
}

#[test]
fn explain_lists_vm_bytecode() {
    // Plain `EXPLAIN <select>` returns the VM program as
    // (addr, opcode, detail) rows: sequential addresses, a recognizable opcode
    // stream, and a terminating Halt.
    let mut c = Connection::open_memory().unwrap();
    c.execute("CREATE TABLE t(a, b)").unwrap();

    let r = c.query("EXPLAIN SELECT 1 + 2").unwrap();
    assert_eq!(
        r.columns,
        vec!["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"]
    );
    assert!(!r.rows.is_empty());
    // Addresses are 0..n in order.
    for (i, row) in r.rows.iter().enumerate() {
        assert_eq!(row[0], Value::Integer(i as i64));
    }
    let opcodes = |q: &str| -> Vec<String> {
        c.query(q)
            .unwrap()
            .rows
            .iter()
            .map(|row| match &row[1] {
                Value::Text(s) => String::from(s.as_str()),
                _ => String::new(),
            })
            .collect()
    };
    let consts = opcodes("EXPLAIN SELECT 1 + 2");
    assert!(consts.contains(&"Integer".to_string()));
    // `EXPLAIN` lists the SQLite-port VM's program (`src/vm`), whose opcodes
    // are SQLite's own.
    assert!(consts.contains(&"Add".to_string()));
    assert!(consts.contains(&"ResultRow".to_string()));
    assert!(consts.contains(&"Halt".to_string()));
    assert_eq!(consts.last().unwrap(), "Goto");

    // A table scan compiles to a Rewind/Column/Next loop.
    let scan = opcodes("EXPLAIN SELECT a FROM t WHERE a > 1");
    for op in ["Rewind", "Column", "Le", "Next", "Halt"] {
        assert!(
            scan.contains(&op.to_string()),
            "missing opcode {op} in {scan:?}"
        );
    }

    // EXPLAIN prepares the statement: one that does not compile (an
    // ambiguous column) fails with the compile error, as in sqlite3.
    assert!(c.query("EXPLAIN SELECT a FROM t, t AS t2").is_err());
}

#[test]
fn collate_operator_matches_sqlite3() {
    // Collation precedence mirrors sqlite: an explicit COLLATE on either operand
    // (left first) beats an implicit column collation (left first), else BINARY;
    // ORDER BY honors an explicit COLLATE or the column's own.
    assert_rows_match_sqlite3(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, a TEXT, b TEXT COLLATE NOCASE);\
         INSERT INTO t(a,b) VALUES ('A','A'),('a','a'),('B','b')",
        &[
            "SELECT a FROM t WHERE a = 'a' COLLATE NOCASE ORDER BY id",
            "SELECT a FROM t WHERE a COLLATE NOCASE = 'B'",
            "SELECT a FROM t WHERE b = 'a' ORDER BY id", // implicit NOCASE column
            "SELECT a FROM t WHERE b = 'a' COLLATE BINARY", // explicit overrides implicit
            "SELECT a FROM t WHERE b COLLATE BINARY = 'a'",
            "SELECT a FROM t ORDER BY a COLLATE NOCASE, id",
            "SELECT b FROM t ORDER BY b", // implicit NOCASE in ORDER BY
            "SELECT b FROM t ORDER BY b COLLATE BINARY",
            "SELECT a FROM t WHERE a < 'b' COLLATE NOCASE ORDER BY id",
        ],
    );
}

#[test]
fn rowid_pseudo_column_matches_sqlite3() {
    // `rowid`/`_rowid_`/`oid` read the row's rowid; `*` excludes it. An INTEGER
    // PRIMARY KEY aliases the rowid (same value).
    if !assert_rows_match_sqlite3(
        "CREATE TABLE t(a TEXT, b INT);\
         INSERT INTO t VALUES ('x',5),('y',1),('z',3);\
         CREATE TABLE u(id INTEGER PRIMARY KEY, v);\
         INSERT INTO u VALUES (10,'a'),(20,'b')",
        &[
            "SELECT rowid, a FROM t ORDER BY a",
            "SELECT rowid, a FROM t ORDER BY rowid DESC",
            "SELECT rowid FROM t WHERE b > 2 ORDER BY a",
            "SELECT _rowid_, oid FROM t ORDER BY a",
            "SELECT a FROM t WHERE rowid = 2",
            "SELECT t.rowid, t.a FROM t ORDER BY t.a",
            "SELECT * FROM t ORDER BY a", // `*` excludes the rowid
            "SELECT rowid * 2 AS r2 FROM t ORDER BY a",
            "SELECT rowid, id FROM u ORDER BY v",
        ],
    ) {
        return;
    }
    // A WITHOUT ROWID table has no rowid: referencing it errors, like sqlite.
    assert_errors_like_sqlite3(
        "CREATE TABLE w(k TEXT PRIMARY KEY, v) WITHOUT ROWID",
        "SELECT rowid FROM w",
    );
}

#[test]
fn subquery_from_matches_sqlite3() {
    // A derived table (FROM subquery): each output column inherits its affinity
    // and collation from the base column it selects.
    if !assert_rows_match_sqlite3(
        "CREATE TABLE t(a INT, b TEXT);\
         INSERT INTO t VALUES (3,'x'),(1,'y'),(2,'z')",
        &[
            "SELECT x FROM (SELECT a AS x FROM t WHERE a > 1) ORDER BY x",
            "SELECT * FROM (SELECT a, b FROM t) ORDER BY a",
            "SELECT sub.a, sub.b FROM (SELECT a, b FROM t WHERE a < 3) sub ORDER BY sub.a",
            "SELECT x FROM (SELECT a + 10 AS x FROM t) ORDER BY x",
            "SELECT a FROM (SELECT a FROM t) WHERE a = '2'", // INTEGER affinity inherited
            "SELECT x FROM (SELECT a AS x FROM t ORDER BY a LIMIT 2) ORDER BY x",
        ],
    ) {
        return;
    }

    // The derived column inherits the base column's NOCASE collation, so
    // `a = 'a'` finds 'A', as in SQLite.
    let setup = "CREATE TABLE u(a TEXT COLLATE NOCASE); INSERT INTO u VALUES ('A')";
    let q = "SELECT a FROM (SELECT a FROM u) WHERE a = 'a'";
    assert_rows_match_sqlite3(setup, &[q]);
    assert_eq!(
        fixture(setup).query(q).unwrap().rows,
        vec![vec![Value::Text("A".into())]]
    );
}

#[test]
fn scalar_and_exists_subqueries_match_sqlite3() {
    // Non-correlated scalar and EXISTS subqueries in top-level expressions, and
    // correlated scalar subqueries re-evaluated per outer row.
    assert_rows_match_sqlite3(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, g TEXT, v INT);\
         INSERT INTO t(g,v) VALUES ('a',10),('a',20),('b',5),('b',15),('b',25);\
         CREATE TABLE u(w INT); INSERT INTO u VALUES(100),(200),(300)",
        &[
            "SELECT v FROM t WHERE v > (SELECT avg(v) FROM t) ORDER BY v",
            "SELECT g, (SELECT sum(w) FROM u) AS tot FROM t",
            "SELECT g, (SELECT sum(w) FROM u) FROM t ORDER BY id",
            "SELECT v FROM t WHERE EXISTS (SELECT 1 FROM u WHERE w > 250) ORDER BY v",
            "SELECT v FROM t WHERE NOT EXISTS (SELECT 1 FROM u WHERE w > 9999) ORDER BY v",
            "SELECT count(*) FROM t WHERE v <= (SELECT max(v) FROM t WHERE g='a')",
            "SELECT v * (SELECT min(w) FROM u) FROM t",
            "SELECT v * (SELECT min(w) FROM u) FROM t ORDER BY id",
            "SELECT v FROM t WHERE v > (SELECT min(w) FROM u) - 95 ORDER BY v",
            // Correlated.
            "SELECT v FROM t a WHERE v > (SELECT avg(v) FROM t b WHERE b.g = a.g)",
            "SELECT v FROM t WHERE g = (SELECT g FROM t WHERE v = 25)",
        ],
    );
}

#[test]
fn left_join_matches_sqlite3() {
    // Unmatched left rows are NULL-extended; projection, WHERE and aggregates
    // run over the joined rows.
    assert_rows_match_sqlite3(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, g TEXT);\
         CREATE TABLE u(t_id INT, w INT); CREATE TABLE x(w_id INT, n TEXT);\
         INSERT INTO t(g) VALUES('a'),('b'),('c');\
         INSERT INTO u VALUES(1,10),(1,11),(3,30);\
         INSERT INTO x VALUES(10,'ten'),(30,'thirty')",
        &[
            "SELECT t.g, u.w FROM t LEFT JOIN u ON u.t_id=t.id ORDER BY t.id, u.w",
            "SELECT t.g, u.w FROM t LEFT JOIN u ON u.t_id=t.id WHERE u.w IS NULL ORDER BY t.id",
            "SELECT t.g, count(u.w) FROM t LEFT JOIN u ON u.t_id=t.id GROUP BY t.g ORDER BY t.g",
            "SELECT t.g, u.w FROM t LEFT JOIN u ON u.t_id=t.id AND u.w>10 ORDER BY t.id, u.w",
            "SELECT count(*) FROM t LEFT JOIN u ON u.t_id=t.id",
            "SELECT t.g, u.w, x.n FROM t LEFT JOIN u ON u.t_id=t.id LEFT JOIN x ON x.w_id=u.w \
             ORDER BY t.id, u.w",
            "SELECT t.g, u.w, x.n FROM t LEFT JOIN u ON u.t_id=t.id INNER JOIN x ON x.w_id=u.w \
             ORDER BY t.id",
        ],
    );
}

#[test]
fn right_and_full_join_match_sqlite3() {
    // A single RIGHT/FULL outer join: no ORDER BY on most, so the raw row order
    // must match sqlite's exactly.
    assert_rows_match_sqlite3(
        "CREATE TABLE t(k INT, g TEXT); CREATE TABLE u(k INT, w INT);\
         INSERT INTO t VALUES(1,'a'),(2,'b'),(3,'c');\
         INSERT INTO u VALUES(1,10),(2,20),(1,11),(9,90)",
        &[
            "SELECT t.g, u.w FROM t RIGHT JOIN u ON t.k=u.k",
            "SELECT t.g, u.w FROM t FULL JOIN u ON t.k=u.k",
            "SELECT t.g, u.w FROM t FULL OUTER JOIN u ON t.k=u.k",
            "SELECT count(*) FROM t RIGHT JOIN u ON t.k=u.k",
            "SELECT t.g, u.w FROM t RIGHT JOIN u ON t.k=u.k WHERE t.g IS NULL",
            "SELECT t.g, count(u.w) FROM t FULL JOIN u ON t.k=u.k GROUP BY t.g ORDER BY t.g",
        ],
    );
}

#[test]
fn table_wildcard_over_join_matches_sqlite3() {
    // `t.*` over a join expands to just that table's columns, for inner and
    // outer joins alike; the column names match too.
    let setup = "CREATE TABLE t(id INTEGER PRIMARY KEY, g TEXT);\
                 CREATE TABLE u(t_id INT, w INT);\
                 INSERT INTO t(g) VALUES('a'),('b');\
                 INSERT INTO u VALUES(1,10),(1,11),(2,20)";
    assert_rows_and_columns_match_sqlite3(
        setup,
        &[
            "SELECT t.* FROM t JOIN u ON u.t_id=t.id ORDER BY t.id, u.w",
            "SELECT u.* FROM t JOIN u ON u.t_id=t.id ORDER BY u.w",
            "SELECT t.*, u.w FROM t LEFT JOIN u ON u.t_id=t.id ORDER BY t.id, u.w",
            "SELECT u.*, t.g FROM t LEFT JOIN u ON u.t_id=t.id ORDER BY t.id, u.w",
            "SELECT t.* FROM t, u WHERE u.t_id=t.id ORDER BY t.id, u.w",
            "SELECT e.* FROM t e JOIN u ON u.t_id=e.id ORDER BY e.id, u.w",
            "SELECT t.* FROM t RIGHT JOIN u ON u.t_id=t.id ORDER BY t.id, u.w",
            "SELECT u.* FROM t FULL JOIN u ON u.t_id=t.id ORDER BY t.id, u.w",
            "SELECT t.*, u.w FROM t FULL JOIN u ON u.t_id=t.id ORDER BY t.id, u.w",
        ],
    );
    // An unknown qualifier is an error.
    assert_errors_like_sqlite3(setup, "SELECT x.* FROM t JOIN u ON u.t_id=t.id");
}

#[test]
fn natural_using_join_matches_sqlite3() {
    // NATURAL/USING joins coalesce each common/USING column into one output
    // column (dropping the right duplicate), for both columns and rows.
    let setup = "CREATE TABLE t(a INT, b TEXT); CREATE TABLE u(a INT, c TEXT);\
                 CREATE TABLE w(a INT, d TEXT);\
                 INSERT INTO t VALUES(1,'x'),(2,'y'),(3,'z');\
                 INSERT INTO u VALUES(1,'p'),(2,'q'),(5,'r');\
                 INSERT INTO w VALUES(1,'m'),(2,'n'),(3,'o')";
    assert_rows_and_columns_match_sqlite3(
        setup,
        &[
            "SELECT * FROM t NATURAL JOIN u ORDER BY a",
            "SELECT a, b, c FROM t NATURAL JOIN u ORDER BY a",
            "SELECT * FROM t JOIN u USING(a) ORDER BY a",
            "SELECT a FROM t JOIN u USING(a) ORDER BY a",
            "SELECT count(*) FROM t NATURAL JOIN u",
            "SELECT * FROM t JOIN u USING(a) WHERE a > 1 ORDER BY a",
            // NATURAL/USING combined with an outer join (coalesce + NULL-extend).
            "SELECT a, b, c FROM t NATURAL LEFT JOIN u ORDER BY a",
            "SELECT a, b, c FROM t LEFT JOIN u USING(a) ORDER BY a",
            "SELECT a, b, c FROM t NATURAL FULL JOIN u ORDER BY a",
            "SELECT a, b, c FROM t RIGHT JOIN u USING(a) ORDER BY a",
            "SELECT a FROM t LEFT JOIN u USING(a) WHERE c IS NULL ORDER BY a",
            // 3-table coalesced chains (every step coalesces the common `a`).
            "SELECT * FROM t NATURAL JOIN u NATURAL JOIN w ORDER BY a",
            "SELECT * FROM t JOIN u USING(a) JOIN w USING(a) ORDER BY a",
            "SELECT a, b, c, d FROM t NATURAL JOIN u NATURAL JOIN w ORDER BY a",
        ],
    );
    // A USING column missing from one side errors.
    assert_errors_like_sqlite3(setup, "SELECT * FROM t JOIN u USING(b)");
}

#[test]
fn chained_outer_joins_match_sqlite3() {
    // RIGHT/FULL in a multi-join chain (and any mix with INNER/LEFT), each join
    // processed left to right. Raw row order with no ORDER BY must match.
    assert_rows_match_sqlite3(
        "CREATE TABLE a(k INT, av TEXT); CREATE TABLE b(k INT, bv TEXT);\
         CREATE TABLE cc(k INT, cv TEXT);\
         INSERT INTO a VALUES(1,'a1'),(2,'a2'),(3,'a3');\
         INSERT INTO b VALUES(1,'b1'),(2,'b2'),(4,'b4');\
         INSERT INTO cc VALUES(2,'c2'),(3,'c3'),(5,'c5')",
        &[
            "SELECT av, bv, cv FROM a LEFT JOIN b ON a.k=b.k RIGHT JOIN cc ON cc.k=a.k",
            "SELECT av, bv, cv FROM a RIGHT JOIN b ON a.k=b.k LEFT JOIN cc ON cc.k=b.k",
            "SELECT av, bv, cv FROM a FULL JOIN b ON a.k=b.k FULL JOIN cc ON cc.k=a.k",
            "SELECT av, bv, cv FROM a RIGHT JOIN b ON a.k=b.k RIGHT JOIN cc ON cc.k=b.k",
            "SELECT count(*) FROM a FULL JOIN b ON a.k=b.k FULL JOIN cc ON cc.k=a.k",
            "SELECT av, bv, cv FROM a LEFT JOIN b ON a.k=b.k INNER JOIN cc ON cc.k=a.k",
        ],
    );
}
