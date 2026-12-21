//! Former known divergences of the TCL-suite slice (`tests/tcl_slice/`) in
//! code generation and SQL functions, checked differentially: each script
//! runs through the `sqlite3` CLI (3.55 or later; skipped otherwise) and the
//! `graphitesql` shell on a fresh in-memory database, and stdout, stderr and
//! the exit status must match. The TCL case each script comes from is named
//! in its test.

#![cfg(feature = "std")]

use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_355() -> bool {
    let Ok(out) = Command::new("sqlite3").arg("--version").output() else {
        return false;
    };
    let v = String::from_utf8_lossy(&out.stdout);
    let mut it = v
        .split_whitespace()
        .next()
        .unwrap_or("")
        .split('.')
        .map(|p| p.parse::<u32>().unwrap_or(0));
    (it.next().unwrap_or(0), it.next().unwrap_or(0)) >= (3, 55)
}

fn run(bin: &str, args: &[&str], sql: &str) -> (String, String, i32) {
    let mut child = Command::new(bin)
        .args(args)
        .env("NO_COLOR", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(sql.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    (
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
        out.status.code().unwrap_or(-1),
    )
}

/// Run `sql` through both shells (in-memory database) and compare.
fn check(tag: &str, sql: &str) {
    check_args(tag, &[":memory:"], sql);
}

fn check_args(tag: &str, args: &[&str], sql: &str) {
    if !sqlite3_355() {
        eprintln!("{tag}: sqlite3 3.55+ not available; skipping");
        return;
    }
    let s = run("sqlite3", args, sql);
    let g = run(env!("CARGO_BIN_EXE_graphitesql"), args, sql);
    assert_eq!(s.0, g.0, "stdout mismatch for `{tag}`");
    assert_eq!(s.1, g.1, "stderr mismatch for `{tag}`");
    assert_eq!(s.2, g.2, "exit status mismatch for `{tag}`");
}

/// func6-300: `sqlite_offset()` of a column read through a covering index
/// (OP_Offset's column number is not translated by `sqlite3WhereEnd`).
#[test]
fn sqlite_offset_through_covering_index() {
    check(
        "func6-300",
        "CREATE TABLE t2(a INT, b INT PRIMARY KEY) WITHOUT ROWID;
         CREATE INDEX x3 ON t2(b);
         INSERT INTO t2 VALUES(5,7),(8,9);
         CREATE TABLE t1(a INT PRIMARY KEY, b TEXT);
         SELECT * FROM t1 WHERE a IN (SELECT sqlite_offset(b) FROM t2);
         SELECT sqlite_offset(b) FROM t2;
         SELECT sqlite_offset(b), sqlite_offset(a) FROM t2 INDEXED BY x3 WHERE b>0;",
    );
}

/// indexA-4.1.1: a bare column of an aggregate query, fixed to a constant by
/// the WHERE clause of the partial index that covers the loop.
#[test]
fn aggregate_bare_column_fixed_by_partial_index() {
    check(
        "indexA-4.1.1",
        "CREATE TABLE t2(a INTEGER, b TEXT);
         INSERT INTO t2 VALUES(1,'two'),(2,'two'),(3,'two'),(1,'three'),(2,'three');
         CREATE INDEX t2a_two ON t2(a) WHERE b='two';
         SELECT sum(a), b FROM t2 WHERE b='two';
         EXPLAIN QUERY PLAN SELECT sum(a), b FROM t2 WHERE b='two';
         EXPLAIN SELECT sum(a), b FROM t2 WHERE b='two';",
    );
}

/// aggnested-10.1 / aggnested-11.2: the count-of-view optimization must not
/// rewrite a correlated subquery (whose UNION ALL arm holds an aggregate of
/// an outer column): the misuse of that aggregate is reported.
#[test]
fn count_of_view_skips_correlated_subquery() {
    check(
        "aggnested-10.1",
        "CREATE TABLE t0(c1, c2); INSERT INTO t0 VALUES(1,2);
         CREATE TABLE t1(c3, c4); INSERT INTO t1 VALUES(3,4);
         SELECT * FROM t0 WHERE EXISTS (SELECT 1 FROM t1 GROUP BY c3 HAVING ( SELECT count(*) FROM (SELECT 1 UNION ALL SELECT sum(DISTINCT c1) ) ) ) BETWEEN 1 AND 1;
         SELECT (SELECT count(*) FROM (SELECT 1 UNION ALL SELECT c1)) FROM t0;
         SELECT (SELECT count(*) FROM (SELECT 1 UNION ALL SELECT c3 FROM t1)) FROM t0;",
    );
    check(
        "aggnested-11.2",
        "CREATE TABLE t1(c1); INSERT INTO t1 VALUES(11);
         CREATE TABLE t2(c2);
         SELECT * FROM t1 WHERE EXISTS(SELECT 1 FROM t2 WHERE (
           SELECT COUNT(*) FROM (SELECT 1 UNION ALL SELECT SUM(c1))));
         SELECT * FROM t1 WHERE (SELECT COUNT(*) FROM (SELECT 1 UNION ALL SELECT SUM(c1)));
         SELECT (SELECT COUNT(*) FROM (SELECT 1 UNION ALL SELECT SUM(c1))) FROM t1;",
    );
}

/// joinI-1.1.2 / joinI-3.4 / json108-2.2..2.4: `selectCheckOnClauses`
/// walks into subqueries (with the outer FROM clauses as parent contexts)
/// and checks the arguments of table-valued functions left of an outer join.
#[test]
fn on_clause_and_table_function_args_referencing_right_tables() {
    check(
        "joinI-1.1.2",
        r#"
CREATE TABLE t1(a INT);
CREATE TABLE t2(b INT);
CREATE TABLE t3(c INT);
SELECT * FROM t1 RIGHT JOIN t2 ON t2.b=t3.c CROSS JOIN t3;
SELECT * FROM t1 RIGHT JOIN t2 ON t2.b=(SELECT t3.c) CROSS JOIN t3;
SELECT * FROM t1 LEFT JOIN t2 ON t2.b=(SELECT t3.c) CROSS JOIN t3;
SELECT * FROM t1 LEFT JOIN t2 ON t2.b=(SELECT max(c) FROM t3 WHERE c=t1.a);
CREATE TABLE t0(c0, c1);
CREATE TABLE t4(y);
SELECT 5678 FROM t0 RIGHT JOIN t1 ON (SELECT 1 FROM t2 RIGHT JOIN t3 ON t4.y) CROSS JOIN t4;
SELECT 5678 FROM t0 RIGHT JOIN t1 ON (SELECT 1 FROM t2 RIGHT JOIN t3 ON 0=t1.a) CROSS JOIN t4;
SELECT 5678 FROM t0 RIGHT JOIN t1 ON (SELECT 1 FROM t2 RIGHT JOIN t3 ON 0=t4.y) CROSS JOIN t4;
CREATE TABLE obj(x);
INSERT INTO obj VALUES('{name:"value"}');
CREATE TABLE one(y);
INSERT INTO one VALUES(1);
SELECT key, value FROM json_tree(obj.x) LEFT JOIN obj;
SELECT key, value FROM json_tree(obj.x) LEFT JOIN obj WHERE obj.x!='';
SELECT key, value FROM json_tree(obj.x), one LEFT JOIN obj WHERE obj.x!='';
SELECT key, value FROM json_tree(obj.x), obj LEFT JOIN one;
SELECT key, value FROM obj RIGHT JOIN json_tree(obj.x);
SELECT key, value FROM obj, json_tree(obj.x) RIGHT JOIN one;
SELECT key, value FROM obj LEFT JOIN json_tree(obj.x);
SELECT key, value FROM json_tree(one.y) JOIN obj LEFT JOIN one;
"#,
    );
}

/// json101-26.1: json_each / json_tree over a JSONB blob whose header is
/// valid but whose content is not walk it node by node as json.c does (an
/// object with a dangling label yields that label as its value; the error
/// surfaces only when the walk reaches a node that does not fit).
#[test]
fn json_each_over_malformed_jsonb() {
    check(
        "json101-26.1",
        r#"
.mode quote
SELECT * FROM json_each(x'CC141761133117621332176313331764133437656565');
SELECT * FROM json_tree(x'CC141761133117621332176313331764133437656565');
SELECT id,key FROM json_tree(x'CC141761133117621332176313331764133437656565');
SELECT id FROM json_tree(x'CC141761133117621332176313331764133437656565');
SELECT * FROM jsonb_each(x'CC141761133117621332176313331764133437656565');
SELECT * FROM jsonb_tree(x'CC141761133117621332176313331764133437656565');
SELECT value FROM json_each(x'CC141761133117621332176313331764133437656565') WHERE key='eee';
SELECT * FROM json_tree(x'cb0a1b13311b13321317613333');
SELECT * FROM json_tree(x'cb0b1b13311b13321317613333');
SELECT * FROM json_tree(x'cb0b1b13311b1332131761b333');
SELECT * FROM json_each(x'cb0b1b13311b1332131761b333');
SELECT * FROM json_tree(x'CC0C17611D0313311762133217631333');
SELECT * FROM json_each(x'5b31', '$');
SELECT * FROM json_each(x'CC141761133117621332176313331764133437656565', '$');
SELECT * FROM json_tree(x'CC141761133117621332176313331764133437656565', '$');
SELECT * FROM json_each(x'13');
SELECT * FROM json_each(x'13ff');
SELECT * FROM json_each(x'1bff');
"#,
    );
}

/// window1-61.4.3: in a non-aggregate query with window functions, an
/// aggregate of the outer query inside an ORDER BY subquery is a misuse
/// (reported with no error offset).
#[test]
fn window_query_order_by_subquery_aggregate_misuse() {
    check(
        "window1-61.4.3",
        r#"
CREATE TABLE t1(a);
CREATE TABLE t2(y);
SELECT sum(a) OVER ( ORDER BY a ) FROM t1 ORDER BY (SELECT sum(a) FROM t2);
INSERT INTO t1 VALUES(1),(2);
INSERT INTO t2 VALUES(5);
SELECT sum(a) OVER ( ORDER BY a ) FROM t1 ORDER BY (SELECT sum(a) FROM t2);
SELECT a FROM t1 ORDER BY (SELECT sum(a) FROM t2);
SELECT sum(a) OVER () FROM t1 ORDER BY (SELECT sum(a) FROM t2);
SELECT sum(a) OVER (), a FROM t1 ORDER BY (SELECT max(a) FROM t2);
SELECT sum(a) OVER () FROM t1 ORDER BY (SELECT sum(y) FROM t2);
SELECT sum(a) OVER () FROM t1 ORDER BY sum(a);
SELECT sum(a) OVER () FROM t1 ORDER BY (SELECT sum(a));
SELECT sum(a) OVER () FROM t1 ORDER BY (SELECT (SELECT sum(a)) FROM t2);
SELECT sum(a) OVER () FROM t1 ORDER BY (SELECT x FROM (SELECT sum(y) AS x FROM t2));
SELECT sum(a) OVER () FROM t1 GROUP BY a ORDER BY (SELECT sum(a) FROM t2);
"#,
    );
}

/// alterlegacy-*: `PRAGMA legacy_alter_table=ON` reaches ALTER TABLE
/// RENAME (`SQLITE_LegacyAlter`): only the table's own CREATE statement,
/// its indexes' and triggers' table names (and, with foreign keys on, the
/// REFERENCES clauses) are rewritten; views, CHECK constraints, partial
/// index WHERE clauses and trigger bodies are left alone (and an index or
/// CHECK left dangling fails the "after rename" test).
#[test]
fn legacy_alter_table_rename() {
    check(
        "alterlegacy-1.2",
        "PRAGMA legacy_alter_table = 1;
         CREATE TABLE t1(a, b, CHECK(t1.a != t1.b));
         CREATE TABLE t2(a, b);
         CREATE INDEX t2expr ON t2(a) WHERE t2.b>0;
         ALTER TABLE t1 RENAME TO t1new;
         SELECT sql FROM sqlite_master;
         ALTER TABLE t2 RENAME TO t2new;
         SELECT sql FROM sqlite_master;
         PRAGMA legacy_alter_table = 0;
         ALTER TABLE t1 RENAME TO t1new;
         SELECT sql FROM sqlite_master;",
    );
    check(
        "alterlegacy-3..9",
        r#"
PRAGMA legacy_alter_table = 1;
CREATE TABLE txx(a, b, c);
INSERT INTO txx VALUES(1, 2, 3);
CREATE VIEW vvv AS SELECT main.txx.a, txx.b, c FROM txx;
CREATE VIEW uuu AS SELECT main.one.a, one.b, c FROM txx AS one;
CREATE VIEW temp.ttt AS SELECT main.txx.a, txx.b, one.b, main.one.a FROM txx AS one, txx;
ALTER TABLE txx RENAME TO "t xx";
SELECT * FROM vvv;
SELECT sql FROM sqlite_master WHERE name='vvv';
SELECT * FROM uuu;
SELECT * FROM ttt;
SELECT sql FROM sqlite_temp_master WHERE name='ttt';
CREATE table t1(x, y);
CREATE table t2(a, b);
CREATE TRIGGER tr1 AFTER INSERT ON t1 BEGIN
  SELECT t1.x, * FROM t1, t2;
  INSERT INTO t2 VALUES(new.x, new.y);
END;
INSERT INTO t1 VALUES(1, 1);
ALTER TABLE t1 RENAME TO t11;
INSERT INTO t11 VALUES(2, 2);
ALTER TABLE t11 RENAME TO t1;
ALTER TABLE t2 RENAME TO t22;
INSERT INTO t1 VALUES(3, 3);
SELECT name, sql FROM sqlite_master WHERE type='trigger';
CREATE TABLE t9(a, b, c);
CREATE TABLE t10(a, b, c);
CREATE TEMP TABLE t9(a, b, c);
CREATE TRIGGER temp.t9t AFTER INSERT ON temp.t9 BEGIN
  INSERT INTO t10 VALUES(new.a, new.b, new.c);
END;
INSERT INTO temp.t9 VALUES(1, 2, 3);
ALTER TABLE temp.t9 RENAME TO 't1234567890';
SELECT sql FROM sqlite_temp_master;
CREATE TABLE v1t(a, b);
CREATE VIEW v1 AS SELECT * FROM nosuch;
ALTER TABLE v1t RENAME TO v1t2;
CREATE INDEX v1i ON v1t2(a) WHERE v1t2.b > 0;
ALTER TABLE v1t2 RENAME TO v1t3;
SELECT sql FROM sqlite_master WHERE name LIKE 'v1%' ORDER BY name;
PRAGMA legacy_alter_table;
PRAGMA legacy_alter_table = 0;
ALTER TABLE v1t2 RENAME TO v1t4;
"#,
    );
}

/// alter-22.2: the CHECK constraints of an added column are resolved when
/// the rewritten schema reloads, so their errors are run-time "error in
/// table T after add column: …" (an unknown function is "unknown function:
/// f()" from the quick_check scan).
#[test]
fn add_column_check_errors_after_reload() {
    check(
        "alter-22.2",
        r#"
CREATE TABLE t1(a,b);
ALTER TABLE t1 ADD COLUMN c CHECK( sqlite_fail('bummer',1) );
ALTER TABLE t1 ADD COLUMN c CHECK( if(c<10,1,nosuchfunc(1)) );
ALTER TABLE t1 ADD COLUMN c CHECK( if(c<10,1,abs(1,2)) );
ALTER TABLE t1 ADD COLUMN c CHECK( nosuchfunc(1) );
ALTER TABLE t1 ADD COLUMN c CHECK( c > (SELECT 1) );
ALTER TABLE t1 ADD COLUMN c CHECK( c > nosuch );
ALTER TABLE t1 ADD COLUMN c CHECK( sum(c) );
ALTER TABLE t1 ADD COLUMN c CHECK( c > ? );
ALTER TABLE t1 ADD COLUMN c CHECK( sqlite_fail('bummer',1,2) );
INSERT INTO t1 VALUES(1,2);
ALTER TABLE t1 ADD COLUMN c CHECK( nosuchfunc(1) );
ALTER TABLE t1 ADD COLUMN c CHECK( sqlite_fail('bummer',1) );
SELECT sql FROM sqlite_master;
CREATE TABLE t2(a, CHECK( sqlite_fail('bummer',1) ));
CREATE TABLE t3(a, CHECK( nosuchfunc(a) ));
"#,
    );
}

/// alterdropcol2-2.3.1: a string-literal index term names a column
/// (`sqlite3StringToId`), so dropping that column breaks the index.
#[test]
fn drop_column_used_by_string_literal_index_term() {
    check(
        "alterdropcol2-2.3.1",
        r#"
CREATE TABLE 'one two'('x y', 'z 1', 'a b');
CREATE INDEX idx ON 'one two'('z 1');
ALTER TABLE 'one two' DROP COLUMN 'z 1';
SELECT sql FROM sqlite_master;
CREATE TABLE x(a, b, c);
CREATE INDEX xi ON x(b);
ALTER TABLE x DROP COLUMN b;
SELECT sql FROM sqlite_master;
"#,
    );
}

/// altertab3-19.x / 20.10 / 24.2 / 24.4, altertab-29.5: the ALTER TABLE
/// rename walk. Window frame bounds are not resolved, but the CTEs of the
/// subqueries in them are prepared; a CTE of a nested WITH sees the outer
/// WITH; `x AND 0` is not folded while parsing for a rename; the CTEs of a
/// folded `x IN ()` are still prepared.
#[test]
fn rename_walk_ctes_frames_and_folds() {
    check(
        "altertab3-19",
        r#"
CREATE TABLE a(x);
CREATE VIEW q1 AS SELECT 123 WINDOW x AS (RANGE BETWEEN UNBOUNDED PRECEDING AND INDEXED() OVER(PARTITION BY ( WITH x AS(VALUES(col1)) VALUES(453) )) FOLLOWING);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 123 WINDOW x AS (RANGE BETWEEN UNBOUNDED PRECEDING AND (SELECT col1) FOLLOWING);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 123 WINDOW x AS (RANGE BETWEEN UNBOUNDED PRECEDING AND col1 FOLLOWING);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 123 WINDOW x AS (RANGE BETWEEN UNBOUNDED PRECEDING AND count(*) OVER (PARTITION BY col1) FOLLOWING);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 123 WINDOW x AS (RANGE BETWEEN UNBOUNDED PRECEDING AND count(*) OVER (PARTITION BY (SELECT col1)) FOLLOWING);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT (WITH x AS(VALUES(col1)) VALUES(453));
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 123 FROM a WINDOW x AS (PARTITION BY col1);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 123 FROM a WINDOW x AS (ORDER BY col1);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 99 WINDOW x AS (RANGE BETWEEN UNBOUNDED PRECEDING AND count(*)OVER(PARTITION BY (WITH a AS(VALUES(2),(x3))VALUES(0))) FOLLOWING)ORDER BY x2,sum(1)OVER(PARTITION BY avg(5)OVER(PARTITION BY x1));
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 99 ORDER BY x2;
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 99 WINDOW x AS (RANGE BETWEEN UNBOUNDED PRECEDING AND (SELECT 1 FROM nosuchtab) FOLLOWING);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 99 WINDOW x AS (ROWS BETWEEN UNBOUNDED PRECEDING AND (SELECT col1) FOLLOWING);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT 99 WINDOW x AS (ROWS BETWEEN (SELECT col1) PRECEDING AND CURRENT ROW);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
CREATE VIEW q1 AS SELECT sum(1) OVER (ROWS BETWEEN (SELECT col1) PRECEDING AND CURRENT ROW);
ALTER TABLE a RENAME TO g;
ALTER TABLE g RENAME TO a;
DROP VIEW q1;
"#,
    );
    check(
        "altertab3-24",
        r#"
CREATE TABLE v0 (v1); 
CREATE TABLE v2 (v3);
CREATE TRIGGER x AFTER INSERT ON v2 WHEN ( 1 AND (SELECT rowid FROM v0) ) BEGIN DELETE FROM v2; END;
CREATE TRIGGER y AFTER INSERT ON v2 WHEN ( 0 AND (SELECT rowid FROM v0) ) BEGIN DELETE FROM v2; END;
CREATE VIEW vv AS SELECT 1 WHERE 0 AND (SELECT rowid FROM v0);
CREATE VIEW vw AS SELECT 0 AND (SELECT rowid FROM v0);
ALTER TABLE v0 RENAME TO xyz;
SELECT sql FROM sqlite_master;
"#,
    );
    check(
        "altertab-29.5",
        r#"
CREATE TABLE v0 (v1); 
CREATE TABLE v2 (v3 INTEGER UNIQUE ON CONFLICT ABORT); 
CREATE TRIGGER x AFTER INSERT ON v2 WHEN ( 
      ( SELECT v1 AS PROMO_REVENUE FROM v2 JOIN v0 USING ( VALUE ) ) AND 0 ) 
  BEGIN 
    DELETE FROM v2; 
  END; 
ALTER TABLE v0 RENAME TO x ;
DROP TRIGGER x;
CREATE TRIGGER x AFTER INSERT ON v2 WHEN (
    0 AND (SELECT rowid FROM v0)
  ) BEGIN
    DELETE FROM v2;
  END;
ALTER TABLE v0 RENAME TO xyz;
SELECT sql FROM sqlite_master WHERE type='trigger';
CREATE TABLE t2(x);
CREATE VIEW v2v AS
    WITH p AS ( SELECT 1 FROM t2 ),
         g AS ( SELECT 1 FROM (
           WITH i AS (SELECT 1 FROM p, t2)
           SELECT * FROM i
         )
    )
    SELECT 1 FROM g;
SELECT * FROM v2v;
ALTER TABLE t2 RENAME TO t3;
SELECT sql FROM sqlite_schema WHERE name='v2v';
CREATE TABLE s(a, b, c);
CREATE INDEX k ON s( (WITH s AS( SELECT * ) VALUES(2) ) IN () );
ALTER TABLE s RENAME a TO a2;
"#,
    );
}

/// altercol-23.0 / altercons-12.0: RENAME COLUMN rewrites a string-literal
/// index term (the parser maps string tokens while parsing for ALTER
/// TABLE); ADD CONSTRAINT keeps the C comments that follow the constraint
/// (alterRtrimFragment up to the end of the statement).
#[test]
fn rename_string_index_term_and_add_constraint_comments() {
    check(
        "altercol-23.0",
        r#"
CREATE TABLE t1('a'"b",c);
CREATE INDEX i1 ON t1('a');
INSERT INTO t1 VALUES(1,2), (3,4);
SELECT * FROM t1 INDEXED BY i1 WHERE a=1;
ALTER TABLE t1 RENAME COLUMN a TO x;
PRAGMA integrity_check;
SELECT sql FROM sqlite_schema;
CREATE TABLE t2(a);
ALTER TABLE t2 ADD CHECK(a>0) /* a must be positive */;
ALTER TABLE t2 ADD CHECK(a>1) -- trailing
;
SELECT sql FROM sqlite_schema WHERE name='t2';
ALTER TABLE t2 ADD CONSTRAINT c3 CHECK(a>2) /* one */ /* two */ -- three
;
SELECT sql FROM sqlite_schema WHERE name='t2';
ALTER TABLE t2 ADD CHECK(a>3) /* unterminated
"#,
    );
}

/// altertab-16.24: in defensive mode (the shell's default) a view, index or
/// trigger may not take a shadow table's name.
#[test]
fn shadow_names_reserved_for_views_indexes_triggers() {
    check(
        "altertab-16.24",
        r#"
CREATE VIRTUAL TABLE y1 USING fts3;
CREATE TABLE abc(x);
CREATE TABLE y1_segments AS SELECT * FROM abc;
CREATE VIEW y1_segments AS SELECT * FROM abc;
CREATE VIEW y1_content AS SELECT 1;
CREATE TRIGGER y1_segdir AFTER INSERT ON abc BEGIN SELECT 1; END;
CREATE INDEX y1_stat ON abc(x);
CREATE VIEW y1_other AS SELECT 1;
"#,
    );
}

/// with1-13.3: selectExpander drops a `*` with no table and goes on, so a
/// CTE's column-count error replaces "no tables specified".
#[test]
fn cte_column_count_after_unexpandable_star() {
    check(
        "with1-13.3",
        r#"
WITH RECURSIVE c(i,j) AS (SELECT 5,* UNION ALL SELECT i+1,11 FROM c WHERE i<10) SELECT i FROM c;
WITH RECURSIVE c(i) AS (SELECT 5,* UNION ALL SELECT i+1 FROM c WHERE i<10) SELECT i FROM c;
WITH c(i,j) AS (SELECT *) SELECT i FROM c;
WITH c(i,j) AS (SELECT 1, 2, *) SELECT i FROM c;
WITH c(i,j) AS (SELECT 1, *, 2) SELECT i FROM c;
WITH c(i) AS (SELECT *) SELECT i FROM c;
"#,
    );
}

/// window8-8.3 / 8.4 / window1-67.1: the select expander walks the windows
/// of window functions and the WINDOW definitions, so their subqueries are
/// expanded inside the query's WITH scope.
#[test]
fn window_subqueries_expanded_in_with_scope() {
    check(
        "window8-8.3",
        r#"
CREATE TABLE tx(a INTEGER PRIMARY KEY);
INSERT INTO tx VALUES(1), (2), (3), (4), (5), (6);
CREATE TABLE map(v INTEGER PRIMARY KEY, t TEXT);
INSERT INTO map VALUES (1, 'odd'), (2, 'even'), (3, 'odd'), (4, 'even'), (5, 'odd'), (6, 'even');
WITH map2 AS (SELECT * FROM map) SELECT sum(a) OVER (PARTITION BY (SELECT t FROM map2 WHERE v=a) ORDER BY a) FROM tx;
WITH map2 AS (SELECT * FROM map) SELECT sum(a) OVER win FROM tx WINDOW win AS (PARTITION BY (SELECT t FROM map2 WHERE v=a) ORDER BY a);
WITH map2 AS (SELECT * FROM map) SELECT (SELECT t FROM map2 WHERE v=a) FROM tx;
WITH map2 AS (SELECT * FROM map) SELECT a FROM tx ORDER BY (SELECT t FROM map2 WHERE v=a), a;
WITH map2 AS (SELECT v, t FROM map) SELECT sum(a) OVER (PARTITION BY (SELECT t FROM map2 WHERE v=a)) FROM tx;
WITH map2 AS (SELECT * FROM map) SELECT sum(a) OVER (PARTITION BY (SELECT 1 FROM map2)) FROM tx;
WITH map2 AS (SELECT * FROM map) SELECT sum(a) OVER (PARTITION BY (SELECT v FROM map2)) FROM tx;
WITH map2 AS (SELECT * FROM map) SELECT sum(a) OVER (PARTITION BY (SELECT a FROM map2)) FROM tx;
WITH map2(v,t) AS (SELECT * FROM map) SELECT sum(a) OVER (PARTITION BY (SELECT t FROM map2)) FROM tx;
WITH map2 AS (SELECT * FROM map) SELECT sum(a) OVER (ORDER BY (SELECT t FROM map2 WHERE v=a)) FROM tx;
WITH map2 AS (SELECT * FROM map) SELECT 1 + sum(a) OVER (PARTITION BY (SELECT t FROM map2 WHERE v=a)) FROM tx;
WITH map2 AS (SELECT * FROM map) SELECT abs(sum(a) OVER (PARTITION BY (SELECT t FROM map2 WHERE v=a))) FROM tx;
CREATE TABLE t3(a,b,c);
SELECT a,c,b FROM t3 INTERSECT SELECT a,b,c FROM t3 ORDER BY (SELECT nth_value(a,2) OVER w1 WINDOW w1 AS ( ORDER BY ((SELECT 1 FROM v1)) ));
"#,
    );
}

/// select4-6.2: a compound's ORDER BY term is resolved with aggregates
/// allowed (and the result set's AS-names visible) before it is matched
/// against the result columns, so `ORDER BY count(*)` finds `count(*)`.
#[test]
fn compound_order_by_aggregate_term() {
    check(
        "select4-6.2",
        r#"
CREATE TABLE t1(n, log);
INSERT INTO t1 VALUES(1,0),(2,1),(3,2),(4,2),(5,3),(6,3),(7,3),(8,3);
SELECT log, count(*) FROM t1 GROUP BY log UNION SELECT log, n FROM t1 WHERE n=7 ORDER BY count(*), log;
SELECT log, count(*) AS c FROM t1 GROUP BY log UNION SELECT log, n FROM t1 WHERE n=7 ORDER BY c, log;
SELECT log, max(n) FROM t1 GROUP BY log UNION SELECT log, n FROM t1 ORDER BY max(n);
SELECT log, n FROM t1 UNION SELECT log, max(n) FROM t1 GROUP BY log ORDER BY max(n);
SELECT log, count(*) FROM t1 GROUP BY log UNION SELECT log, n FROM t1 WHERE n=7 ORDER BY sum(n);
SELECT log FROM t1 UNION SELECT n FROM t1 ORDER BY (SELECT 1);
SELECT log+1 AS x FROM t1 UNION SELECT n FROM t1 ORDER BY x+0;
"#,
    );
}

/// trigger1-22.10: a trigger body whose sub-parse factored constants out
/// (after sqlite3ExprCodeRunJustOnce turned okConstFactor on) compiles as
/// in SQLite (those constants are never coded) instead of failing.
#[test]
fn trigger_body_with_factored_constants() {
    check(
        "trigger1-22.10",
        r#"
CREATE TABLE t1(a INTEGER PRIMARY KEY, b DOUBLE);
CREATE TRIGGER x AFTER UPDATE ON t1 BEGIN
 SELECT sum(b)OVER(ORDER BY (SELECT b FROM t1 AS x WHERE b IN (t1.a,127,t1.b) GROUP BY b)) FROM t1 GROUP BY a;
END;
CREATE TEMP TRIGGER x BEFORE INSERT ON t1 BEGIN
  UPDATE t1 SET b=randomblob(10) WHERE b >= 'E' AND a < (SELECT a FROM t1 WHERE a<22 GROUP BY b);
END;
INSERT INTO t1(b) VALUES('Y'),('X'),('Z');
SELECT a, CASE WHEN typeof(b)='text' THEN quote(b) ELSE '<blob>' END, '|' FROM t1;
EXPLAIN UPDATE t1 SET b=1;
"#,
    );
}

/// joinH-16.3.1 / 16.4.1 / 16.5.2: a parenthesized join that matches a
/// USING column twice is an ambiguous column name.
#[test]
fn nested_from_using_column_matched_twice_is_ambiguous() {
    check(
        "joinH-16.3.1",
        r#"
CREATE TABLE t0_a (c0 INT);
CREATE TABLE t0_b (c0 INT);
CREATE TABLE t2 (c0 INT);
INSERT INTO t2 VALUES (1);
SELECT * FROM (t0_a RIGHT JOIN (t2 LEFT JOIN t0_b) USING (c0));
SELECT * FROM (t0_a JOIN (t2 LEFT JOIN t0_b) USING (c0));
SELECT * FROM t0_a RIGHT JOIN (t2 LEFT JOIN t0_b) USING (c0);
SELECT * FROM t0_a LEFT JOIN (t2 LEFT JOIN t0_b) USING (c0);
SELECT c0 FROM t0_a RIGHT JOIN (t2 LEFT JOIN t0_b) USING (c0);
SELECT 1 FROM t0_a RIGHT JOIN (t2 LEFT JOIN t0_b) USING (c0);
SELECT * FROM (t0_a RIGHT JOIN (SELECT * FROM t2 LEFT JOIN t0_b) USING (c0));
"#,
    );
}

/// index-21.1: a TEMP index looks its table up in every database, and a
/// table outside TEMP is "cannot create a TEMP index on non-TEMP table".
#[test]
fn temp_index_on_non_temp_table() {
    check(
        "index-21.1",
        r#"
CREATE TABLE t6(a,b,c);
CREATE INDEX temp.i21 ON t6(c);
CREATE TEMP TABLE t7(a);
CREATE INDEX temp.i22 ON t7(a);
CREATE INDEX temp.i23 ON nosuch(a);
CREATE INDEX temp.i24 ON main.t6(c);
SELECT name, tbl_name FROM sqlite_temp_master ORDER BY name;
"#,
    );
}

/// indexA-6.7: the Bloom filter is built from a scan of the table, with
/// the partial-index constants (and indexed expressions) set aside.
#[test]
fn bloom_filter_ignores_partial_index_constants() {
    check(
        "indexA-6.7",
        r#"
CREATE TABLE t1(a INTEGER PRIMARY KEY, b, c);
CREATE TABLE t2(x INTEGER PRIMARY KEY, y INTEGER, z INTEGER);
INSERT INTO t1 VALUES(1, 1, 1);
INSERT INTO t1 VALUES(2, 1, 2);
INSERT INTO t2 VALUES(1, 5, 1);
INSERT INTO t2 VALUES(2, 5, 2);
CREATE INDEX t2z ON t2(z) WHERE y=5;
ANALYZE;
UPDATE sqlite_stat1 SET stat = '50 1' WHERE idx='t2z';
UPDATE sqlite_stat1 SET stat = '50' WHERE tbl='t2' AND idx IS NULL;
UPDATE sqlite_stat1 SET stat = '5000' WHERE tbl='t1' AND idx IS NULL;
ANALYZE sqlite_schema;
SELECT * FROM t1, t2 WHERE b=1 AND z=c AND y=5;
SELECT * FROM t1 LEFT JOIN t2 ON (y=5) WHERE b=1 AND z IS c;
CREATE INDEX t2yz ON t2(y, z) WHERE y=5;
SELECT * FROM t1 LEFT JOIN t2 ON (y=5) WHERE b=1 AND z IS c;
EXPLAIN SELECT * FROM t1 LEFT JOIN t2 ON (y=5) WHERE b=1 AND z IS c;
"#,
    );
}

/// index6-10.2eqp: a `constant = column` WHERE term implied by the partial
/// index (once exprAnalyze commutes it) does not stop the index covering.
#[test]
fn partial_index_covering_with_commuted_term() {
    check(
        "index6-10.2eqp",
        r#"
CREATE TABLE t10(a,b,c,d,e INTEGER PRIMARY KEY);
INSERT INTO t10 VALUES (1,2,3,4,5), (2,3,4,5,6), (3,4,5,6,7), (1,2,3,8,9);
CREATE INDEX t10x ON t10(d) WHERE a=1 AND b=2 AND c=3;
EXPLAIN QUERY PLAN SELECT e FROM t10 WHERE a=1 AND b=2 AND c=3 ORDER BY d;
EXPLAIN QUERY PLAN SELECT e FROM t10 WHERE c=3 AND 2=b AND a=1 ORDER BY d DESC;
EXPLAIN QUERY PLAN SELECT e FROM t10 WHERE c=3 AND b=2 AND a=1 ORDER BY d DESC;
EXPLAIN QUERY PLAN SELECT e FROM t10 WHERE 2=b AND a=1 AND c=3 ORDER BY d;
EXPLAIN SELECT e FROM t10 WHERE c=3 AND 2=b AND a=1 ORDER BY d DESC;
SELECT e FROM t10 WHERE c=3 AND 2=b AND a=1 ORDER BY d DESC;
"#,
    );
}

/// fkey8-10.x / 12.1: EXPLAIN QUERY PLAN compiles the statement with the
/// connection's flags, so the foreign-key child scans of a DELETE show.
#[test]
fn eqp_shows_foreign_key_child_scans() {
    check(
        "fkey8-10.1",
        r#"
  PRAGMA foreign_keys=ON;
  CREATE TABLE parent(id INTEGER PRIMARY KEY, code TEXT UNIQUE);
  CREATE TABLE c1(id INTEGER PRIMARY KEY, k REFERENCES parent(code));
  CREATE INDEX c1k ON c1(k);
  CREATE TABLE c2(id INTEGER PRIMARY KEY, k REFERENCES parent(code) ON DELETE CASCADE);
  CREATE INDEX c2k ON c2(k);
  CREATE TABLE c3(k INTEGER PRIMARY KEY REFERENCES parent(code) ON UPDATE CASCADE);
  EXPLAIN QUERY PLAN DELETE FROM parent WHERE id=1;
.eqp on
  DELETE FROM parent WHERE id=1;
"#,
    );
}
