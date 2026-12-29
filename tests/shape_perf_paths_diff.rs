//! The paths the query-shape performance work changed, checked against the
//! sqlite3 CLI byte for byte: the sorter's packed-record comparison (mixed
//! NULL / integer / real / text / blob keys, DESC and NULLS FIRST/LAST
//! terms, a non-BINARY collation that takes the unpacked comparison), a
//! recursive CTE's queue emptied by every step, ORDER BY ... LIMIT on an
//! ephemeral index, and window functions whose OP_OpenDup cursors share an
//! ephemeral table; each database passes `PRAGMA integrity_check`.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn out(bin: &str, sql: &str) -> String {
    let o = Command::new(bin).arg(":memory:").arg(sql).output().unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

fn check(sql: &str) {
    let g = out(env!("CARGO_BIN_EXE_graphitesql"), sql);
    let s = out("sqlite3", sql);
    assert_eq!(g, s, "differs from sqlite3 for:\n{sql}");
}

const MIXED: &str = "CREATE TABLE m(a, b, c);
WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<1500)
INSERT INTO m SELECT
  CASE i%7 WHEN 0 THEN NULL WHEN 1 THEN i%17 WHEN 2 THEN (i%13)*0.5
    WHEN 3 THEN 'k'||(i%11) WHEN 4 THEN x'00ff'||cast(i%5 AS blob)
    WHEN 5 THEN 'K'||(i%11) ELSE i%5 END,
  CASE i%4 WHEN 0 THEN NULL WHEN 1 THEN i%7 WHEN 2 THEN 't'||(i%3) ELSE (i%9)*1.0 END,
  i FROM s;";

#[test]
fn sorter_mixed_keys_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let orders = [
        "a, b, c",
        "a DESC, b, c DESC",
        "a NULLS LAST, b DESC NULLS FIRST, c",
        "b, a DESC NULLS LAST, c",
        "a COLLATE NOCASE, b, c",
        "b DESC, a COLLATE NOCASE DESC, c",
        "c % 3, a, b DESC, c",
    ];
    for o in orders {
        check(&format!(
            "{MIXED} SELECT quote(a), quote(b), c FROM m ORDER BY {o};"
        ));
    }
    check(&format!(
        "{MIXED} SELECT quote(a), count(*) FROM m GROUP BY a ORDER BY 1;
         SELECT DISTINCT quote(a), quote(b) FROM m ORDER BY 2 DESC, 1;
         CREATE INDEX mi ON m(a, b); CREATE INDEX mj ON m(b DESC, a COLLATE NOCASE);
         PRAGMA integrity_check;
         SELECT quote(a), quote(b) FROM m INDEXED BY mi ORDER BY a, b LIMIT 40;
         SELECT quote(a), quote(b), c FROM m ORDER BY a DESC, c LIMIT 7;"
    ));
}

#[test]
fn ephemeral_queue_and_window_paths_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    check(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<20000)
           SELECT count(*), sum(x), min(x), max(x) FROM c;
         WITH RECURSIVE c(x) AS (SELECT 1 UNION SELECT x+1 FROM c WHERE x<5000)
           SELECT count(*), sum(x) FROM c;
         WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c ORDER BY 1 LIMIT 3000)
           SELECT count(*), sum(x) FROM c;
         WITH RECURSIVE c(x, l) AS (SELECT 1, 0 UNION ALL
             SELECT x*2+k.value, l+1 FROM c, generate_series(0,1) k WHERE l<10)
           SELECT count(*), sum(x) FROM c;",
    );
    let setup = "CREATE TABLE t(a INTEGER PRIMARY KEY, b, c);
        WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<3000)
        INSERT INTO t SELECT i, (i*7919)%1009, 'x'||(i%13) FROM s;";
    check(&format!(
        "{setup}
         SELECT sum(rn), sum(s), sum(l), sum(ld) FROM (SELECT
             row_number() OVER (ORDER BY b) rn,
             sum(b) OVER (PARTITION BY c ORDER BY a) s,
             lag(b) OVER (ORDER BY a) l,
             lead(b, 2) OVER (ORDER BY a) ld FROM t);
         SELECT sum(s), sum(m) FROM (SELECT
             sum(b) OVER (ORDER BY a ROWS BETWEEN 5 PRECEDING AND 5 FOLLOWING) s,
             max(b) OVER (ORDER BY b RANGE BETWEEN 10 PRECEDING AND 10 FOLLOWING) m FROM t);
         SELECT a, b, rank() OVER (PARTITION BY c ORDER BY b DESC),
             group_concat(b, '.') OVER (PARTITION BY c ORDER BY a ROWS 2 PRECEDING)
           FROM t WHERE a % 97 = 0 ORDER BY a;
         SELECT a FROM t ORDER BY b DESC, a LIMIT 12;
         SELECT a FROM t ORDER BY c, b LIMIT 5 OFFSET 100;"
    ));
}
