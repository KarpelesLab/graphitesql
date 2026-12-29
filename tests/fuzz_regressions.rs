//! Regressions found by the differential SQL fuzzer (`tests/fuzz_sql.rs`),
//! minimized, each checked against the `sqlite3` oracle through both shells
//! (stdout and stderr must match byte for byte).

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn run(bin: &str, script: &str) -> (String, String) {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

fn assert_same(label: &str, script: &str) {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let s = run("sqlite3", script);
    let g = run(env!("CARGO_BIN_EXE_graphitesql"), script);
    assert_eq!(
        s, g,
        "{label}: output differs from sqlite3\nscript:\n{script}"
    );
}

/// `likely(X) BETWEEN …` copied the operand without its argument list and
/// then panicked looking through the `likely()`.
#[test]
fn likely_between_operand() {
    assert_same(
        "likely-between",
        "CREATE TABLE t(a);
         INSERT INTO t VALUES (1), (5), ('x');
         SELECT likely(1) BETWEEN 0 AND 2, unlikely(1) BETWEEN 0 AND 3,
                likelihood(1, 0.5) BETWEEN 0 AND 3;
         SELECT a FROM t WHERE likely(a) BETWEEN 1 AND 2;
         SELECT a FROM t WHERE unlikely(a COLLATE NOCASE) BETWEEN 'W' AND 'Y';
        ",
    );
}

/// 3.55's OP_MustBeInt takes any integral real (including -0.0) as is.
#[test]
fn negative_zero_rowid() {
    assert_same(
        "negzero-ipk",
        "CREATE TABLE t(a INTEGER PRIMARY KEY, b);
         INSERT INTO t VALUES (-0.0, 1);
         INSERT INTO t VALUES (2.0, 2);
         INSERT OR REPLACE INTO t VALUES (-0.0, 3);
         SELECT * FROM t;
         SELECT * FROM t LIMIT -0.0;
        ",
    );
}

/// The text functions read their arguments as C strings: a NUL ends the
/// trim set, a pattern starting with NUL replaces nothing, and `substr`
/// stops at a NUL; a huge negative start with no length keeps the string.
#[test]
fn text_functions_c_string_semantics() {
    assert_same(
        "c-strings",
        "SELECT hex(ltrim(x'0035', x'00')), hex(rtrim('5' || char(0), char(0))),
                hex(trim('ab', 'a' || char(0) || 'b'));
         SELECT hex(replace(x'00', x'00', 'ab%')), hex(replace('a' || char(0), x'0061', 'z')),
                hex(replace('abc', 'b', x'00'));
         SELECT substr('55', -18446744073709551616), substr(1.5, -9223372036854775808),
                substr('-9223372036854775808', -9223372036854775808),
                substr('abc', -9223372036854775808, 9223372036854775807),
                substr('abc', -5, 4), substr('abc', 0, 2), substr('abc', 2, -5);
         SELECT hex(substr('a' || char(0) || 'bc', 1, 3)), hex(substr('a' || char(0) || 'bc', -2)),
                hex(substr(x'610062', 2)), hex(substr(x'610062', -1, 5));
        ",
    );
}

/// `sqlite_stat1` names a WITHOUT ROWID table's PRIMARY KEY index by the
/// table's own name; ignoring that row skewed the plan to a non-covering
/// index scan.
#[test]
fn stat1_without_rowid_primary_key() {
    assert_same(
        "stat1-wr-pk",
        "CREATE TABLE t0(c0 REAL, c1 NUMERIC, c2 VARCHAR(5), PRIMARY KEY(c0)) WITHOUT ROWID;
         CREATE INDEX i0_0 ON t0(c2);
         INSERT INTO t0 VALUES ('a', 7, -5);
         INSERT INTO t0 VALUES (7, 2.0, 'A');
         ANALYZE;
         SELECT * FROM sqlite_stat1 ORDER BY idx;
         EXPLAIN QUERY PLAN SELECT a0.c1, a1.c2 FROM t0 AS a0, t0 AS a1;
         SELECT DISTINCT min(a1.c2 >> a0.c1, round(a0.c0, a0.c0)), a1.c0
           FROM t0 AS a0 CROSS JOIN t0 AS a1 ORDER BY 1, 2;
        ",
    );
}

/// COMMIT of a transaction that wrote nothing left its savepoints behind,
/// so a later `ROLLBACK TO` found one (and opened a transaction).
#[test]
fn savepoints_end_with_read_only_commit() {
    assert_same(
        "savepoint-readonly-commit",
        "BEGIN; SAVEPOINT s1;
         COMMIT;
         ROLLBACK TO s1;
         RELEASE s1;
         BEGIN;
         COMMIT;
         SAVEPOINT s2; ROLLBACK TO s2; RELEASE s2;
         ROLLBACK TO s2;
        ",
    );
}

/// A DISTINCT over a UNIQUE index with stat1 read `aiRowLogEst[]` past its
/// key columns (an out-of-bounds panic).
#[test]
fn distinct_unique_index_with_stat1() {
    assert_same(
        "distinct-stat1",
        "CREATE TABLE t0(c0 INTEGER PRIMARY KEY, c1 TEXT, c2 UNIQUE);
         INSERT INTO t0 VALUES (2, 6, 4294967296);
         ANALYZE;
         SELECT DISTINCT c0, a0.c2 FROM t0 AS a0 WHERE c2 ORDER BY 1, 2;
        ",
    );
}

/// VACUUM's bulk loader wrote a 3-byte index cell (cells take at least 4
/// bytes), which the next write found out of range.
#[test]
fn vacuum_tiny_index_cells() {
    assert_same(
        "vacuum-tiny-cell",
        "CREATE TABLE t2(c0 BLOB, c1 NUMERIC, PRIMARY KEY(c0)) WITHOUT ROWID;
         CREATE INDEX i2_0 ON t2(c0);
         INSERT INTO t2 VALUES (0, 'a');
         VACUUM;
         PRAGMA integrity_check;
         DELETE FROM t2;
         PRAGMA integrity_check;
         SELECT count(*) FROM t2;
        ",
    );
}

/// upper()/lower() fold every byte of the text (NULs included); numeric
/// conversion of a text stops at a NUL (3.55's sqlite3AtoF).
#[test]
fn case_and_numeric_with_nul() {
    assert_same(
        "nul-bytes",
        "SELECT upper(x'00') = '', length(upper(x'00')), hex(upper(x'00')), hex(lower(x'0041'));
         SELECT sum('2' || x'00'), typeof(sum('2' || x'00')), total('2' || x'00'), avg('2' || x'00');
        ",
    );
}

/// 3.55's OP_SeekRowid takes an integral real (-0.0 too) as the rowid.
#[test]
fn seek_rowid_real_key() {
    assert_same(
        "seekrowid-real",
        "CREATE TABLE t0(c0 INTEGER PRIMARY KEY, c2);
         INSERT INTO t0 VALUES (0, -1), (3, 1);
         SELECT count(*) FROM t0 WHERE c0 = -0.0;
         SELECT count(*) FROM t0 WHERE c0 IN (-0.0, 5);
         SELECT * FROM t0 WHERE c0 = 3.0;
         SELECT * FROM t0 WHERE c0 = '3.0';
         SELECT * FROM t0 WHERE c0 = 3.5;
         SELECT count(*) FROM t0 AS a0 JOIN t0 AS a1 ON (a1.c0 IN (a0.c2, 'ab%', 0.5, -0.0));
        ",
    );
}

/// sum()/total()/avg() and the numeric conversions of a non-UTF-8 text use
/// its numeric prefix (sqlite3_value_double / _int64), not 0.
#[test]
fn non_utf8_text_numeric_prefix() {
    assert_same(
        "non-utf8-numeric",
        "CREATE TABLE t0(c0 BLOB, c1 INT, PRIMARY KEY(c0)) WITHOUT ROWID;
         INSERT INTO t0 VALUES (x'ff', 8), (x'fe', 3);
         SELECT a0.c0 = x'ff', total(a0.c1 || c0), sum(a0.c1 || c0), avg(a0.c1 || c0)
           FROM t0 AS a0 GROUP BY a0.c0 ORDER BY 1, 2;
         SELECT abs('-9223372036854775808' || x'ff'), abs('5' || x'ff'), abs(x'ff');
         SELECT substr('abcdef', '3' || x'ff'), CAST('12' || x'ff' AS INTEGER),
                char('65' || x'ff'), zeroblob('3' || x'ff') = x'000000';
        ",
    );
}

/// The prefix operators bind tighter than COLLATE (`-0.0 COLLATE NOCASE` is
/// `(-0.0) COLLATE NOCASE`, a REAL -0.0), and NOCASE compares as C strings.
#[test]
fn collate_precedence_and_nocase_nul() {
    assert_same(
        "collate-precedence",
        "SELECT typeof(-0.0 COLLATE NOCASE), -'a' COLLATE NOCASE = 'A', ~5 COLLATE BINARY,
                'a' || 'B' COLLATE NOCASE = 'ab', +'x' COLLATE NOCASE = 'X';
         CREATE TABLE t(a NUMERIC, b TEXT);
         INSERT INTO t VALUES (-0.0 COLLATE NOCASE, x'ff'), (1, '0');
         SELECT a, typeof(a) FROM t;
         SELECT x'00' || ('a' COLLATE NOCASE) < x'00' || 'B';
         SELECT quote(x'00' || (b COLLATE NOCASE)) FROM t ORDER BY x'00' || (b COLLATE NOCASE), 1;
        ",
    );
}

/// NOT NULL strength reduction applies only when every enclosing name
/// context is a WHERE clause too: folding `a1.c0 NOT NULL` (a WITHOUT ROWID
/// primary key) inside a subquery of a result column hid the outer
/// reference, and the aggregate around it moved to the outermost query.
#[test]
fn notnull_reduction_needs_where_in_all_contexts() {
    assert_same(
        "notnull-outer-where",
        "CREATE TABLE t0(c0, c1 INT, PRIMARY KEY(c0)) WITHOUT ROWID;
         INSERT INTO t0 VALUES (1, 2), (2, 3);
         SELECT 1 > (SELECT count(EXISTS (SELECT c0, 1, (SELECT (a0.c1, CASE WHEN a3.c0 THEN a0.c1 END)
                FROM t0 JOIN t0 a5 ON CAST(a5.c0 AS)) FROM t0 a3 WHERE a1.c0 NOT NULL ORDER BY 3))
                FROM t0 a1 LIMIT 1) FROM t0 a0;
         EXPLAIN SELECT 1 > (SELECT count(EXISTS (SELECT 1 FROM t0 a3 WHERE a1.c0 NOT NULL))
                FROM t0 a1 LIMIT 1) FROM t0 a0;
         SELECT (SELECT count(*) FROM t0 a3 WHERE a1.c0 NOT NULL AND a3.c0 IS NULL)
           FROM t0 a1 WHERE a1.c0 NOT NULL;
        ",
    );
}

/// The window rewrite walks each earlier arm of a compound subquery one
/// level deeper than the arm after it (`selectWindowRewriteSelectCb`), so an
/// outer aggregate in such an arm is not pulled into the window subquery.
#[test]
fn window_rewrite_compound_arm_depth() {
    assert_same(
        "window-compound-depth",
        "CREATE TABLE t0(c0 NUMERIC, c1 BLOB);
         CREATE TABLE t1(c0 VARCHAR1, PRIMARY KEY(c0)) WITHOUT ROWID;
         INSERT INTO t0 VALUES (-2, 'b');
         INSERT OR IGNORE INTO t0 VALUES (-5, 10);
         SELECT max(a0.c0) OVER (ORDER BY a0.c0), EXISTS (SELECT NULL, unicode(EXISTS (SELECT NULL IN (SELECT coalesce((SELECT EXISTS (SELECT a9.c1, max(a1.c0) FROM t1 AS a8 JOIN t0 AS a9 ON a9.c1) FROM t0 AS a6 CROSS JOIN t1 AS a7 WHERE CASE a4.c0 WHEN NULL THEN NULL END), NULL) FROM t1 AS a5 WHERE +NULL), lag(c0) OVER (ORDER BY a4.c0) FROM t1 AS a4)) FROM t1 AS a3 WHERE NULL EXCEPT SELECT 2.0, 2) FROM t0 AS a0 LEFT JOIN t0 AS a1 ON NULL LEFT JOIN t1 AS a2 ON NULL WHERE '10';
         SELECT max(a0.c0) OVER (), EXISTS (SELECT 1 FROM t0 a3 WHERE EXISTS (SELECT max(a1.c0) FROM t0 a8) EXCEPT SELECT 2) FROM t0 a0, t0 a1;
        ",
    );
}

/// A COLLATE node does not take its operand's `EP_HasFunc`: a constant WHERE
/// term with a function under a COLLATE is factored into the initialization
/// code (run even over empty tables), not behind an `OP_Once`.
#[test]
fn collate_hides_function_from_const_factoring() {
    assert_same(
        "collate-hasfunc",
        "CREATE TABLE t0(c0 TEXT, c3 INTEGER);
         CREATE TABLE t1(c0 REAL, c1 INTEGER UNIQUE, PRIMARY KEY(c0)) WITHOUT ROWID;
         SELECT EXISTS (SELECT NULL, lag(a3.c3) OVER (ORDER BY a3.c0) FROM t0 AS a3 LEFT JOIN t0 AS a4 ON ' 1' CROSS JOIN t1 AS a5 WHERE -NULL * zeroblob(4294967296) COLLATE NOCASE), 'x y', octet_length(a0.c0 < a0.c1) FROM t1 AS a0 LEFT JOIN t0 AS a1 ON substr('abc', 3) CROSS JOIN t0 AS a2 WHERE replace(-4, a2.c0, nullif(NULL, NULL)) INTERSECT SELECT x'ff', '', 'a';
         EXPLAIN SELECT 1 FROM t0 AS a3 WHERE -NULL * zeroblob(4294967296) COLLATE NOCASE;
         EXPLAIN SELECT 1 FROM t0 WHERE abs(-1) COLLATE NOCASE + 1;
         SELECT 1 FROM t0 WHERE (SELECT 1) COLLATE NOCASE + 1;
         SELECT (SELECT max(c0) FROM t1) COLLATE NOCASE || 'x', 1 + ((SELECT 2) COLLATE BINARY);
         SELECT abs(-1) COLLATE NOCASE IN ();
        ",
    );
}

/// "misuse of aggregate: f()" is a coding error SQLite records and codes on
/// past (the last one, with its offset, is reported); a select whose
/// `sqlite3WhereBegin` meets the error at a `pParse->nErr` check fails, and
/// the expression around the subquery goes on coding.
#[test]
fn misuse_of_aggregate_reports_the_last() {
    assert_same(
        "misuse-0",
        "CREATE TABLE t0(c0 INTEGER PRIMARY KEY);
         CREATE TABLE t1( c1 NUMERIC, c2 NUMERIC);
         SELECT  a0.c1, a1.c2, count(EXISTS (SELECT  a2.c0, c0, count(a1.c2 <> -4) FROM t0 AS a2 GROUP BY a2.c0, 3)) FROM t1 AS a0 JOIN t1 AS a1 ON CASE WHEN a1.c1 THEN a1.c1 END GROUP BY a0.c1, a1.c2;
        ",
    );
    assert_same(
        "misuse-1",
        "CREATE TABLE t0(c0 INTEGER PRIMARY KEY, c1 BLOB);
         CREATE TABLE t1( c2 );
         SELECT a0.c0, c0, count(14 LIKE '%'), total(c0 = a0.c0), avg(length(c0)) FROM t0 AS a0 WHERE lower(c1 IN (SELECT count(CASE WHEN 1.5 THEN 13 ELSE a0.c1 END) FROM t1 AS a1 WHERE ltrim(NULL))) LIKE 'A' GROUP BY a0.c0, c0;
        ",
    );
    assert_same(
        "misuse-2",
        "CREATE TABLE t0(c0 BLOB);
         CREATE TABLE t1(c0 INT, PRIMARY KEY(c0)) WITHOUT ROWID;
         CREATE TABLE t2(c0 BLOB UNIQUE, c3 INTEGER, PRIMARY KEY(c0)) WITHOUT ROWID;
         SELECT a2.c0 FROM t0 AS a0, t2 AS a1 JOIN t0 AS a2 ON EXISTS (SELECT DISTINCT c0, avg(length(a1.c0)), avg(ifnull(100, a2.c0)) FROM t1 AS a3 WHERE CAST(NULL AS TEXT) GROUP BY c0 HAVING count(2 IS a1.c3) > 9223372036854775807  LIMIT 1 OFFSET 3) WHERE NULL ORDER BY 1 DESC;
        ",
    );
    assert_same(
        "misuse-3",
        "CREATE TABLE t0(c0 INTEGER, c1 INTEGER, PRIMARY KEY(c0)) WITHOUT ROWID;
         WITH w AS (SELECT a0.c0 FROM t0 AS a0 WHERE min(NULL IN (SELECT  max(a0.c0) FROM t0 AS a1, t0 AS a2 WHERE substr((SELECT CAST(NULL AS REAL) FROM t0 AS a3 WHERE replace(CAST(a0.c0 IN ( ' 1') AS BLOB), (SELECT min((SELECT NULL FROM t0 AS a5 WHERE a0.c0)) FROM t0 AS a4 ), CAST(NULL AS NUMERIC))) LIKE 'A', printf( 1.5))), c1) ) SELECT count(*) FROM w;
        ",
    );
    assert_same(
        "misuse-4",
        "CREATE TABLE t0(c0 INTEGER, c1 INTEGER, PRIMARY KEY(c0)) WITHOUT ROWID;
         WITH w AS (SELECT a0.c0 FROM t0 AS a0 WHERE min(((c1 + c1) NOT IN (SELECT DISTINCT max(a0.c0) FROM t0 AS a1, t0 AS a2 WHERE substr(((SELECT CAST((a1.c1 IS NOT NULL) AS REAL) FROM t0 AS a3 WHERE replace(CAST((a0.c0 NOT IN (a2.c0, ' 1')) AS BLOB), (SELECT min((SELECT ((x'' IS a1.c1) IS NULL) FROM t0 AS a5 WHERE a0.c0)) FROM t0 AS a4 LIMIT 4), CAST((a1.c1 LIKE 'a%') AS NUMERIC))) LIKE 'A'), printf('%d', 1.5), coalesce((a1.c1 NOT IN (SELECT (('A' NOT IN (SELECT 1.5 FROM t0 AS a4 LEFT JOIN t0 AS a5 ON a4.c1 WHERE 1.5)) == (-0.0 GLOB '[a-c]*')) FROM t0 AS a3)), (a1.c1 IS NULL), a0.c0)))), c1) ORDER BY 1) SELECT count(*) FROM w;
        ",
    );
}

/// NOCASE stops comparing at a NUL in both strings, then the lengths decide
/// (`sqlite3StrNICmp` returns 0 there): `x'00' || '3'` and `x'00' || '-0.0'`
/// are distinct.
#[test]
fn nocase_nul_then_length() {
    assert_same(
        "nocase-nul-length",
        "CREATE TABLE t1(c0 TEXT);
         INSERT INTO t1 VALUES ('-0.0'), ('3'), ('3');
         SELECT DISTINCT hex((x'00' || c0) COLLATE NOCASE) FROM t1 ORDER BY 1 DESC;
         SELECT count(DISTINCT (x'00' || c0) COLLATE NOCASE) FROM t1;
         SELECT (x'00' || '3') COLLATE NOCASE = (x'00' || '-0.0'),
                (x'00' || 'a') COLLATE NOCASE = (x'00' || 'B'),
                (x'00' || 'a') COLLATE NOCASE < (x'00' || 'bb');
        ",
    );
}

/// `sqlite3ExprCoveredByIndex` does not look into subqueries: a constant
/// `5 IN (SELECT …)` term is coded in the index-covered pass, ahead of a
/// later covered term.
#[test]
fn covered_by_index_ignores_subqueries() {
    assert_same(
        "covered-subquery",
        "CREATE TABLE t0(c0, c1 BLOB, c3 TEXT, PRIMARY KEY(c0)) WITHOUT ROWID;
         CREATE INDEX i0_1 ON t0(c3);
         INSERT INTO t0 VALUES (1, 2, 'abc'), (2, 3, 'xyz');
         EXPLAIN SELECT 1 FROM t0 AS a0 JOIN t0 AS a1 ON a0.c3 LIKE '%b%' WHERE 5 IN (SELECT 5 FROM t0 AS a2) ORDER BY a0.c3, a0.c0, a0.c1;
         EXPLAIN SELECT a0.c1 FROM t0 AS a0 WHERE 5 IN (SELECT 5 FROM t0 AS a2) AND a0.c3 LIKE '%b%' ORDER BY a0.c3;
         SELECT a0.c1 FROM t0 AS a0 WHERE 2 IN (SELECT c0 FROM t0 AS a2) AND a0.c3 LIKE '%b%' ORDER BY a0.c3;
        ",
    );
}

/// A DELETE whose WHERE is a subquery under a COLLATE is still not run
/// one-pass over several rows.
#[test]
fn delete_where_collated_subquery() {
    assert_same(
        "delete-collate-subquery",
        "CREATE TABLE t0(c0 NUMERIC, c1 REAL, PRIMARY KEY(c0)) WITHOUT ROWID;
         INSERT OR IGNORE INTO t0 VALUES ('A', 15);
         INSERT OR REPLACE INTO t0 VALUES (-1, x'');
         DELETE FROM t0 WHERE ((SELECT DISTINCT iif(CAST(a1.c0 AS BLOB), (a1.c0 OR t0.c0), a1.c0) FROM t0 AS a1) COLLATE NOCASE);
         SELECT * FROM t0;
        ",
    );
}

/// The infix LIKE / GLOB / `->` operators are function calls (`EP_HasFunc`),
/// which keeps `0 AND x LIKE y` from folding at parse time: names inside are
/// still resolved (and their errors raised).
#[test]
fn and_fold_blocked_by_infix_functions() {
    assert_same(
        "and-fold-like",
        "CREATE TABLE t0(c1);
         SELECT 1 FROM t0 WHERE 0 AND nosuch LIKE 'a';
         SELECT 1 FROM t0 WHERE 0 AND nosuch GLOB 'a';
         SELECT 1 FROM t0 WHERE 0 AND nosuch NOT LIKE 'a' ESCAPE 'x';
         SELECT 1 FROM t0 WHERE 0 AND nosuch -> 'a';
         SELECT 1 FROM t0 WHERE 0 AND (1 IN (SELECT nosuch)) LIKE 'a';
         SELECT 1 FROM t0 WHERE 0 AND 1 IN (SELECT nosuch);
         EXPLAIN SELECT 1 FROM t0 WHERE 0 AND c1 LIKE 'a';
        ",
    );
}

/// A COLLATE node does not carry its operand's `EP_Subquery` (C's
/// `sqlite3ExprAddCollateToken`): `(SELECT …) | ((SELECT …) COLLATE x)`
/// computes the collated (right) operand first, which also decides which
/// "misuse of aggregate" is raised; DELETE reads `NC_Subquery` instead.
#[test]
fn collate_drops_subquery_flag() {
    assert_same(
        "collate-subquery-order",
        "CREATE TABLE t0(c0, c1, c2);
         CREATE TABLE t1(a INTEGER PRIMARY KEY, b);
         EXPLAIN SELECT 1 FROM t0 AS a2 WHERE (SELECT abs(a2.c1) FROM t0 AS a3) | ((SELECT abs(a2.c2) FROM t0 AS a3) COLLATE RTRIM);
         SELECT 1 FROM t0 AS a2 WHERE EXISTS (SELECT 1 FROM t0 AS a3 GROUP BY a3.c0 HAVING total(a2.c1) > '10') | ((SELECT count(a2.c1) FROM t0 AS a3) COLLATE RTRIM);
         SELECT 1 FROM t0 AS a2 WHERE (SELECT total(a2.c1) FROM t0 AS a3) | ((SELECT count(a2.c1) FROM t0 AS a3) COLLATE RTRIM);
         SELECT 1 FROM t0 AS a2 WHERE ((SELECT total(a2.c1) FROM t0 AS a3) COLLATE RTRIM) | ((SELECT count(a2.c1) FROM t0 AS a3));
         SELECT 1 FROM t0 AS a2 WHERE nullif((SELECT max(a2.c0) FROM t0 AS a6), 1) <> ((a2.c1 IN (SELECT sum(a2.c1) FROM t0 AS a3)) COLLATE NOCASE);
         EXPLAIN DELETE FROM t0 WHERE ((SELECT max(b) FROM t1) COLLATE NOCASE) = c0;
         EXPLAIN DELETE FROM t0 WHERE c1 IN (SELECT b FROM t1) COLLATE NOCASE;
         EXPLAIN DELETE FROM t0 WHERE c1 = 3 AND (EXISTS (SELECT 1 FROM t1 WHERE a=c2) COLLATE BINARY);
         EXPLAIN UPDATE t0 SET c1=1 WHERE ((SELECT max(b) FROM t1) COLLATE NOCASE) = c0;
        ",
    );
}

/// `iif()` / `if()` stay function calls (`INLINEFUNC_iif`, coded as a CASE),
/// so they carry `EP_HasFunc`: `iif(…) IN (…) AND 0` is not folded at parse
/// time and the names inside are still resolved.
#[test]
fn iif_is_a_function_call() {
    assert_same(
        "iif-hasfunc",
        "CREATE TABLE t0(a, b, c);
         INSERT INTO t0 VALUES (1, 2, 3), (NULL, 0, 'x');
         SELECT iif(a, b, c), iif(a, b), if(a, b, c, a, b), iif(1, 'a', abs(-9223372036854775808)) FROM t0;
         SELECT 1 FROM t0 WHERE iif(a, b, c) IN (1, 2) AND 0;
         SELECT 1 FROM t0 WHERE iif(a, nosuch, c) IN (1, 2) AND 0;
         EXPLAIN SELECT 1 FROM t0 WHERE iif(a, b, c) IN (SELECT b FROM t0) AND 0;
         EXPLAIN SELECT iif(a, b, c), iif(1, 2, 3) FROM t0 WHERE iif(a, 1, 0);
         SELECT iif(1);
         SELECT iif(a, b) OVER () FROM t0;
         SELECT (SELECT ('' COLLATE NOCASE) FROM t0 AS a3 WHERE ((iif(-9223372036854775808, a3.b, a3.a) IN (SELECT DISTINCT max((a2.b GLOB '*b*')) FROM t0 AS a5 LIMIT 1)) AND ('b' IS NULL))), -1 FROM t0 AS a2;
        ",
    );
}

/// A single-row `VALUES` of an INSERT takes a select id (parse.y's
/// `sqlite3SelectNew`) before it is unpacked: the subqueries of the upsert,
/// of RETURNING and of later trigger steps are numbered after it.
#[test]
fn insert_values_takes_a_select_id() {
    assert_same(
        "insert-values-selid",
        "CREATE TABLE t2(x UNIQUE, y);
         CREATE TABLE t3(p, q);
         CREATE TABLE log(m, n);
         EXPLAIN QUERY PLAN INSERT INTO t2 VALUES(1, 2) ON CONFLICT(x) DO UPDATE SET y = (SELECT max(q) FROM t3);
         EXPLAIN QUERY PLAN INSERT INTO t2 VALUES((SELECT 1 FROM t3), 2) ON CONFLICT(x) DO UPDATE SET y = 5 WHERE y IN (SELECT q FROM t3);
         EXPLAIN QUERY PLAN INSERT INTO t2 VALUES(1, 2) RETURNING (SELECT max(q) FROM t3), x IN (SELECT p FROM t3);
         CREATE TRIGGER tr AFTER INSERT ON t2 BEGIN
           INSERT INTO log VALUES ('ins', 5);
           INSERT INTO log SELECT 'z', 1 WHERE new.x IN (SELECT p FROM t3);
         END;
         EXPLAIN INSERT INTO t2 VALUES(1, 2);
        ",
    );
}

/// A misuse-of-aggregate query and a "no such column" query from the
/// fuzzer (the error raised last / first must be SQLite's).
#[test]
fn fuzz_r28_error_order() {
    assert_same(
        "r28-errors",
        "CREATE TABLE t0(c0 REAL, c1  DEFAULT -1);
         SELECT NOT ((a0.c0 IS c0)), max((4294967296 GLOB '[a-c]*'), (c0 IN ('1.5', 1e3))), (quote(0) IN (SELECT (a0.c1 COLLATE NOCASE) FROM t0 AS a1 WHERE (EXISTS (SELECT a4.c0, avg(a0.c0), min(x''), total((a1.c1 IS NULL)) FROM t0 AS a2 LEFT JOIN t0 AS a3 ON round(a2.c1, a3.c0) CROSS JOIN t0 AS a4 WHERE (((EXISTS (SELECT DISTINCT a5.c0, a5.c1, group_concat((a4.c0 NOT IN (SELECT CAST(trim(a0.c1) AS REAL) FROM t0 AS a7 WHERE a7.c0)), ','), count(*), count(*) FROM t0 AS a5 CROSS JOIN t0 AS a6 WHERE (+((8 NOT BETWEEN a0.c1 AND 100)) IS (CAST(a6.c1 AS REAL) COLLATE BINARY)) GROUP BY a5.c0, a5.c1 HAVING max(CAST(a2.c1 AS NUMERIC)) > -1 ORDER BY 1, 2, 3 DESC, 4 DESC, 5)) BETWEEN (a4.c0 GLOB 'a*') AND (a1.c1 - a3.c0)) AND 0) GROUP BY a4.c0 ORDER BY 1, 2 DESC, 3 DESC, 4 LIMIT 1)))) FROM t0 AS a0 WHERE ((CAST(c0 AS NUMERIC) BETWEEN (a0.c0 IS NULL) AND (c1 IN (SELECT (coalesce(1.5, -0.0, a0.c1) AND replace(3, a1.c0, a1.c1)) FROM t0 AS a1 WHERE ltrim((a1.c0 <= substr(a1.c1, a1.c0)), -((x'4142' < 'A')))))) IN (a0.c0, c0, c0)) INTERSECT SELECT 'abc', 2, 3 ORDER BY 1, 2, 3;
         SELECT NOT ((a0.c0 IS c0)), (quote(0) IN (SELECT (a9.c1 COLLATE NOCASE) FROM t0 AS a1 WHERE EXISTS (SELECT avg(a0.c0) FROM t0 AS a2 WHERE a2.c0 AND zz.c0))) FROM t0 AS a0;
        ",
    );
}

/// A built-in run on its argument registers saw every register between its
/// arguments and its result register as an argument: trim(X) whose result
/// register lay past a constant took that constant as its character set
/// (`trim(c0)` of 1.5 gave '.' after `c0 - 15`). Found by the
/// coverage-guided fuzzer.
#[test]
fn native_function_argument_count() {
    assert_same(
        "native-argc",
        "CREATE TABLE t0(c0 NUMERIC, c1 BLOB UNIQUE);
         INSERT INTO t0 VALUES ('1.5', 100);
         SELECT (c0 - 15), max(trim(c0), 1), ltrim(c0), rtrim(c0) FROM t0;
         SELECT (c0 * 1), max(trim(c0), CAST(c0 AS NUMERIC)) FROM t0;
         SELECT (c0 + 15), substr(c0, 2), max(trim(c0), 1) FROM t0;
         SELECT DISTINCT round(max('b', c1)), c1 FROM t0 WHERE c1 ORDER BY 1, 2;
        ",
    );
}

/// A string term of CREATE INDEX names a column (sqlite3StringToId): its
/// "no such column" error is placed at the string's token (a dot in it is
/// no qualifier), and comes before a later term's; a term's unknown
/// collating sequence is reported before a later term's error. Found by
/// the coverage-guided fuzzer.
#[test]
fn create_index_string_term_error_offset() {
    assert_same(
        "index-string-term",
        "CREATE TABLE t0(c0, c1);
         CREATE INDEX i1 ON t0(2, 'a');
         CREATE INDEX i2 ON t0(c0, 'a', 0.5);
         CREATE INDEX i3 ON t0((-1 & ''), ',');
         CREATE INDEX i4 ON t0('a' COLLATE nocase);
         CREATE INDEX i5 ON t0('a' DESC);
         CREATE UNIQUE INDEX i6 ON t0('a') WHERE t0.c1;
         CREATE INDEX i7 ON t0('c0', 'zz' COLLATE binary);
         CREATE INDEX i8 ON t0('a', a);
         CREATE INDEX i9 ON t0('a') WHERE a;
         CREATE INDEX i10 ON t0('1.5');
         CREATE INDEX i11 ON t0('b', a1.c0);
         CREATE INDEX i12 ON t0('b' COLLATE nocase, a1.c0);
         CREATE INDEX i13 ON t0(c0 COLLATE zz, a1.c0);
         CREATE INDEX i14 ON t0('c0' COLLATE zz, a1.c0);
        ",
    );
}

/// A CREATE INDEX whose partial-index WHERE raises an error: the first
/// term's walk then stops at a `NOT IN (SELECT …)` / `NOT EXISTS` (a
/// TK_NOT) but goes through `IS [NOT] NULL` to its operand, and the error
/// reported (message and caret) is the WHERE clause's unless that walk
/// raises another. Found by the coverage-guided fuzzer.
#[test]
fn create_index_error_after_partial_where_error() {
    assert_same(
        "index-after-where-error",
        "CREATE TABLE t0(c3);
         CREATE INDEX i1 ON t0(quote((t0.c0 NOT IN (SELECT 1)))) WHERE t0.c0;
         CREATE INDEX i2 ON t0(quote((zz NOT IN (SELECT 1)))) WHERE CASE WHEN zz THEN 1 END;
         CREATE INDEX i3 ON t0((c3 NOT IN (SELECT 1))) WHERE (SELECT 1);
         CREATE INDEX i4 ON t0((c3 IN (SELECT 1))) WHERE (SELECT 1);
         CREATE INDEX i5 ON t0(quote(NOT EXISTS (SELECT 1))) WHERE zz;
         CREATE INDEX i6 ON t0(((SELECT 1) IS NULL)) WHERE (c3 IN (SELECT 1));
         CREATE INDEX i7 ON t0((zz IS NOT NULL)) WHERE zz;
         CREATE INDEX i8 ON t0(((SELECT 1) NOTNULL), zz) WHERE zz;
         CREATE INDEX i9 ON t0(abs(t0.zz), zz) WHERE t0.zz;
         CREATE INDEX i10 ON t0(c3, zz) WHERE zz;
         CREATE INDEX i11 ON t0('zz') WHERE zz;
         CREATE INDEX i12 ON t0('b' COLLATE nocase) WHERE zz;
        ",
    );
}

/// In RETURNING, a reference to the modified table is a register
/// (TK_REGISTER), not a column: an aggregate in a subquery whose arguments
/// read only that table belongs to the subquery (it was a "misuse of
/// aggregate"). Found by the coverage-guided fuzzer.
#[test]
fn returning_subquery_aggregate_of_target_columns() {
    assert_same(
        "returning-agg",
        "CREATE TABLE t1(c0, c2);
         INSERT INTO t1 VALUES (0, -1), (1, 2);
         INSERT INTO t1 VALUES (5, 6) RETURNING (SELECT count(t1.c2) FROM t1 AS a1),
           (SELECT count(t1.c2) + count(*) FROM t1 AS a1), (SELECT sum(t1.c2) FROM t1 AS a1);
         UPDATE t1 SET c0 = c0 + 1 WHERE c0 = 5
           RETURNING (SELECT max(t1.c0) FROM t1 AS a1 WHERE 0), (SELECT group_concat(a1.c0) FROM t1 AS a1);
         DELETE FROM t1 WHERE c0 = 6 RETURNING (SELECT count(t1.c2) FROM t1 AS a1);
         INSERT INTO t1 VALUES (1, 1) RETURNING (SELECT count(a.c0 + t1.c2) FROM t1 a),
           (SELECT (SELECT count(t1.c0) FROM t1 b) FROM t1 a);
         INSERT INTO t1 VALUES (1, 1) RETURNING count(c0);
        ",
    );
}

/// A CASE operand's subqueries are numbered (EXPLAIN QUERY PLAN's
/// `SCALAR SUBQUERY n`) before its branches', in source order. Found by
/// the coverage-guided fuzzer.
#[test]
fn case_operand_subquery_numbering() {
    assert_same(
        "case-operand-order",
        "CREATE TABLE t0(a, b);
         EXPLAIN QUERY PLAN SELECT a FROM t0
           WHERE CASE (EXISTS (SELECT 1)) WHEN 10 THEN 1 ELSE (b IN (SELECT b FROM t0)) END;
         EXPLAIN QUERY PLAN SELECT lag(a) OVER (ORDER BY a) FROM t0
           WHERE CASE (SELECT max(b) FROM t0) WHEN (SELECT min(a) FROM t0) THEN 1 END;
        ",
    );
}

/// "the \".\" operator prohibited in index expressions": the walk of a term
/// goes on after the error, so the term's last qualified column is the one
/// reported. Found by the coverage-guided fuzzer.
#[test]
fn index_expression_dot_operator_caret() {
    assert_same(
        "index-dot-caret",
        "CREATE TABLE t0(c0, c1, c2);
         CREATE INDEX i1 ON t0(CAST((t0.c2 || t0.c1) AS BLOB));
         CREATE INDEX i2 ON t0(t0.c2 + t0.c1);
         CREATE INDEX i3 ON t0(abs(t0.c2) + abs(t0.c1));
         CREATE INDEX i4 ON t0(t0.c1 + 1, t0.c2 + 1);
         CREATE INDEX i5 ON t0(c1, t0.c2 + main.t0.c1);
         CREATE UNIQUE INDEX i6 ON t0(((c2 BETWEEN t0.c1 AND t0.c1) IS NULL));
         CREATE INDEX i7 ON t0(c1 + t0.c2) WHERE t0.c1 + 1;
        ",
    );
}

/// After a function's own error (wrong number of arguments, no such
/// function), the walk of its arguments still resolves a subquery's first
/// result column as far as resolveExprStep goes — a name, or a call's
/// arguments up to one that aborts — and its "no such column" replaces the
/// function's error. Found by the fuzzer.
#[test]
fn subquery_argument_error_after_function_error() {
    assert_same(
        "subquery-arg-after-fn-error",
        "CREATE TABLE t0(c0);
         SELECT row_number((SELECT zz)) OVER () FROM t0;
         SELECT row_number(c0 IN (SELECT zz)) OVER () FROM t0;
         SELECT abs((SELECT zz), 1) FROM t0;
         SELECT nosuch((SELECT zz)) FROM t0;
         SELECT row_number(EXISTS (SELECT zz)) OVER () FROM t0;
         SELECT count((SELECT zz), (SELECT yy)) FROM t0;
         SELECT abs(1, (SELECT zz)) FROM t0;
         SELECT abs((SELECT 1), zz) FROM t0;
         SELECT abs((SELECT t0.zz FROM t0), 1) FROM t0;
         SELECT abs((SELECT zz FROM t0 LIMIT 1), 1) FROM t0;
         SELECT abs((SELECT zz + 1 FROM t0), 1) FROM t0;
         SELECT abs((SELECT zz FROM (SELECT 1)), 1) FROM t0;
         SELECT abs((SELECT upper(substr(c0, zz)) FROM t0), 1) FROM t0;
         SELECT abs((SELECT upper(c0 + zz) FROM t0), 1) FROM t0;
        ",
    );
}

/// Run `script` through `bin` on a copy of database `db`.
fn run_on_copy(bin: &str, db: &std::path::Path, tag: &str, script: &str) -> (String, String) {
    let copy = db.with_extension(tag);
    std::fs::copy(db, &copy).unwrap();
    let mut child = Command::new(bin)
        .arg(&copy)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    let _ = std::fs::remove_file(&copy);
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// A schema whose text does not prepare fails every statement that reads
/// the schema with `malformed database schema (NAME) - …` (sqlite3's
/// `corruptSchema`), the first corrupt row's in rowid order; transaction
/// control, the pragmas without `PragFlg_NeedSchema` and (once a schema
/// load fixed the encoding) a SELECT with no table still run. With
/// defensive mode off, `PRAGMA writable_schema = ON` loads the partial
/// schema (the corrupt objects left out: `PRAGMA integrity_check` finds
/// their pages unused), which stands until `writable_schema = RESET`.
/// graphitesql used to skip the object silently. Found by the
/// coverage-guided corruption campaign.
#[test]
fn malformed_schema_text() {
    if Command::new("sqlite3").arg("--version").output().is_err() {
        eprintln!("sqlite3 CLI not found; skipping");
        return;
    }
    let dir = std::env::temp_dir().join(format!("gsql-malformed-schema-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let corruptions = [
        // A syntax error (one bit flipped in CREATE INDEX).
        "UPDATE sqlite_schema SET sql='CREATE INDEX ti MN t(a)' WHERE name='ti';",
        "UPDATE sqlite_schema SET sql='CREATE TABLE t(a,b' WHERE name='t';",
        "UPDATE sqlite_schema SET sql='CREATE VIEW v AS SELEC * FROM t' WHERE name='v';",
        "UPDATE sqlite_schema SET sql='CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1 END' WHERE name='tr';",
        // Not a CREATE statement; text after the statement.
        "UPDATE sqlite_schema SET sql='hello' WHERE name='u';",
        "UPDATE sqlite_schema SET sql='CREATE TABLE u(x); CREATE TABLE z(y)' WHERE name='u';",
        // Two corrupt rows: the first is reported.
        "UPDATE sqlite_schema SET sql='CREATE TABLE u(x' WHERE name='u';
         UPDATE sqlite_schema SET sql='CREATE VIEW v AS SELEC' WHERE name='v';",
        // Texts that parse but do not prepare.
        "UPDATE sqlite_schema SET sql='CREATE INDEX ti ON nosuch(a)' WHERE name='ti';",
        "UPDATE sqlite_schema SET sql='CREATE TABLE u(x,x)' WHERE name='u';",
        "UPDATE sqlite_schema SET sql='CREATE TRIGGER tr AFTER INSERT ON nosuch BEGIN SELECT 1; END' WHERE name='tr';",
        "UPDATE sqlite_schema SET sql='CREATE TABLE u(x REFERENCES t(a,b))' WHERE name='u';",
    ];
    let script = "SELECT 1;
SELECT 1;
SELECT * FROM t;
INSERT INTO u VALUES(1);
PRAGMA page_size;
BEGIN;
COMMIT;
PRAGMA integrity_check;
CREATE TABLE n(x);
.dbconfig defensive off
PRAGMA writable_schema=ON;
SELECT * FROM t;
SELECT name FROM sqlite_schema;
PRAGMA integrity_check;
SELECT * FROM v;
PRAGMA index_list(t);
PRAGMA writable_schema=OFF;
SELECT count(*) FROM t;
PRAGMA writable_schema=RESET;
SELECT 2;
SELECT count(*) FROM t;
";
    for (i, c) in corruptions.iter().enumerate() {
        let db = dir.join(format!("c{i}.db"));
        let _ = std::fs::remove_file(&db);
        let setup = format!(
            "CREATE TABLE t(a,b); CREATE INDEX ti ON t(a); CREATE VIEW v AS SELECT * FROM t;
CREATE TRIGGER tr AFTER INSERT ON t BEGIN SELECT 1; END; CREATE TABLE u(x);
INSERT INTO t VALUES(1,2);
.dbconfig defensive off
PRAGMA writable_schema=ON;
{c}
"
        );
        let mut child = Command::new("sqlite3")
            .arg(&db)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(setup.as_bytes())
            .unwrap();
        assert!(child.wait().unwrap().success());
        let s = run_on_copy("sqlite3", &db, "s", script);
        let g = run_on_copy(env!("CARGO_BIN_EXE_graphitesql"), &db, "g", script);
        assert_eq!(s, g, "corruption {c}: output differs from sqlite3");
    }
    // ATTACH of a database whose schema is corrupt fails (attachFunc's
    // sqlite3Init) and attaches nothing.
    let main = dir.join("main.db");
    std::fs::write(&main, b"").unwrap();
    let attach = format!(
        "CREATE TABLE m(x);
ATTACH '{}' AS a;
SELECT * FROM m;
SELECT * FROM a.t;
DETACH a;
",
        dir.join("c1.db").display()
    );
    let s = run_on_copy("sqlite3", &main, "s", &attach);
    let g = run_on_copy(env!("CARGO_BIN_EXE_graphitesql"), &main, "g", &attach);
    assert_eq!(
        s, g,
        "ATTACH of a corrupt schema: output differs from sqlite3"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// SQLite's JSON functions work on bytes: TEXT that is not valid UTF-8
/// passes through a JSON string unchanged. graphitesql dropped it (an empty
/// string). (The `json_group_*` aggregates still do.)
#[test]
fn json_text_not_utf8() {
    assert_same(
        "json-invalid-utf8",
        "SELECT hex(json_array(CAST(x'41ff42' AS TEXT))), hex(json_object('a', CAST(x'c3' AS TEXT))), hex(json_quote(CAST(x'ff' AS TEXT)));
         SELECT hex(json(CAST(x'225aff5a22' AS TEXT)));
         SELECT json_valid(CAST(x'225aff5a22' AS TEXT)), json_valid(CAST(x'5bff5d' AS TEXT)), json_valid(CAST(x'7b22ff223a317d' AS TEXT));
         SELECT json_valid(CAST(x'5b22ff225d' AS TEXT), 2), json_valid(CAST(x'ff' AS TEXT), 2);
         SELECT hex(json_extract(CAST(x'7b2261223a225aff5a227d' AS TEXT), '$.a'));
         SELECT hex(CAST(x'7b2261223a225aff5a227d' AS TEXT) -> '$.a'), hex(CAST(x'7b2261223a225aff5a227d' AS TEXT) ->> '$.a');
         SELECT hex(CAST(x'5b22ff225d' AS TEXT) ->> 0), hex(CAST(x'5b22ff225d' AS TEXT) -> 0);
         SELECT hex(key), hex(value), type, hex(atom), hex(fullkey) FROM json_each(CAST(x'7b22ff223a225aff5a227d' AS TEXT));
         SELECT hex(key), hex(value), type, hex(fullkey), hex(path) FROM json_tree(CAST(x'7b22ff223a5b225aff5a225d7d' AS TEXT));
         SELECT hex(value), hex(fullkey), hex(json) FROM json_each(CAST(x'7b22ff223a317d' AS TEXT), CAST(x'242e22ff22' AS TEXT));
         SELECT hex(value), hex(root) FROM json_tree(CAST(x'7b22ff223a5b315d7d' AS TEXT), CAST(x'242e22ff22' AS TEXT));
         SELECT hex(value) FROM jsonb_each(CAST(x'5b22ff225d' AS TEXT));
         SELECT hex(json_extract(CAST(x'7b22ff223a317d' AS TEXT), CAST(x'242e22ff22' AS TEXT)));
         SELECT hex(json_extract(CAST(x'7b22ff223a317d' AS TEXT), CAST(x'242eff' AS TEXT)));
         SELECT hex(json_set('{}', CAST(x'242eff' AS TEXT), CAST(x'ff' AS TEXT)));
         SELECT hex(json_insert('[]', '$[#]', CAST(x'c3' AS TEXT)));
         SELECT hex(jsonb_array(CAST(x'41ff42' AS TEXT))), hex(json(jsonb_array(CAST(x'41ff42' AS TEXT))));
         SELECT hex(jsonb(CAST(x'225aff5a22' AS TEXT)));
         SELECT json_error_position(CAST(x'5bff5d' AS TEXT)), json_error_position(CAST(x'5b22ff22' AS TEXT));
         SELECT json_error_position('[\"é'), json_error_position('[é]'), json_error_position(CAST(x'5b80805d' AS TEXT));
         SELECT hex(json_pretty(CAST(x'7b22ff223a317d' AS TEXT)));
         SELECT json_type(CAST(x'7b22ff223a317d' AS TEXT), CAST(x'242eff' AS TEXT)), json_array_length(CAST(x'5b22ff225d' AS TEXT));
         SELECT hex(json_remove(CAST(x'7b22ff223a317d' AS TEXT), CAST(x'242eff' AS TEXT)));
         SELECT hex(json_patch(CAST(x'7b22ff223a317d' AS TEXT), CAST(x'7b22fe223a327d' AS TEXT)));
         SELECT hex(json_quote(CAST(x'c3a9ff0a' AS TEXT))), hex(json_object(CAST(x'ff' AS TEXT), 1));
         SELECT hex(json_quote(CAST(x'f48fbfbf' AS TEXT))), hex(json_quote(CAST(x'f48fbf' AS TEXT))), hex(json_quote(CAST(x'61f4' AS TEXT)));
         SELECT hex(json('\"\\udbff\\udf00\"')), hex(json_extract('\"\\udbff\\udf00\"', '$'));
         SELECT hex(json(CAST(x'22f48fbcbf22' AS TEXT))), hex(jsonb(CAST(x'22f48fbcbf22' AS TEXT)));
        ",
    );
}

/// SQLite keeps the last error of a statement's code generation: a trigger
/// program's error (transferParseError) is kept only when none came before,
/// and coding goes on, so the UPDATE's own later "misuse of aggregate"
/// replaces it. Coding a trigger program also drops the offset of an
/// error raised before it (getRowTrigger). graphitesql stopped at the
/// first error.
#[test]
fn trigger_program_error_order() {
    assert_same(
        "trigger-error-order",
        "CREATE TABLE t2(c1 BLOB, c2 INTEGER);
         CREATE TRIGGER tr727 AFTER UPDATE ON t2 BEGIN UPDATE t2 SET c0 = NULL WHERE NULL; END;
         UPDATE OR IGNORE t2 SET c2 = NULL WHERE ((SELECT max(t2.c1) FROM t2 AS a1 WHERE NULL) LIKE 'a%');
         UPDATE t2 SET c2 = NULL;
         UPDATE t2 SET c2 = zz;
         CREATE TABLE t1(c2);
         CREATE TABLE t3(c0, c2);
         CREATE TRIGGER tr AFTER UPDATE ON t3 BEGIN SELECT 1; END;
         UPDATE t3 SET c0 = 1 WHERE (SELECT avg(t3.c2) FROM t1);
         CREATE TRIGGER tr2 BEFORE DELETE ON t3 BEGIN SELECT nosuch FROM t1; END;
         DELETE FROM t3 WHERE (SELECT avg(t3.c2) FROM t1);
         DELETE FROM t3;
        ",
    );
}

/// An index naming the same column twice: an `IN (SELECT …)` term on it is
/// used once (the bRedundant check of whereLoopAddBtreeIndex, tag-20250707-01).
#[test]
fn index_repeated_column_in_subquery() {
    assert_same(
        "eqp-duplicate-index-column",
        "CREATE TABLE t0(c0, c1, c2 TEXT UNIQUE);
         CREATE TABLE t1(c0 NUMERIC, c1 INT);
         CREATE INDEX i1_0 ON t1(c0, c0);
         EXPLAIN QUERY PLAN SELECT NULL FROM t1 AS a0 JOIN t0 AS a1 ON NULL JOIN t1 AS a2 ON (a2.c0 IN (SELECT 2.0 FROM t0 AS a3 CROSS JOIN t1 AS a4));
         EXPLAIN SELECT NULL FROM t1 AS a2 WHERE a2.c0 IN (SELECT c0 FROM t0);
         INSERT INTO t1 VALUES (2, 1), (3, 2);
         INSERT INTO t0 VALUES (2, 0, 'x');
         SELECT c1 FROM t1 AS a2 WHERE a2.c0 IN (SELECT c0 FROM t0);
         CREATE INDEX i1_1 ON t1(c0, c1, c0);
         EXPLAIN QUERY PLAN SELECT c1 FROM t1 WHERE c0 IN (SELECT c0 FROM t0) AND c1 = 1;
        ",
    );
}

/// The error offsets of CREATE INDEX expressions: a bare name on the right
/// of IS / IS NOT is resolved first, and the "." operator error of the last
/// prohibited `tbl.col` lands on its qualifier, at the offsets the
/// resolution records (no longer located by the first occurrence of the
/// name in the text).
#[test]
fn index_expression_error_offsets() {
    assert_same(
        "index-expr-carets",
        "CREATE TABLE t2( c1 );
         CREATE INDEX IF NOT EXISTS ixt2_c0 ON t2(CASE c1 WHEN 2.0 THEN 5 WHEN t2.c1 THEN t2.c0 WHEN 10 THEN c0 END IS NOT (c0 COLLATE RTRIM));
         CREATE INDEX i4 ON t2(CASE c1 WHEN 5 THEN 1 WHEN 10 THEN c0 END IS NOT (c0));
         CREATE INDEX i5 ON t2(c1 + c0, c0);
         CREATE TABLE t1(c0 INTEGER PRIMARY KEY, c1 TEXT, c2 BLOB);
         CREATE INDEX IF NOT EXISTS ix699 ON t1((coalesce(t1.c2, c0, t1.c0) = (NOT EXISTS (SELECT a2.c1 FROM t2 AS a1, t0 AS a2 WHERE a1.c1 GROUP BY a2.c1))));
         CREATE TABLE t3(c0 NUMERIC, c1 TEXT, c2  DEFAULT 'b', PRIMARY KEY(c0)) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS ix684 ON t3(((t3.c2 COLLATE NOCASE) <> ('A', 9, '1.5'))) WHERE (('' / c0) OR ('10' - c0));
         CREATE TABLE t9(a, b, PRIMARY KEY(a, t9.b));
         CREATE INDEX ixt2_c0 ON t2((a1.c2 IN (SELECT a0.c1 FROM t0 AS a3 WHERE NULL LIMIT 3 OFFSET 1)));
         CREATE UNIQUE INDEX ix568 ON t2(((t2.c1 IN (SELECT NULL FROM t1 AS a1 WHERE NULL)) IN ( 1.5)));
         CREATE INDEX ix481 ON t2(nullif( (t2.c1 IN (SELECT NULL FROM t0 AS a1))));
         EXPLAIN CREATE INDEX i4 ON t2(CASE c1 WHEN 5 THEN 1 WHEN 10 THEN c0 END IS NOT (c0));
         EXPLAIN CREATE INDEX i6 ON t2(c1 + main.t2.c1);
        ",
    );
}

/// SQLite's parser keeps no node for parentheses: an index term `((c))`,
/// `('c')` or `(('c') COLLATE x)` indexes column `c` (a string term names a
/// column, sqlite3StringToId), in CREATE INDEX as in a PRIMARY KEY / UNIQUE
/// constraint, and ALTER TABLE RENAME COLUMN renames it. graphitesql made
/// an expression index of it (or refused the constraint). Found by the
/// coverage-guided fuzzer.
#[test]
fn parenthesized_index_terms() {
    assert_same(
        "index-paren-terms",
        "CREATE TABLE t(c1, c2);
         CREATE INDEX i1 ON t((c1));
         CREATE INDEX i2 ON t(((c2)) COLLATE nocase);
         CREATE INDEX i3 ON t(('c1'));
         CREATE INDEX i4 ON t((('c2') COLLATE rtrim) DESC);
         PRAGMA index_xinfo(i1);
         PRAGMA index_xinfo(i2);
         PRAGMA index_xinfo(i3);
         PRAGMA index_xinfo(i4);
         CREATE INDEX i5 ON t(('zz' COLLATE rtrim));
         CREATE INDEX i6 ON t(('x y'));
         CREATE TABLE u(c1, c2, UNIQUE((c1)), PRIMARY KEY((c2) COLLATE nocase));
         PRAGMA index_xinfo(sqlite_autoindex_u_1);
         PRAGMA index_xinfo(sqlite_autoindex_u_2);
         CREATE INDEX i7 ON u((c1), (('c2') COLLATE rtrim) DESC);
         ALTER TABLE u RENAME COLUMN c1 TO x1;
         ALTER TABLE u RENAME COLUMN c2 TO x2;
         SELECT sql FROM sqlite_schema WHERE tbl_name = 'u';
         PRAGMA index_xinfo(i7);
         CREATE TABLE v(a, b, PRIMARY KEY((a+1)));
         INSERT INTO u VALUES (1, 'a'), (2, 'b');
         EXPLAIN QUERY PLAN SELECT * FROM u WHERE x1 = 1;
         SELECT * FROM u WHERE x1 = 1;
         PRAGMA integrity_check;
        ",
    );
}

/// soundex() exists only with the `soundex` feature (`SQLITE_SOUNDEX`):
/// stock sqlite3 is built without it.
#[cfg(not(feature = "soundex"))]
#[test]
fn soundex_is_not_built_in() {
    assert_same(
        "soundex",
        "SELECT soundex('Robert');
         SELECT count(*) FROM pragma_function_list WHERE name = 'soundex';
        ",
    );
}

/// exprAnalyze checks an IN term's vector sizes (sqlite3ExprCheckIN) as the
/// WHERE clause is analyzed: a planned IN lookup whose subquery returns
/// the wrong number of columns is "sub-select returns N columns". In a
/// LEFT JOIN's ON clause with a window function in the subquery,
/// graphitesql panicked (index out of bounds in exprINAffinity). Found by
/// the coverage-guided fuzzer.
#[test]
fn where_in_term_vector_size_checked() {
    assert_same(
        "where-in-check",
        "CREATE TABLE t0(c0 TEXT UNIQUE, c1 , c2 INTEGER, PRIMARY KEY(c0)) WITHOUT ROWID;
         SELECT a1.c1, a0.c0, group_concat( ',') FROM t0 AS a0 LEFT JOIN t0 AS a1 ON (a1.c0 IN (SELECT DISTINCT a1.c1, row_number() OVER (ORDER BY a0.c0) FROM t0 AS a0 CROSS JOIN t0 AS a1 ORDER BY 1 DESC)), t0 AS a2;
         CREATE TABLE t1(c0, c1);
         CREATE INDEX i1 ON t1(c0);
         SELECT * FROM t1 WHERE c0 IN (SELECT 1, 2);
         SELECT * FROM t1 WHERE (c0, c1) IN (SELECT 1);
         SELECT * FROM t1 WHERE c0 IN (SELECT 1, 2) AND zz;
         SELECT * FROM t1 a LEFT JOIN t1 b ON b.c0 IN (SELECT 1, 2);
         UPDATE t1 SET c1 = 1 WHERE c0 IN (SELECT 1, 2);
         DELETE FROM t1 WHERE (c0, c1) IN (SELECT 1);
         SELECT * FROM t1 WHERE c0 IN (SELECT 1, 2) OR c1 = 3;
        ",
    );
}

/// A scalar subquery returning more than one column is reported by
/// sqlite3SubselectError as it is coded, and coding goes on: a later error
/// (a row value misused in the result list) replaces it. graphitesql
/// stopped at the first. Found by the coverage-guided fuzzer.
#[test]
fn scalar_subquery_column_count_error_is_replaced() {
    assert_same(
        "subselect-error-order",
        "CREATE TABLE t0(c0 NUMERIC, c1 VARCHARNULL DEFAULT 1);
         CREATE TABLE t1(c0 INTEGER PRIMARY KEY, c1 NUMERIC);
         SELECT ( a0.c0, printf( -1)), min(NOT (SELECT NULL, NULL FROM t0 AS a1 WHERE +NULL ORDER BY 1)) FROM t1 AS a0;
         SELECT (SELECT 1, 2) FROM t1;
         SELECT (SELECT 1, 2), zz FROM t1;
         SELECT (SELECT 1, 2), (1, 2) FROM t1;
         SELECT * FROM t1 WHERE (SELECT 1, 2) AND (1, 2);
        ",
    );
}

/// likeFunc checks the escape before looking at the pattern and the text: a
/// NULL escape yields NULL, and an escape that is not one character is an
/// error even when the pattern or the text is NULL. Found by the
/// coverage-guided fuzzer.
#[test]
fn like_escape_checked_before_null_operands() {
    assert_same(
        "like-escape-null",
        "CREATE TABLE t2(c0 REAL, c1 UNIQUE, c2 NUMERIC DEFAULT -2);
         INSERT INTO t2 VALUES (NULL, 15, 'x y');
         SELECT DISTINCT octet_length(NULL), a1.c2 FROM t2 AS a0 CROSS JOIN t2 AS a1 WHERE (ifnull(like(-3, a1.c0, a0.c2), a1.c1) IN (a1.c2));
         SELECT like(-3, NULL, 'x y');
         SELECT like(NULL, 5, 'xy');
         SELECT quote(like(NULL, 5, NULL)), quote(like('a', 'a', NULL));
         SELECT 'a' LIKE NULL ESCAPE 'xy';
         SELECT quote('a' LIKE 'a' ESCAPE NULL);
         SELECT like('a', 'a', '');
        ",
    );
}

/// The `OP_OpenDup` groups of a window function in a trigger program are
/// per frame: left over after the trigger returned, they made the caller's
/// (and the next invocation's) cursors of the same numbers hand their
/// ephemeral tables around ("database disk image is malformed").
#[test]
fn trigger_window_open_dup_groups_per_frame() {
    assert_same(
        "trigger-window-opendup",
        "CREATE TABLE t0(c0, c1);
         CREATE TABLE t1(c0 UNIQUE, c1);
         INSERT INTO t1 VALUES (10, 14), (11, 15);
         CREATE TRIGGER tr AFTER INSERT ON t0 BEGIN
           UPDATE t0 SET c1 = c0 WHERE EXISTS (SELECT lag(c0) OVER () FROM t0 AS a1);
         END;
         INSERT INTO t0 SELECT NULL, 5 FROM (SELECT a0.c0 FROM t1 AS a0 ORDER BY 1);
         SELECT * FROM t0;
         CREATE TABLE t2(a, b);
         CREATE TRIGGER tr2 AFTER INSERT ON t2 BEGIN
           UPDATE t2 SET b = (SELECT sum(a) OVER (ORDER BY a ROWS 1 PRECEDING) FROM t2 LIMIT 1);
         END;
         INSERT INTO t2 SELECT x, 0 FROM (SELECT c0 AS x FROM t1 ORDER BY 1 DESC);
         INSERT INTO t2 SELECT x, 0 FROM (SELECT c0 AS x FROM t1 ORDER BY 1);
         SELECT * FROM t2;
        ",
    );
}

/// json_group_array / json_group_object (and their jsonb_ and window
/// forms) copy the bytes of TEXT that is not valid UTF-8, keys included,
/// as the scalar JSON functions do.
#[test]
fn json_group_aggregates_keep_non_utf8_bytes() {
    assert_same(
        "json-group-non-utf8",
        "CREATE TABLE t(k, v);
         INSERT INTO t VALUES (CAST(x'61ff62' AS TEXT), CAST(x'63fe' AS TEXT)),
           ('k2', CAST(x'80' AS TEXT)), (CAST(x'c3' AS TEXT), json_array(CAST(x'ff' AS TEXT)));
         SELECT hex(json_group_array(v)), hex(json_group_object(k, v)),
                hex(jsonb_group_array(v)), hex(jsonb_group_object(k, v)) FROM t;
         SELECT hex(json_group_array(v) OVER (ORDER BY rowid ROWS 1 PRECEDING)),
                hex(json_group_object(k, v) OVER (ORDER BY rowid ROWS 1 PRECEDING)) FROM t;
         SELECT hex(json_group_array(k)), json_valid(json_group_array(k)),
                length(json_group_object(k, k)) FROM t;
         SELECT hex(json_group_array(json(CAST(x'225aff22' AS TEXT)))) FROM t;
        ",
    );
}

/// The shell's result formatter (QRF) renders into an `sqlite3_str` bounded
/// by the connection's length limit: a value whose rendering (the `^@`
/// escapes of a zeroblob, its hex or JSON form) reaches it fails the
/// statement with "string or blob too big", the output before the failure
/// kept. Found by the fuzzer as a ~600 MB zeroblob under DISTINCT against
/// the default 1e9 limit; reproduced here with a small `.limit length`.
/// (Only overflows by a large append: whether a small one fails right at
/// the limit depends on `sqlite3_msize` of the string's buffer.)
#[test]
fn shell_output_string_too_big() {
    assert_same(
        "qrf-too-big",
        ".limit length 1000
         SELECT 1, zeroblob(600);
         SELECT 2;
         SELECT DISTINCT NULL, NULL, zeroblob(600);
         SELECT 3, zeroblob(500), zeroblob(499);
         SELECT 3, zeroblob(499), zeroblob(499);
         SELECT 4 UNION ALL SELECT zeroblob(700) UNION ALL SELECT 5;
         SELECT 4, CAST(zeroblob(600) AS TEXT);
         SELECT printf('%.998c', 'a');
         .mode quote
         SELECT 6, zeroblob(400), 7;
         SELECT 6, zeroblob(600), 7;
         .mode json
         SELECT 7 a UNION ALL SELECT zeroblob(170);
         SELECT 8 a UNION ALL SELECT zeroblob(160);
         .mode tcl
         SELECT zeroblob(260);
         .mode csv
         SELECT zeroblob(600), 1;
         .mode line
         SELECT 1 a, 2 b UNION ALL SELECT zeroblob(600), 3 UNION ALL SELECT 4, 5;
         .mode box
         SELECT zeroblob(600) a, 1 b;
         .mode html
         SELECT zeroblob(600) a, 1 b;
         .mode insert
         SELECT zeroblob(600) a, 1 b;
         .mode list
         SELECT 9;
        ",
    );
}

/// The `OP_OpenDup` groups of window functions were kept VM-wide by cursor
/// number, so a trigger program's window cursors leaked into its caller's
/// cursors of the same number: the caller's ephemeral table was then read
/// as another cursor's ("database disk image is malformed"). Sub-program
/// frames now save and restore them (and the aggregate contexts) like
/// sqlite3's `VdbeFrame`. Found by the coverage-guided fuzzer.
#[test]
fn trigger_window_cursors_stay_in_their_frame() {
    assert_same(
        "trigger-window-frame",
        "CREATE TABLE t0(c0, c1);
         CREATE TABLE t1(c0);
         CREATE TABLE t2(x);
         INSERT INTO t1 VALUES (10), (11);
         CREATE TRIGGER tr AFTER INSERT ON t0 BEGIN
           UPDATE t0 SET c1 = c0 WHERE EXISTS (SELECT lag(c0) OVER (ORDER BY a1.c0) FROM t0 AS a1);
           INSERT INTO t2 SELECT x FROM (SELECT lag(c0) OVER (ORDER BY a1.c0) x FROM t0 AS a1);
         END;
         INSERT INTO t0 VALUES (5, 6);
         INSERT INTO t0 SELECT NULL, 1 FROM (SELECT c0 FROM t1 ORDER BY 1);
         INSERT INTO t0 SELECT c0, sum(c0) OVER (ORDER BY c0 ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) FROM t1;
         SELECT * FROM t0;
         SELECT * FROM t2;
         PRAGMA integrity_check;
        ",
    );
}

/// sqlite3ExprCompare compares a float, a blob and an integer outside the
/// int32 range by their token text: `ORDER BY 0x7fffffffffffffff` on a
/// compound does not name a `9223372036854775807` result column, nor
/// `1.50` a `1.5` one, nor `X'01'` an `x'01'` one. graphitesql compared
/// their values (and its statement cache, keyed by the parse tree, reused
/// one's program for the other). Found by the coverage-guided fuzzer.
#[test]
fn literals_compare_by_token_text() {
    assert_same(
        "literal-token-text",
        "CREATE TABLE t1(c0 INT, c1 INT);
         SELECT c1, c0, sum(NULL) FROM t1 UNION ALL SELECT -2.5, 9223372036854775807, 9 ORDER BY 0x7fffffffffffffff, 2, 3;
         SELECT 0x100000000, 4294967296 UNION SELECT 1, 2 ORDER BY 4294967296;
         SELECT 0x100000000, 4294967296 UNION SELECT 1, 2 ORDER BY 0x100000000;
         SELECT 0x100000000, 4294967296 UNION SELECT 1, 2 ORDER BY 0X100000000;
         SELECT 04294967296 UNION SELECT 1 ORDER BY 04294967296;
         SELECT 04294967296 UNION SELECT 1 ORDER BY 4294967296;
         SELECT 1 UNION SELECT 2 ORDER BY 0x00000001;
         SELECT 1.5 UNION SELECT 2 ORDER BY 1.50;
         SELECT 1.5 UNION SELECT 2 ORDER BY 1.5;
         SELECT 1.5 UNION SELECT 2 ORDER BY 15e-1;
         SELECT x'01' UNION SELECT 2 ORDER BY X'01';
         SELECT x'01' UNION SELECT 2 ORDER BY x'01';
         CREATE TABLE t(x, y);
         CREATE INDEX i1 ON t(x + 9223372036854775807);
         EXPLAIN QUERY PLAN SELECT * FROM t WHERE x + 0x7fffffffffffffff = 1;
         EXPLAIN QUERY PLAN SELECT * FROM t WHERE x + 9223372036854775807 = 1;
        ",
    );
}

/// sqlite3SubselectError reports only when no error is recorded yet, and
/// sqlite3CodeSubselect / sqlite3Select code nothing once one is: the
/// "misuse of aggregate" of a subquery coded first (an aggregate of an outer
/// query inside its WHERE) is not replaced by a later "sub-select returns N
/// columns". graphitesql reported the last one. Found by the
/// coverage-guided fuzzer.
#[test]
fn subselect_error_does_not_replace_an_earlier_one() {
    assert_same(
        "subselect-error-first",
        "CREATE TABLE t(a);
         SELECT (SELECT 1,2) + 1 FROM t WHERE (SELECT count(t.a) FROM t AS b);
         SELECT (SELECT 1,2) + a FROM t WHERE (SELECT count(t.a) FROM t AS b);
         SELECT 1 FROM t WHERE (SELECT 1,2) + 1 AND (SELECT count(t.a) FROM t AS b);
         SELECT 1 FROM t WHERE (SELECT count(t.a) FROM t AS b) AND (SELECT 1,2) + 1;
         SELECT (SELECT 1,2) + a FROM t WHERE (SELECT count(t.a) FROM t AS b) + (SELECT 1,2,3);
         SELECT (SELECT 1,2) + a FROM t WHERE (SELECT 1,2,3) + (SELECT count(t.a) FROM t AS b);
         SELECT (SELECT 1,2) + a FROM t WHERE (SELECT 1,2,3);
         SELECT 1 FROM t WHERE a IN (SELECT (SELECT 1,2)+1 FROM t AS b WHERE (SELECT count(b.a) FROM t AS c));
         SELECT 1 FROM t WHERE (SELECT avg(t.a) FROM t AS b) AND ((1, 2) IN (SELECT 3));
         SELECT 1 FROM t WHERE ((1, 2) IN (SELECT 3)) AND (SELECT avg(t.a) FROM t AS b);
        ",
    );
}

/// Name resolution once an error is recorded (`resolveExprStep` aborts the
/// walk at the first node that reaches its end): a call still walks its
/// arguments, `x IS NULL` its operand, and a subquery (an `IN`'s too) is
/// still resolved; a literal folded by `x IS NOT NULL` stops the arguments;
/// `LIKE` is a call. Found by the coverage-guided fuzzer.
#[test]
fn resolution_after_a_recorded_error() {
    assert_same(
        "resolve-after-error",
        "CREATE TABLE t0(c1, c2);
         CREATE TABLE t1(c1);
         SELECT 1 FROM t0 AS a0 LEFT JOIN t1 AS a1 ON (instr(NULL), (SELECT (zz IS NULL) FROM t0 AS a4));
         SELECT coalesce(EXISTS (SELECT quote((a6.c1 IN (SELECT count(a4.c0) FROM t0 AS a13)))));
         CREATE INDEX i1 ON t0(replace(1, zz, 3)) WHERE yy;
         CREATE INDEX i2 ON t0(replace(('1.5' IS NOT NULL), zz, 3)) WHERE yy;
         CREATE INDEX i3 ON t0(replace((c2 IS NOT NULL), zz, 3)) WHERE yy;
         CREATE INDEX i4 ON t0(substr((c9 LIKE '%'), (SELECT 1))) WHERE (NOT EXISTS (SELECT NULL));
         CREATE INDEX i5 ON t0(substr(c9, (SELECT 1))) WHERE (EXISTS (SELECT NULL));
         CREATE INDEX i6 ON t0(substr(c2, (SELECT 1))) WHERE (EXISTS (SELECT NULL));
        ",
    );
}

/// "row value misused" in an index expression, a partial-index WHERE, a
/// CHECK constraint or a generated column has the position of the
/// comparison's left operand, a literal included. Found by the
/// coverage-guided fuzzer.
#[test]
fn row_value_misused_position_in_schema_expressions() {
    assert_same(
        "row-value-ddl-offset",
        "CREATE TABLE t0(c2);
         CREATE INDEX i1 ON t0((2.0 == ( -1, 7)));
         CREATE INDEX i2 ON t0((c2 == ( -1, 7)));
         CREATE INDEX i3 ON t0(c2) WHERE 2.0 == ( -1, 7);
         CREATE INDEX i4 ON t0((-9223372036854775808 <> ( 'x y', NULL)));
         CREATE INDEX i5 ON t0(('a' <> ( 'x y', NULL)));
         CREATE TABLE t1(a CHECK (1 = (2,3)));
         CREATE TABLE t2(a CHECK (-1 = (2,3)));
         CREATE TABLE t3(a CHECK (a BETWEEN (1,2) AND 3));
         CREATE TABLE t4(a, b AS ((a, 1) < 3));
         CREATE TABLE t5(a CHECK (1.5 = (2,3)));
        ",
    );
}

/// A JSON path that is not well formed is reported as SQLite's `%Q` of its
/// bytes: quotes doubled, cut at a NUL, and non-UTF-8 bytes as themselves
/// (not the JSON model's internal escapes). Found by the coverage-guided
/// fuzzer.
#[test]
fn bad_json_path_message_bytes() {
    assert_same(
        "bad-json-path-bytes",
        "SELECT json_extract(1, x'ff');
         SELECT json_extract(1, x'41ff42');
         SELECT json_extract(1, quote(x''));
         SELECT json_extract(1, 'a''b');
         SELECT json_extract(1, x'00');
         SELECT json_extract(1, 'a' || x'00' || 'b');
         SELECT json_set('[1]', x'ff', 2);
         SELECT json_array_insert('[1]', 'q''', 2);
         SELECT '{}' -> '$a''b';
        ",
    );
}

/// JSON text is read as a C string: a NUL after a complete value ends the
/// document; a JSONB blob's `json_error_position` is its validity check.
/// Found by the coverage-guided fuzzer.
#[test]
fn json_text_ends_at_nul() {
    assert_same(
        "json-nul",
        "SELECT json_valid('7' || x'00'), json('7' || x'00'), json_valid('[1] ' || x'00' || 'zz');
         SELECT json_error_position('[1]' || x'00' || 'x'), json('[1]' || x'00' || 'x');
         SELECT json_extract('{\"a\":1}' || x'00', '$.a'), '{\"a\":1}' || x'00' ->> '$.a';
         SELECT json_extract('7' || x'00', 15);
         SELECT json_error_position(x'00'), json_error_position(x'13'), json_error_position(x'2331'),
                json_error_position(x'233031'), json_error_position(x'3b2d31'),
                json_error_position(jsonb('{\"a\":[1,2.5,\"x\\ny\"]}')),
                json_error_position(x'8b0101'), json_error_position(x'4c17610101'),
                json_error_position(x'59415c71'), json_error_position(x'5b315c');
        ",
    );
}

/// With an error already recorded (a call's arguments, whose walk goes on),
/// a subquery nested in what a later subquery still resolves stops at the
/// error too: the first error stands. Found by the coverage-guided fuzzer.
#[test]
fn nested_subquery_after_a_recorded_error() {
    assert_same(
        "nested-subquery-after-error",
        "CREATE TABLE t0(c1);
         CREATE TABLE t1(c0, c1);
         SELECT (SELECT 1 FROM t1 AS a2 WHERE CASE 0 WHEN NULL THEN substr(a1.c2) ELSE (EXISTS (SELECT (a3.c0 IN (SELECT 1 FROM t0 AS a4 WHERE a3.c2)))) END) FROM t0 AS a1;
         SELECT substr(a1.c2) OR (SELECT (SELECT a3.c2)) FROM t0 AS a1;
         SELECT substr(a1.c2) OR (SELECT (SELECT 1 FROM t0 WHERE a3.c2)) FROM t0 AS a1;
         SELECT substr(a1.c2) OR (SELECT 1 IN (SELECT a3.c2)) FROM t0 AS a1;
         SELECT substr(a1.c2) OR (SELECT 1 IN (SELECT a3.c2 LIMIT 1)) FROM t0 AS a1;
         SELECT substr(a1.c2) OR (SELECT (SELECT a1.c2)) FROM t0 AS a1;
         SELECT glob(a0.c3) * (SELECT a0.c3);
         SELECT glob(a0.c3) * (SELECT 1 FROM t1 WHERE a0.c3);
         SELECT glob(a0.c3, 1) * (SELECT a0.c3);
         SELECT hex(a2.c3) + (SELECT count(c2) OVER ()) FROM t0;
         SELECT hex(a2.c3) + (SELECT count(c1) OVER w) FROM t0;
         SELECT hex(a2.c3) + (SELECT row_number() OVER (ORDER BY zz)) FROM t0;
         SELECT hex(a2.c3) NOT BETWEEN (1 IN (SELECT (EXISTS (SELECT count(c2) OVER (ORDER BY a5.c0))))) AND NULL FROM t0;
        ",
    );
}

/// A subquery in a CASE WHEN term or a BETWEEN bound is coded in the term
/// itself: coded again (a RIGHT JOIN's unmatched-row loop), it is reused.
/// Found by the coverage-guided fuzzer.
#[test]
fn subquery_in_case_or_between_reused() {
    assert_same(
        "case-between-subquery-reuse",
        "CREATE TABLE t0(c0, c1, c2);
         EXPLAIN QUERY PLAN SELECT 1 FROM t0 AS a3 RIGHT JOIN t0 AS a4 ON a4.c2 WHERE CASE WHEN (EXISTS (SELECT 5)) THEN 1 END;
         EXPLAIN QUERY PLAN SELECT 1 FROM t0 AS a3 RIGHT JOIN t0 AS a4 ON a4.c2 WHERE CASE a4.c1 WHEN (SELECT 5) THEN 1 END;
         EXPLAIN QUERY PLAN SELECT 1 FROM t0 AS a3 RIGHT JOIN t0 AS a4 ON a4.c2 WHERE a4.c0 BETWEEN (SELECT 1) AND (SELECT 9);
         INSERT INTO t0 VALUES (1, 5, 1), (2, 6, NULL);
         SELECT a4.c0 FROM t0 AS a3 RIGHT JOIN t0 AS a4 ON a4.c2 WHERE CASE a4.c1 WHEN (SELECT 5) THEN 1 END ORDER BY 1;
         SELECT a4.c0 FROM t0 AS a3 RIGHT JOIN t0 AS a4 ON a4.c2 WHERE a4.c1 BETWEEN (SELECT 1) AND (SELECT 9) ORDER BY 1;
        ",
    );
}

/// An upsert's DO UPDATE is not coded once a BEFORE trigger's program
/// failed (`sqlite3Update` stops at `pParse->nErr`), and its own error lets
/// the INSERT go on coding its AFTER triggers (whose coding drops the
/// error position). Found by the coverage-guided fuzzer.
#[test]
fn upsert_after_trigger_errors() {
    assert_same(
        "upsert-trigger-errors",
        "CREATE TABLE t1(c0 INTEGER PRIMARY KEY, c1);
         CREATE TRIGGER tr BEFORE INSERT ON t1 BEGIN UPDATE t1 SET c2 = 1; END;
         INSERT INTO t1 VALUES (1, 2) ON CONFLICT(c0) DO NOTHING;
         INSERT INTO t1 VALUES (1, 2) ON CONFLICT DO UPDATE SET c1 = zz;
         INSERT INTO t1 VALUES (1, 2) ON CONFLICT(c0) DO UPDATE SET c1 = 1 WHERE zz;
         DROP TRIGGER tr;
         CREATE TRIGGER tr2 AFTER INSERT ON t1 BEGIN UPDATE t1 SET c1 = c9 WHERE c8; END;
         INSERT INTO t1 VALUES (11, x'00') ON CONFLICT(c0) DO UPDATE SET c1 = zz;
        ",
    );
}

/// unhex() and strftime() read their text argument as bytes up to a NUL;
/// a bad UTF-8 byte is no hex digit, and strftime copies it.
#[test]
fn unhex_strftime_text_bytes() {
    assert_same(
        "unhex-strftime-bytes",
        "SELECT hex(unhex('41' || char(0) || 'zz')), hex(unhex(char(0))), hex(unhex('4' || char(0) || '1'));
         SELECT typeof(unhex(CAST(x'ff' AS TEXT))), typeof(unhex(CAST(x'41ff' AS TEXT))),
                typeof(unhex(CAST(x'ff' AS TEXT), CAST(x'ff' AS TEXT)));
         CREATE TABLE t(a);
         INSERT INTO t VALUES (char(NULL));
         SELECT count(*) FROM t WHERE (1 + unhex(a)) IS NULL;
         SELECT strftime(CAST(x'ff' AS TEXT)), strftime(CAST(x'41ff25592542' AS TEXT), '2024-01-02');
        ",
    );
}

/// A BLOB is JSON only when its header spans it (`jsonFuncArgMightBeBinary`,
/// `jsonArgIsJsonb`): a NULL/true/false header with a payload is not; a
/// later non-TEXT json_object() label replaces a value's error.
#[test]
fn json_blob_header_checks() {
    assert_same(
        "json-blob-header",
        "SELECT json_object('a', x'4294967296');
         SELECT json_array(x'12ff');
         SELECT json_quote(x'02'), json_set('[]', '$[0]', x'00');
         SELECT json_quote(x'1201');
         SELECT json_set('[]', '$[0]', x'1000');
         SELECT json_object('a', x'ff', 7, NULL);
         SELECT json_object('a', x'ff', 'b', NULL);
         SELECT x'4294967296' ->> '$[0]';
        ",
    );
}

/// Subqueries coded twice (a RIGHT JOIN's unmatched-row pass, an index
/// with a repeated column): the operand of an index equality and an
/// iif() argument are the term's own (reused), a BETWEEN's left operand is
/// a copy (coded afresh). Found by the coverage-guided fuzzer.
#[test]
fn subquery_reuse_of_terms_coded_twice() {
    assert_same(
        "subquery-reuse-2",
        "CREATE TABLE t0(c0, c1 INTEGER);
         CREATE INDEX i0_1 ON t0(c1, c1);
         EXPLAIN QUERY PLAN SELECT 1 FROM t0 AS a1 WHERE ((SELECT 5) = a1.c1);
         CREATE TABLE t1(c0 INTEGER PRIMARY KEY, c1);
         EXPLAIN QUERY PLAN SELECT 1 FROM t1 AS a0 RIGHT JOIN t1 AS a1 ON NULL WHERE (EXISTS (SELECT 1 FROM t1 AS a2 WHERE a1.c0)) BETWEEN 0 AND 1;
         EXPLAIN QUERY PLAN SELECT 1 FROM t1 AS a0 RIGHT JOIN t1 AS a1 ON NULL WHERE iif((1 IN (SELECT c1 FROM t1)), 1);
        ",
    );
}

/// An error recorded while coding a RIGHT JOIN's sub-WHERE skips that
/// sub-WHERE only (`if( pSubWInfo )`): coding goes on and a later
/// "misuse of aggregate" replaces the message; an IN whose sizes differ
/// after an error leaves the error's position alone; RETURNING resolves a
/// subquery under a COLLATE afresh. Found by the coverage-guided fuzzer.
#[test]
fn errors_while_coding_go_on() {
    assert_same(
        "coding-errors-go-on",
        "CREATE TABLE t0(c0, c1, c2, c3);
         CREATE TABLE t1(c0, c1, c2);
         SELECT 1 FROM t1 a0 JOIN t0 a2 ON (SELECT NULL FROM t0 FULL JOIN t1 a4 WHERE max((SELECT NULL)) GROUP BY a4.c1 HAVING count(a2.c1));
         SELECT 1 FROM t1 a0 JOIN t0 a2 ON (SELECT NULL FROM t0 JOIN t1 a4 WHERE max((SELECT NULL)) GROUP BY a4.c1 HAVING count(a2.c1));
         SELECT (SELECT 1 FROM t1 a1 JOIN t0 ON (SELECT count() HAVING count(c3))), ((7, 1) IN (SELECT 5));
         INSERT INTO t1 VALUES (1, 0, 0) RETURNING (SELECT count(c1)) COLLATE BINARY;
         INSERT INTO t1 VALUES (1, 0, 0) RETURNING (SELECT count(c1) WHERE ifnull(NULL, 'a')) COLLATE BINARY;
         CREATE INDEX i1 ON t1(c1) WHERE (abs(1) BETWEEN NULL AND (1, 2));
         CREATE INDEX i3 ON t1(c1) WHERE (abs(1) = (1, 2));
         CREATE INDEX i9 ON t1(abs(c1, 2));
        ",
    );
}

/// `->` / `->>` abbreviated paths as jsonExtractFunc builds them: an
/// alphanumeric label (the empty text too, a bad path) is `$.LABEL`,
/// `[...]` is `$[...]` (not found outside an array), a NULL path is NULL.
/// Found by the coverage-guided fuzzer.
#[test]
fn json_arrow_abbreviated_paths() {
    assert_same(
        "json-arrow-paths",
        "SELECT '[1,2]' -> '[1]', '[1,2]' ->> '[#-1]', '{\"[x]\":5}' -> '[x]';
         SELECT '{\"a\":{\"b\":2}}' -> 'a', '{\"a.b\":3}' ->> 'a.b', '{\"1\":4}' ->> '1',
                '[9,8]' ->> 1, '[9,8]' ->> -1, '{\"1.5\":7}' ->> 1.5, '{\"A\":6}' ->> x'41';
         SELECT '[1]' -> NULL, '{}' ->> '$[x]';
         SELECT '[1]' ->> '[x]';
         SELECT '{\"\":1}' ->> '';
         SELECT ~1 ->> '';
         SELECT '[1]' -> '[]';
        ",
    );
}

/// json_valid() of a BLOB: jsonArgIsJsonb decides (flags 0x04 / 0x08),
/// else the bytes are JSON text. Found by the coverage-guided fuzzer.
#[test]
fn json_valid_blob_flags() {
    assert_same(
        "json-valid-blob",
        "SELECT json_valid(x'31322E30'), json_valid(x'31322E30', 4), json_valid(x'31322E30', 8),
                json_valid(jsonb('[1]')), json_valid(jsonb('[1]'), 4), json_valid(jsonb('[1]'), 8),
                json_valid(x'8b0101', 4), json_valid(x'8b0101', 8), json_valid(x'8b0101', 1),
                json_valid(x'13', 12), json_valid(x'1331', 12),
                json_valid(CAST(mod(12, 13) AS BLOB));
        ",
    );
}

/// A table-valued function's arguments use columns of the tables before
/// it: they count for a covering index (whereIsCoveringIndex) and for the
/// columns a flattened subquery's table uses (recomputeColumnsUsed); a
/// multi-row VALUES left of a RIGHT JOIN has its co-routine registers
/// NULLed for the unmatched rows. Found by the coverage-guided fuzzer.
#[test]
fn table_valued_function_args_and_values_right_join() {
    assert_same(
        "tvf-args-colused",
        "CREATE TABLE t0(c0, c1, c2, c3);
         INSERT INTO t0 VALUES (1, 2, 3, 4), (7, 8, 9, 10);
         CREATE INDEX i ON t0(NULL);
         SELECT j.key, j.atom FROM t0, json_each(json_array(c3)) AS j ORDER BY 1, 2;
         CREATE INDEX i2 ON t0(c0 + 1);
         EXPLAIN QUERY PLAN SELECT j.key FROM t0, json_each(c3) AS j;
         CREATE INDEX i0 ON t0(c0);
         SELECT * FROM (SELECT j.key, j.atom FROM t0, json_each(json_array(t0.c1)) AS j ORDER BY 1, 2);
         SELECT * FROM (SELECT j.key FROM t0, json_each(t0.c1) AS j WHERE c0 ORDER BY 1);
         SELECT v.column1, t0.c0 FROM (VALUES (1), (2.5)) AS v FULL JOIN t0 ON v.column1 = t0.c0 ORDER BY 1, 2;
         SELECT v.column1 FROM (VALUES (1), (2.5)) AS v RIGHT JOIN t0 ON v.column1 = t0.c0 ORDER BY 1;
        ",
    );
}

/// An error of an UPDATE … FROM's query (its SET and WHERE are resolved
/// there) lets the UPDATE go on coding its triggers, whose coding drops the
/// error position. Found by the coverage-guided fuzzer.
#[test]
fn update_from_error_then_triggers() {
    assert_same(
        "update-from-trigger",
        "CREATE TABLE t0(c1);
         CREATE TABLE t1(c0 PRIMARY KEY, c3);
         UPDATE t1 SET c3 = zz FROM t0 AS u;
         CREATE TRIGGER tr AFTER UPDATE ON t1 BEGIN UPDATE t1 SET c1 = NULL WHERE NULL; END;
         UPDATE t1 SET c3 = zz FROM t0 AS u;
         UPDATE t1 SET c3 = (((c0 & -1) IS NULL)) FROM t0 AS u WHERE yy;
         UPDATE t1 SET c3 = 1 FROM t1;
        ",
    );
}

/// A RETURNING clause's error is recorded and the statement goes on coding
/// its row triggers (whose coding drops the error position). Found by the
/// coverage-guided fuzzer.
#[test]
fn returning_error_then_triggers() {
    assert_same(
        "returning-trigger",
        "CREATE TABLE t0(c0, c1, c2, c3);
         INSERT INTO t0 VALUES (1, 2, 3, 4) RETURNING zz;
         CREATE TRIGGER tr AFTER INSERT ON t0 BEGIN UPDATE t0 SET c0 = c1 WHERE '1.5'; END;
         INSERT INTO t0 VALUES ('abc', x'', -0.0, x'00') RETURNING ((c2 BETWEEN 2.0 AND a2.c2) % c1);
         INSERT INTO t0 VALUES (x'4142', 11, -2, -3) RETURNING (NULL NOT IN (NULL OR likelyNULL));
         DELETE FROM t0 RETURNING yy;
         INSERT INTO t0 VALUES (1, 2, 3, 4) RETURNING abs(EXISTS (SELECT t9.c0), 1);
         INSERT INTO t0 VALUES (100, -0.0, 1, 1) RETURNING iif(EXISTS (SELECT t9.c0));
         INSERT INTO t0 VALUES (1, 2, 3, 4) RETURNING zz, (SELECT c1 FROM nosuch);
        ",
    );
}

/// `sqlite3ExprAnd` folds `X AND 0` to `0` after X is parsed: X's
/// subqueries already took their select ids and its parameters their
/// numbers, so later subqueries (EXPLAIN QUERY PLAN, bytecode comments)
/// and parameters are numbered past them — also through a further fold
/// (`(X AND 0) IS NULL`), nested subqueries, compounds, CTEs, views,
/// triggers and DML.
#[test]
fn false_and_fold_keeps_select_ids() {
    assert_same(
        "false-and-selid",
        "CREATE TABLE t0(a, b);
         CREATE TABLE t1(x, y);
         CREATE VIEW v0 AS SELECT a, b FROM t0 WHERE (a IN (SELECT x FROM t1)) AND 0 OR b IN (SELECT y FROM t1);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE (a IN (SELECT b FROM t0)) AND 0 OR b = (SELECT max(a) FROM t0);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE 0 AND (a IN (SELECT b FROM t0)) OR b = (SELECT max(a) FROM t0);
         EXPLAIN QUERY PLAN SELECT (SELECT 1 FROM t0 WHERE (SELECT 2) AND 0), (SELECT max(a) FROM t0) FROM t0;
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE ((SELECT 1) AND 0) AND 0 OR b = (SELECT max(a) FROM t0);
         EXPLAIN QUERY PLAN SELECT * FROM v0 WHERE a = (SELECT max(x) FROM t1);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE ((SELECT 1 UNION SELECT 2) AND 0) OR b = (SELECT max(a) FROM t0);
         EXPLAIN QUERY PLAN WITH c AS (SELECT x FROM t1 WHERE (EXISTS (SELECT 1 FROM t0)) AND 0 OR x>(SELECT 3)) SELECT * FROM c, t0 WHERE a IN (SELECT y FROM t1);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE (0 AND (SELECT (SELECT 1) FROM t1 WHERE (SELECT 2) AND 0)) OR a IN (SELECT y FROM t1) OR b = (SELECT max(x) FROM t1);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE b = (SELECT max(x) FROM t1 WHERE ((SELECT 9) AND 0) OR y=(SELECT min(a) FROM t0)) UNION SELECT * FROM t1 WHERE x IN (SELECT a FROM t0);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE (a IN (SELECT * FROM (VALUES(1),(2)))) AND 0 OR b = (SELECT max(a) FROM t0);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE (a IN (VALUES(1),(2),(3))) AND 0 OR b = (SELECT max(a) FROM t0);
         EXPLAIN QUERY PLAN UPDATE t0 SET a = (SELECT 1) AND 0, b = (SELECT max(x) FROM t1);
         EXPLAIN QUERY PLAN DELETE FROM t0 WHERE ((SELECT 1) AND 0) OR b IN (SELECT x FROM t1);
         EXPLAIN QUERY PLAN INSERT INTO t0 SELECT (SELECT 1) AND 0, (SELECT max(x) FROM t1);
         EXPLAIN QUERY PLAN SELECT a, (SELECT x FROM t1 WHERE ((SELECT 1) AND 0)) FROM t0 ORDER BY (SELECT max(y) FROM t1);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE (b IN (SELECT x FROM t1) AND 0 AND (SELECT 1)) OR a IN (SELECT x FROM t1);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE (b = (SELECT 1) AND 0) IS NULL OR a IN (SELECT x FROM t1);
         EXPLAIN QUERY PLAN SELECT * FROM t0 WHERE -((b = (SELECT 1) AND 0) IS NULL) NOTNULL OR a IN (SELECT x FROM t1);
         EXPLAIN QUERY PLAN SELECT * FROM t0 JOIN t1 ON ((SELECT 1) AND 0) OR x IN (SELECT a FROM t0);
         EXPLAIN QUERY PLAN SELECT count(*) FROM t0 GROUP BY a HAVING ((SELECT 1) AND 0) OR max(b) IN (SELECT x FROM t1);
         EXPLAIN SELECT * FROM t0 WHERE (a IN (SELECT x FROM t1)) AND 0 OR b IN (SELECT y FROM t1);
         EXPLAIN SELECT (SELECT 1 FROM t0 WHERE (SELECT 2) AND 0), (SELECT max(a) FROM t0) FROM t0;
         EXPLAIN SELECT (:a AND 0), :b, :a;
         EXPLAIN SELECT (?5 AND 0), ?;
         SELECT (b = (SELECT 1) AND 0) IS NULL, ((SELECT 1) AND 0) NOTNULL, (SELECT 1) AND 0 FROM t1;
         CREATE TRIGGER tr AFTER INSERT ON t0 BEGIN SELECT ((SELECT 1) AND 0) OR new.a IN (SELECT x FROM t1); END;
         EXPLAIN INSERT INTO t0 VALUES(1,2);
        ",
    );
}
