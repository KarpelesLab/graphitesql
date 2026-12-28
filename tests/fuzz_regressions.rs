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
