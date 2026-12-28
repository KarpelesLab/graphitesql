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
