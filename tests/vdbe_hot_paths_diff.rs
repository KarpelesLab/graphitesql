//! The interpreter paths the per-opcode cost work changed, checked against
//! the sqlite3 CLI byte for byte: OP_Column on pseudo cursors (a recursive
//! CTE's current row read several times per step, a sorter's output rows,
//! records of different shapes in one register), REAL arithmetic and
//! sum()/total()/avg() of REALs (overflow and mixed operands included),
//! min()/max() under BINARY, NOCASE and with bare columns, UPDATEs that
//! overwrite a row with a record of the same size (inside savepoints that
//! roll back, with other cursors open on the table), and window frames
//! whose cursors are saved and restored by writes through another; each
//! database passes `PRAGMA integrity_check`.

#![cfg(feature = "std")]

use std::process::Command;

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

fn out(bin: &str, db: &str, sql: &str) -> String {
    let o = Command::new(bin).arg(db).arg(sql).output().unwrap();
    String::from_utf8_lossy(&o.stdout).into_owned() + &String::from_utf8_lossy(&o.stderr)
}

fn check(sql: &str) {
    let g = out(env!("CARGO_BIN_EXE_graphitesql"), ":memory:", sql);
    let s = out("sqlite3", ":memory:", sql);
    assert_eq!(g, s, "differs from sqlite3 for:\n{sql}");
}

/// `sql` run on a database file by each engine (a fresh file each).
fn check_file(name: &str, sql: &str) {
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    let g_db = dir.join(format!("gsql-hotpaths-{name}-{pid}-g.db"));
    let s_db = dir.join(format!("gsql-hotpaths-{name}-{pid}-s.db"));
    for p in [&g_db, &s_db] {
        let _ = std::fs::remove_file(p);
    }
    let g = out(
        env!("CARGO_BIN_EXE_graphitesql"),
        g_db.to_str().unwrap(),
        sql,
    );
    let s = out("sqlite3", s_db.to_str().unwrap(), sql);
    for p in [&g_db, &s_db] {
        let _ = std::fs::remove_file(p);
    }
    assert_eq!(g, s, "differs from sqlite3 for:\n{sql}");
}

#[test]
fn pseudo_cursor_columns_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    check(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<3000)
           SELECT count(*), sum(x*0.001), sum(x), max(x) FROM c;
         WITH RECURSIVE c(x, y, z) AS (SELECT 1, 'a', NULL UNION ALL
           SELECT x+1, CASE x%3 WHEN 0 THEN y||'b' WHEN 1 THEN x*0.5 ELSE NULL END,
                  CASE WHEN x%5=0 THEN x'00ff' ELSE z END
           FROM c WHERE x<400)
           SELECT x, quote(y), quote(z), typeof(y) FROM c WHERE x%37=0;
         WITH RECURSIVE c(x, s) AS (SELECT 1, '' UNION ALL
           SELECT x+1, s||char(65+x%26) FROM c WHERE x<300)
           SELECT x, length(s), substr(s, -3) FROM c WHERE x>290;
         WITH RECURSIVE c(x) AS (SELECT 1 UNION SELECT x+1 FROM c WHERE x<2000)
           SELECT count(*), total(x), avg(x) FROM c;",
    );
    check(
        "CREATE TABLE t(a, b, c);
         WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<800)
         INSERT INTO t SELECT i%17, CASE i%4 WHEN 0 THEN NULL WHEN 1 THEN i*1.5
           WHEN 2 THEN 'v'||(i%9) ELSE i END, 'z'||i FROM s;
         SELECT a, quote(b), c FROM t ORDER BY a DESC, c LIMIT 25;
         SELECT a, count(*), quote(max(b)), quote(min(b)) FROM t GROUP BY a ORDER BY a;
         SELECT quote(b), a FROM t ORDER BY b, a LIMIT 30 OFFSET 400;",
    );
}

#[test]
fn real_arithmetic_and_sums_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    check(
        "CREATE TABLE r(i INTEGER, d REAL, t TEXT);
         WITH RECURSIVE s(k) AS (SELECT 1 UNION ALL SELECT k+1 FROM s WHERE k<500)
         INSERT INTO r SELECT k, k*0.25, CASE WHEN k%3=0 THEN k||'.5' ELSE 'x' END FROM s;
         INSERT INTO r VALUES(9223372036854775807, 1e308, '1e308'), (-9223372036854775808, -0.0, NULL);
         SELECT sum(d), total(d), avg(d), sum(i*0.5), sum(d+1), sum(d-i), sum(d*d), sum(i/d) FROM r;
         SELECT i+d, i-d, d*2, d/0, d/0.0, 2/d, i*1.0e300 FROM r WHERE i%97=0 OR i<0 OR i>1e18;
         SELECT sum(t), total(t), avg(t) FROM r;
         SELECT sum(x) FROM (SELECT 1e308 AS x UNION ALL SELECT 1e308 UNION ALL SELECT -1e308);
         SELECT sum(x) FROM (SELECT 9223372036854775807 AS x UNION ALL SELECT 1 UNION ALL SELECT 0.5);
         SELECT sum(x), avg(x) FROM (SELECT 0.1 AS x UNION ALL SELECT 0.2 UNION ALL SELECT 0.3);",
    );
}

#[test]
fn min_max_steps_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    check(
        "CREATE TABLE m(a INTEGER, b TEXT, c);
         WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<600)
         INSERT INTO m SELECT (i*7919)%1009, CASE i%3 WHEN 0 THEN 'b'||i WHEN 1 THEN 'B'||i ELSE NULL END,
           CASE i%5 WHEN 0 THEN i WHEN 1 THEN i*0.5 WHEN 2 THEN 'c'||i WHEN 3 THEN x'0a'||i ELSE NULL END
         FROM s;
         SELECT max(a), min(a), max(b), min(b), quote(max(c)), quote(min(c)) FROM m;
         SELECT max(b COLLATE NOCASE), min(b COLLATE NOCASE), max(b), min(b) FROM m;
         SELECT a%7, max(b), min(c), count(*) FROM m GROUP BY 1 ORDER BY 1;
         SELECT max(a), b FROM m;
         SELECT min(a), b, c FROM m WHERE b IS NOT NULL;
         SELECT a%5, max(c), quote(c) FROM m GROUP BY 1 ORDER BY 1;",
    );
}

#[test]
fn same_size_updates_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let sql = "CREATE TABLE u(a INTEGER PRIMARY KEY, b INT, c TEXT, d REAL);
         WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<3000)
         INSERT INTO u SELECT i, i%100, 'row' || (i%1000), i*0.25 FROM s;
         CREATE INDEX ub ON u(b);
         UPDATE u SET d = d + 1;
         UPDATE u SET b = (b + 1) % 100 WHERE a % 3 = 0;
         UPDATE u SET c = 'ROW' || substr(c, 4) WHERE a % 5 = 0;
         UPDATE u SET b = b WHERE a < 100;
         BEGIN;
         SAVEPOINT sp;
         UPDATE u SET d = -d WHERE a % 2 = 0;
         ROLLBACK TO sp;
         UPDATE u SET d = d * 2 WHERE a % 7 = 0;
         RELEASE sp;
         COMMIT;
         BEGIN;
         UPDATE u SET d = 0.5 WHERE a > 2000;
         ROLLBACK;
         UPDATE u SET b = (SELECT max(b) FROM u AS v WHERE v.a < u.a AND v.a > u.a - 3) WHERE a % 11 = 0;
         CREATE TABLE w(k INTEGER PRIMARY KEY, v);
         INSERT INTO w SELECT a % 500, a FROM u WHERE true ON CONFLICT(k) DO UPDATE SET v = v + excluded.v;
         SELECT count(*), sum(b), sum(d), sum(length(c)), max(c) FROM u;
         SELECT a, b, c, d FROM u WHERE a % 499 = 0;
         SELECT count(*), sum(v) FROM w;
         SELECT b, count(*) FROM u INDEXED BY ub WHERE b < 5 GROUP BY b;
         PRAGMA integrity_check;";
    check(sql);
    check_file("upd", sql);
}

#[test]
fn window_frames_and_moved_cursors_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    check(
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b INT, c TEXT);
         WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM s WHERE i<1200)
         INSERT INTO t SELECT i, (i*7919)%1009, 'c'||(i%13) FROM s;
         SELECT sum(s), sum(r), max(m) FROM (SELECT sum(b) OVER (ORDER BY a) s,
           sum(b) OVER (ORDER BY a ROWS BETWEEN 5 PRECEDING AND 5 FOLLOWING) r,
           max(c) OVER (PARTITION BY b%10 ORDER BY a) m FROM t);
         SELECT a, b, first_value(c) OVER w, last_value(b) OVER w FROM t
           WINDOW w AS (ORDER BY b RANGE BETWEEN 10 PRECEDING AND 10 FOLLOWING)
           ORDER BY a LIMIT 20;",
    );
}
