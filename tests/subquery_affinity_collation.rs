//! Comparison affinity / collation against subqueries, differential vs sqlite3:
//!
//! * a scalar subquery carries its result column's affinity into a comparison,
//!   so `untyped = (SELECT int_col …)` numerically coerces the untyped side —
//!   also on the VDBE path (which cannot resolve that affinity and now defers);
//! * a folded `c IN (SELECT int_col …)` compares under NUMERIC affinity, so an
//!   index on a TEXT/BLOB-affinity `c` cannot be seeked (`sqlite3IndexAffinityOk`);
//! * a correlated outer column keeps its own collation (BINARY when undeclared),
//!   which as the left operand outranks the inner column's (`a.x = b.y` with
//!   `b.y COLLATE RTRIM` compares under BINARY).

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn out(bin: &str, sql: &str) -> String {
    let o = Command::new(bin)
        .arg(":memory:")
        .arg(sql)
        .output()
        .expect("spawn");
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

#[test]
fn subquery_comparison_affinity_and_collation() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let g = env!("CARGO_BIN_EXE_graphitesql");
    let ab = "CREATE TABLE a(x INTEGER); CREATE TABLE b(y); INSERT INTO a VALUES(1); \
              INSERT INTO b VALUES('1.0'),('1'),(1),('x');";
    let queries = [
        "SELECT y, y = (SELECT x FROM a), (SELECT x FROM a) = y FROM b;",
        "SELECT y FROM b WHERE y = (SELECT x FROM a);",
        "SELECT y FROM b WHERE (SELECT x FROM a) = y;",
        "SELECT y FROM b WHERE y <> (SELECT x FROM a);",
        "SELECT y FROM b WHERE y IS (SELECT x FROM a);",
        "SELECT y FROM b WHERE y BETWEEN (SELECT x FROM a) AND 1;",
        "SELECT y FROM b WHERE y IN (SELECT x FROM a);",
        "SELECT y FROM b WHERE y NOT IN (SELECT x FROM a);",
    ];
    for q in queries {
        for idx in ["", "CREATE INDEX bi ON b(y);"] {
            let sql = format!("{ab} {idx} {q}");
            assert_eq!(out("sqlite3", &sql), out(g, &sql), "mismatch for {sql}");
        }
    }

    let coll = [
        "CREATE TABLE a(x); CREATE TABLE b(y COLLATE RTRIM); INSERT INTO a VALUES('a'); \
         INSERT INTO b VALUES('a '); \
         SELECT (SELECT count(*) FROM b WHERE a.x = b.y), (SELECT count(*) FROM b WHERE b.y = a.x), \
         (SELECT count(*) FROM b WHERE x = y) FROM a; \
         SELECT count(*) FROM a WHERE EXISTS(SELECT 1 FROM b WHERE a.x = b.y); \
         SELECT count(*) FROM a WHERE EXISTS(SELECT 1 FROM b WHERE b.y = a.x);",
        "CREATE TABLE a(x NUMERIC); CREATE TABLE b(y COLLATE RTRIM); CREATE INDEX bi ON b(y); \
         INSERT INTO a VALUES('a'),(NULL); INSERT INTO b VALUES('a '); \
         SELECT x, (SELECT count(*) FROM b WHERE a.x IS b.y), (SELECT count(*) FROM b WHERE a.x = b.y) \
         FROM a;",
        "CREATE TABLE a(x INTEGER COLLATE NOCASE, p); CREATE TABLE b(y NUMERIC, q); \
         INSERT INTO a VALUES('2',0),('a',1),(1,2),('A',4); \
         INSERT INTO b VALUES(2,0),(1,1),('a',2),(' a',3),('1.0',4),(x'61',5); \
         SELECT p, (SELECT count(*) FROM b WHERE a.x IS b.y) FROM a ORDER BY 1;",
    ];
    for sql in coll {
        assert_eq!(out("sqlite3", sql), out(g, sql), "mismatch for {sql}");
    }
}
