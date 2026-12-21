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

/// upsert4-1.x.7: `ON CONFLICT … DO UPDATE SET (b, c) = (SELECT …)`, a
/// row-value subquery in the upsert's SET list (`excluded.*` in it makes it
/// correlated), interleaved with plain assignments, in a trigger too.
#[test]
fn upsert_set_row_value_subquery() {
    check(
        "upsert4-1.1.7",
        r#"
CREATE TABLE t1(a INTEGER PRIMARY KEY, b, c UNIQUE, d);
INSERT INTO t1 VALUES(1, NULL, 'one', 0),(2, NULL, 'two', 0),(3,NULL,'three',0);
INSERT INTO t1 VALUES(2, NULL, 'zero', 0) ON CONFLICT (a) DO UPDATE SET (b, c) = (SELECT 'x', 'y');
SELECT * FROM t1;
INSERT INTO t1 VALUES(2, NULL, 'zero', 0) ON CONFLICT (a) DO UPDATE SET d=5, (b, c) = (SELECT 'x'||excluded.c, b||'y'), a=a WHERE b>0;
INSERT INTO t1 VALUES(2, NULL, 'zero', 0) ON CONFLICT (a) DO UPDATE SET (b) = (SELECT 'q');
SELECT * FROM t1;
INSERT INTO t1 VALUES(3, NULL, 'zero', 0) ON CONFLICT (a) DO UPDATE SET (b, c) = (SELECT 1,2,3);
INSERT INTO t1 VALUES(9, NULL, 'one', 0) ON CONFLICT DO UPDATE SET (b, c) = (SELECT 'm','n') ;
SELECT * FROM t1;
INSERT INTO t1 VALUES(1, NULL, 'one', 0) ON CONFLICT DO UPDATE SET (b, c) = (SELECT 'm2','n2') ;
INSERT INTO t1 VALUES(9, NULL, 'n2', 0) ON CONFLICT DO UPDATE SET (b, c) = (SELECT 'm3','n3') ;
SELECT * FROM t1;
CREATE TABLE log(x);
CREATE TRIGGER tr AFTER INSERT ON log BEGIN INSERT INTO t1 VALUES(new.x, NULL, 'z', 0) ON CONFLICT(a) DO UPDATE SET (b,d) = (SELECT 'trig', count(*) FROM log); END;
INSERT INTO log VALUES(1),(2),(50);
SELECT * FROM t1;
SELECT sql FROM sqlite_master WHERE name='tr';
EXPLAIN INSERT INTO t1 VALUES(2, NULL, 'zero', 0) ON CONFLICT (a) DO UPDATE SET (b, c) = (SELECT 'x', 'y');
CREATE TABLE u1(a INTEGER PRIMARY KEY, b UNIQUE, c UNIQUE, d);
INSERT INTO u1 VALUES(1,1,1,1),(2,2,2,2);
EXPLAIN INSERT INTO u1 VALUES(1,5,5,5) ON CONFLICT DO UPDATE SET (b,d) = (SELECT excluded.b+10, excluded.d+(SELECT max(a) FROM u1));
INSERT INTO u1 VALUES(1,5,5,5) ON CONFLICT DO UPDATE SET (b,d) = (SELECT excluded.b+10, excluded.d+(SELECT max(a) FROM u1));
INSERT INTO u1 VALUES(7,2,9,5) ON CONFLICT DO UPDATE SET (b,d) = (SELECT excluded.b+20, excluded.d+(SELECT max(a) FROM u1));
INSERT INTO u1 VALUES(8,8,2,5) ON CONFLICT DO UPDATE SET (b,d) = (SELECT excluded.b+30, excluded.d+(SELECT max(a) FROM u1));
SELECT * FROM u1;
INSERT INTO u1 VALUES(1,5,5,5) ON CONFLICT(a) DO UPDATE SET b = (SELECT excluded.c*100);
CREATE TABLE excluded(c);
INSERT INTO excluded VALUES(42);
INSERT INTO u1 VALUES(1,5,5,5) ON CONFLICT(a) DO UPDATE SET (b,d) = (SELECT excluded.c, 3 FROM excluded);
INSERT INTO u1 VALUES(1,5,5,5) ON CONFLICT(a) DO UPDATE SET (b,d) = (SELECT 1);
INSERT INTO u1 VALUES(1,5,5,5) ON CONFLICT(a) DO UPDATE SET (b,d) = (1,2,3);
INSERT INTO u1 VALUES(1,5,5,5) ON CONFLICT(a) DO UPDATE SET (b,nosuch) = (SELECT 1,2);
SELECT * FROM u1;
CREATE TABLE u2(x INTEGER PRIMARY KEY, y);
CREATE TRIGGER ru2 AFTER INSERT ON u2 BEGIN INSERT INTO u1(a,b) VALUES(new.x, new.y) ON CONFLICT(a) DO UPDATE SET (c, d) = (SELECT excluded.b, new.y*2); END;
INSERT INTO u2 VALUES(1, 77);
SELECT * FROM u1;
ALTER TABLE u1 RENAME COLUMN d TO dd;
SELECT sql FROM sqlite_master WHERE name='ru2';
ALTER TABLE u2 RENAME COLUMN y TO yy;
SELECT sql FROM sqlite_master WHERE name='ru2';
"#,
    );
}

/// nulls1-3.1.11 / 3.1.12: `NULLS FIRST` / `NULLS LAST` on the conflict
/// target of the first upsert clause is `unsupported use of NULLS …`
/// (sqlite3HasExplicitNulls), in sqlite3Insert and as a trigger step.
#[test]
fn upsert_target_explicit_nulls() {
    check(
        "nulls1-3.1.11",
        r#"
CREATE TABLE t1(a INTEGER PRIMARY KEY, b UNIQUE, c UNIQUE, d);
INSERT INTO t1 VALUES(1, 2, 3, 4) ON CONFLICT (c NULLS FIRST) DO UPDATE SET a = a+1;
INSERT INTO t1 VALUES(1, 2, 3, 4) ON CONFLICT (c) DO NOTHING ON CONFLICT (a NULLS FIRST) DO UPDATE SET a = a+1;
CREATE TRIGGER tr1 AFTER INSERT ON t1 BEGIN
      INSERT INTO t1 VALUES(1, 2, 3, 4)
      ON CONFLICT (b DESC NULLS FIRST) DO UPDATE SET a = a+1;
    END;
CREATE TRIGGER tr1 AFTER INSERT ON nosuch BEGIN INSERT INTO t1 VALUES(1, 2, 3, 4) ON CONFLICT (b DESC NULLS FIRST) DO UPDATE SET a = a+1; END;
CREATE TRIGGER tr1 AFTER INSERT ON t1 BEGIN INSERT INTO t1 VALUES(1, 2, 3, 4) ON CONFLICT (b DESC NULLS FIRST) DO UPDATE SET a = a+1 RETURNING 1; END;
CREATE TRIGGER tr1 AFTER INSERT ON t1 BEGIN INSERT INTO main.t1 VALUES(1, 2, 3, 4) ON CONFLICT (b DESC NULLS FIRST) DO UPDATE SET a = a+1; END;
CREATE TEMP TRIGGER tr1 AFTER INSERT ON t1 BEGIN INSERT INTO main.t1 VALUES(1, 2, 3, 4) ON CONFLICT (b DESC NULLS FIRST) DO UPDATE SET a = a+1; END;
CREATE TRIGGER tr1 AFTER INSERT ON t1 BEGIN INSERT INTO t1 VALUES(1, 2, 3, 4) ON CONFLICT (b DESC NULLS FIRST) DO UPDATE SET a = a+1; SELECT nosuch(; END;
INSERT INTO nosuch VALUES(1) ON CONFLICT (b NULLS FIRST) DO NOTHING;
CREATE VIEW v AS SELECT 1 AS x;
INSERT INTO v VALUES(1) ON CONFLICT (b NULLS FIRST) DO NOTHING;
"#,
    );
}

/// orderby1-13.0: `ORDER BY 123 ISNULL` is the parse-time fold of a
/// constant (`Expr.op2` set), not the column number 0; so is the `0 AND x`
/// fold of sqlite3ExprAnd.
#[test]
fn folded_constant_is_no_order_by_column_number() {
    check(
        "orderby1-13.0",
        r#"
CREATE TABLE t1(x);
INSERT INTO t1 VALUES(4),(1),(3),(2);
SELECT * FROM t1 ORDER BY 123 ISNULL;
SELECT * FROM t1 ORDER BY 123 NOTNULL;
SELECT * FROM t1 ORDER BY 1 IS NULL;
SELECT * FROM t1 ORDER BY NOT 1;
SELECT * FROM t1 ORDER BY -1;
SELECT * FROM t1 ORDER BY +1;
SELECT * FROM t1 ORDER BY (1);
SELECT * FROM t1 GROUP BY 0 ISNULL;
SELECT * FROM t1 ORDER BY 0 AND x;
SELECT * FROM t1 ORDER BY x AND 0;
SELECT * FROM t1 ORDER BY 1 AND 0;
SELECT x IS (2 NOTNULL), x IS 1 NOTNULL FROM t1;
SELECT * FROM t1 ORDER BY (1) ISNULL;
SELECT * FROM t1 ORDER BY -(1 ISNULL) NOTNULL;
SELECT 1 ISNULL ISNULL NOTNULL, typeof(1 NOTNULL), 'a' IS NULL, x'00' IS NOT NULL, (1) ISNULL, 2.5 NOTNULL;
SELECT * FROM t1 WHERE 0 AND x;
SELECT * FROM t1 GROUP BY 1 NOTNULL;
CREATE VIEW v1 AS SELECT 1 ISNULL AS a, x NOTNULL FROM t1 ORDER BY 1 ISNULL;
SELECT * FROM v1;
EXPLAIN SELECT * FROM t1 ORDER BY 0 AND x;
SELECT x FROM t1 ORDER BY 1 NOTNULL, x;
"#,
    );
}

/// view-29.0 / 29.1: `CREATE VIEW IF NOT EXISTS IF AS …` stores `CREATE
/// VIEW IF AS …`, which OP_ParseSchema cannot re-read: "malformed database
/// schema (IF) - near "AS": syntax error", and nothing is created. Likewise
/// for a table, an index and a trigger named `IF`; EXPLAIN only compiles.
#[test]
fn stored_schema_text_that_does_not_reparse() {
    check(
        "view-29.0",
        r#"
CREATE TABLE t1(a,b,c);
CREATE VIEW IF NOT EXISTS IF AS SELECT null;
CREATE TABLE t2(c,d,e);
SELECT name FROM sqlite_schema ORDER BY name;
CREATE VIEW IF AS SELECT 1;
CREATE TABLE IF NOT EXISTS IF(x);
CREATE TRIGGER IF NOT EXISTS IF AFTER INSERT ON t1 BEGIN SELECT 1; END;
CREATE INDEX IF NOT EXISTS IF ON t1(a);
CREATE VIRTUAL TABLE IF NOT EXISTS IF USING rtree(id, x1, x2);
EXPLAIN CREATE VIEW IF NOT EXISTS IF AS SELECT null;
SELECT name FROM sqlite_schema ORDER BY name;
"#,
    );
}

/// altertab3-19.2.2: in rename mode the walks under a function call (its
/// arguments, ORDER BY, window, FILTER) do not abort the resolution: the
/// walk goes on and the last `sqlite3ErrorMsg` wins (`LIMIT x, f() OVER
/// (PARTITION BY y)` reports `x`, the offset, walked after the limit).
#[test]
fn rename_mode_function_errors_do_not_abort() {
    check(
        "altertab3-19.2.2",
        r#"
CREATE TABLE a(a,h CONSTRAINT a UNIQUE ON CONFLICT FAIL,CONSTRAINT a);
    DROP VIEW IF EXISTS q;
    
    CREATE VIEW q AS SELECT
    CAST(CAST(CAST(CAST(CAST(CAST(CAST(CAST(CAST(CAST(CAST(RIGHT
    AS)AS)AS)AS)AS)AS)AS)AS)AS)AS)AS)WINDOW x AS(RANGE BETWEEN UNBOUNDED
    PRECEDING AND INDEXED(*)OVER(PARTITION BY
    CROSS,CROSS,NATURAL,sqlite_master(*)OVER a,(WITH a AS(VALUES(LEFT)UNION
    VALUES(LEFT)UNION VALUES(LEFT)UNION VALUES(LEFT)UNION VALUES(LEFT)UNION
    VALUES(LEFT)UNION VALUES(LEFT))VALUES(LEFT))IN
    STORED,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT)*LEFT FOLLOWING)ORDER BY
    LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT LIMIT
    LEFT,INDEXED(*)OVER(PARTITION BY
    CROSS,CROSS,CROSS,LEFT,INDEXED(*)OVER(PARTITION BY
    CROSS,CROSS,CROSS),INDEXED(*)OVER(PARTITION BY
    LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT,LEFT),
    LEFT,LEFT,INNER,CROSS,CROSS,CROSS,INNER,NATURAL ORDER BY
    OUTER,NATURAL,NATURAL,NATURAL,NATURAL,NATURAL,NATURAL,NATURAL,INNER,
    INNER,INNER NULLS LAST GROUPS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED
    FOLLOWING); 
  
ALTER TABLE a RENAME TO g;
DROP VIEW q;
CREATE VIEW q AS SELECT 1 LIMIT f(x1) OVER (PARTITION BY x2), x3;
ALTER TABLE g RENAME TO a;
DROP VIEW q;
CREATE VIEW q AS SELECT 1 LIMIT f(x1) OVER (PARTITION BY x2) + x3;
ALTER TABLE a RENAME TO g;
DROP VIEW q;
CREATE VIEW q AS SELECT f(x1) FILTER (WHERE x5) + x3, x4;
ALTER TABLE g RENAME TO a;
DROP VIEW q;
CREATE VIEW q AS SELECT f(x1 ORDER BY x7) + x3, x4;
ALTER TABLE a RENAME TO g;
DROP VIEW q;
CREATE VIEW q AS SELECT f(x1) + x3, x4;
ALTER TABLE g RENAME TO a;
DROP VIEW q;
CREATE VIEW q AS SELECT f(x1) + (SELECT x8), x4;
ALTER TABLE a RENAME TO g;
DROP VIEW q;
CREATE VIEW q AS SELECT f(x1) OVER (PARTITION BY x2 ORDER BY x9) , x4;
ALTER TABLE g RENAME TO a;
DROP VIEW q;
CREATE VIEW q AS SELECT 1 FROM a WHERE count(x1) OVER () AND x2;
ALTER TABLE a RENAME TO g;
CREATE TRIGGER tr AFTER INSERT ON g BEGIN SELECT f(y1) + y2 FROM g; END;
DROP VIEW q;
ALTER TABLE g RENAME TO a;
ALTER TABLE a RENAME COLUMN h TO hh;
CREATE TABLE z(p, q);
CREATE VIEW zz AS SELECT sum(p) OVER (PARTITION BY q ORDER BY p) FROM z;
ALTER TABLE z RENAME COLUMN p TO pp;
SELECT sql FROM sqlite_master WHERE name='zz';
"#,
    );
}

/// rtreedoc-9-3.0: rtreeInit declares `+id INT` for `rtree(+id, …)`, and
/// sqlite3_declare_vtab fails with the parser's `near "+": syntax error`.
#[test]
fn rtree_declaration_syntax_error() {
    check(
        "rtreedoc-9-3.0",
        r#"
CREATE VIRTUAL TABLE rrr USING rtree(+id, extra, x1, x2);
CREATE VIRTUAL TABLE rrr USING rtree(id, +extra, x1, x2);
CREATE VIRTUAL TABLE rrr USING rtree(id, x1, x2, +"a b", +[c]);
CREATE VIRTUAL TABLE r2 USING rtree(id, x1, x2, +select);
CREATE VIRTUAL TABLE r3 USING rtree("id", "x1", x2);
CREATE VIRTUAL TABLE r4 USING rtree(id, x1, x2, x3);
CREATE VIRTUAL TABLE r5 USING rtree_i32(+id, x1, x2);
SELECT name FROM sqlite_master;
"#,
    );
}

/// windowC-2.0 / 2.1: in a UTF-16 database the text of a blob is its bytes
/// read as UTF-16 (`sqlite3_value_text`), for group_concat / string_agg
/// values and separators, as an aggregate and as a window function.
#[test]
fn group_concat_blob_text_in_utf16_database() {
    for enc in ["UTF16le", "UTF16be"] {
        check(
            "windowC-2.0",
            &format!(
                r#"
PRAGMA encoding={enc};
CREATE TABLE t(x);
SELECT CAST(x'5585d090' AS TEXT), group_concat(x'5585d090', ','), length(CAST(x'5585d090' AS TEXT));
WITH separator(x) AS (VALUES(',a,'),(',bc,')),
     value(y) AS (VALUES(1),(x'5585d09013455178cd11ce4a'))
SELECT group_concat(y,x) OVER (ORDER BY x ROWS BETWEEN 1 PRECEDING AND 1 PRECEDING)
FROM separator, value;
SELECT group_concat(y,x) FROM (SELECT ',a,' AS x), (SELECT 1 AS y UNION ALL SELECT x'5585d09013455178cd11ce4a');
SELECT string_agg(x'5585', x'5585'), group_concat(y) FROM (SELECT x'5585' AS y UNION ALL SELECT x'0055');
SELECT group_concat(y, x'2c00') OVER (ORDER BY rowid ROWS BETWEEN 1 PRECEDING AND CURRENT ROW)
FROM (SELECT 1 AS rowid, x'5585' AS y UNION ALL SELECT 2, x'6100' UNION ALL SELECT 3, 'z');
"#
            ),
        );
    }
}

/// in7-6.1 / 6.3.5 / 6.4.5: a vector IN whose subquery is a min()/max()
/// query (or has a LIMIT) is not split into per-field index terms: its bare
/// columns belong to the min/max row.
#[test]
fn vector_in_min_max_subquery_is_not_sliced() {
    check(
        "in7-6.1",
        r#"
CREATE TABLE t0(c1 INTEGER NOT NULL, UNIQUE(c1));
INSERT INTO t0(c1) VALUES (5), (-1);
CREATE TABLE t2(c2 INTEGER NOT NULL, UNIQUE(c2));
INSERT INTO t2(c2) VALUES (5), (-1);
SELECT c2, min(c2) FROM t2;
SELECT c1 FROM t0 WHERE (((c1),(c1)) IN (SELECT c2, min(c2) FROM t2));
EXPLAIN QUERY PLAN SELECT c1 FROM t0 WHERE (((c1),(c1)) IN (SELECT c2, min(c2) FROM t2));
CREATE TABLE t1(a, b);
INSERT INTO t1 VALUES(2, 'two'),(1, 'one'),(4, 'four'),(3, 'three');
CREATE TABLE t3(x);
INSERT INTO t3 VALUES(1), (2), (3);
CREATE INDEX i1 ON t1(a);
EXPLAIN QUERY PLAN SELECT * FROM t1 WHERE (a, b) IN (SELECT count(*), 'three' FROM t3);
EXPLAIN QUERY PLAN SELECT * FROM t1 WHERE (a, b) IN (SELECT min(x), 'one' FROM t3);
SELECT * FROM t1 WHERE (a, b) IN (SELECT min(x), 'one' FROM t3);
EXPLAIN QUERY PLAN SELECT * FROM t1 WHERE (a, b) IN (SELECT x, 'one' FROM t3 LIMIT 2);
SELECT * FROM t1 WHERE (a, b) IN (SELECT x, 'one' FROM t3 LIMIT 2);
DROP INDEX i1;
CREATE INDEX i1 ON t1(b);
EXPLAIN QUERY PLAN SELECT * FROM t1 WHERE (a, b) IN (SELECT min(x), 'one' FROM t3);
SELECT * FROM t1 WHERE (a, b) IN (SELECT max(x), 'three' FROM t3);
"#,
    );
}

/// `RETURNING t.*` is rejected by isAsteriskTerm when the RETURNING trigger
/// is coded: after the statement's own table and WHERE errors, replacing
/// the errors of the RETURNING list's sqlite3SelectPrep.
#[test]
fn returning_table_wildcard_error_order() {
    check(
        "returning-table-star",
        r#"
CREATE TABLE t1(a INTEGER PRIMARY KEY, b TEXT, c);
CREATE TABLE t2(a, b UNIQUE, d);
CREATE VIEW v1 AS SELECT a, b FROM t1;
INSERT INTO t1 VALUES(1,'one',10);
DELETE FROM y . t1 AS x INDEXED BY v1 RETURNING nosuch . *;
DELETE FROM t1 RETURNING nosuch . *;
DELETE FROM t1 RETURNING t1 . *;
DELETE FROM t1 RETURNING nosuch, t1.*;
DELETE FROM t1 WHERE nosuch RETURNING t1.*;
UPDATE t1 SET b=1 RETURNING t1.*;
UPDATE t1 SET nosuch=1 RETURNING t1.*;
INSERT INTO t1 VALUES(2,'a',3) RETURNING t1.*;
INSERT INTO t1(nosuch) VALUES(2) RETURNING t1.*;
INSERT INTO t1 VALUES(2,'a',3) RETURNING max(a), t1.*;
DELETE FROM c . cast AS like RETURNING c . *;
REPLACE INTO generated DEFAULT VALUES RETURNING b . * , rowid;
UPDATE nosuch . c SET t1 = rowid ( * ) FROM t1 . y WHERE ~ EXISTS ( VALUES ( CURRENT_DATE ) ) RETURNING rowid . *;
WITH t1 AS MATERIALIZED ( SELECT DISTINCT * ) INSERT OR FAIL INTO match AS raise ( like ) DEFAULT VALUES RETURNING y . *;
CREATE VIRTUAL TABLE vt USING rtree(id, x1, x2);
DELETE FROM vt RETURNING vt.*;
SELECT * FROM t1;
"#,
    );
}

/// The CLI's SQLITE_ENABLE_UNKNOWN_SQL_FUNCTION: under EXPLAIN an unknown
/// function is no error (coded as `unknown()`), in the schema statements
/// too (`pParse->explain`); the FILTER / OVER misuse checks still apply.
#[test]
fn explain_ddl_unknown_function() {
    check(
        "explain-unknown-function",
        r#"
CREATE TABLE t1(a INTEGER PRIMARY KEY, b TEXT, c);
EXPLAIN DETACH DATABASE b ( );
EXPLAIN DETACH DATABASE c ( * );
EXPLAIN VACUUM INTO c ( );
EXPLAIN ATTACH rows ( * ) FILTER ( WHERE 1 ) AS x;
EXPLAIN VACUUM INTO z ( ) OVER ( ORDER BY CURRENT_DATE NULLS FIRST );
EXPLAIN CREATE INDEX b ON t1 ( ~ b ( ALL ) ASC );
DETACH DATABASE b ( );
VACUUM INTO c ( );
ATTACH rows ( * ) FILTER ( WHERE 1 ) AS x;
CREATE INDEX b ON t1 ( ~ b ( ALL ) ASC );
EXPLAIN CREATE TABLE t2(a DEFAULT (nosuch(1)), b AS (nosuch2(a)), CHECK (nosuch3(b)));
EXPLAIN CREATE VIEW v AS SELECT nosuch(1);
EXPLAIN CREATE TRIGGER r AFTER INSERT ON t1 BEGIN SELECT nosuch(1); END;
EXPLAIN ALTER TABLE t1 ADD COLUMN d DEFAULT (nosuch(1));
EXPLAIN SELECT nosuch(1);
SELECT nosuch(1);
EXPLAIN SELECT nosuch(1) FILTER (WHERE 1);
EXPLAIN SELECT count(*) FROM (SELECT 1) WHERE nosuch(2);
EXPLAIN QUERY PLAN SELECT nosuch(1);
CREATE TABLE t(a);
EXPLAIN CREATE INDEX i ON t(nosuch(a));
EXPLAIN SELECT abs(1,2);
"#,
    );
}

/// resolveExprStep's TK_IS / TK_ISNOT: a bare name on the right is resolved
/// before the left operand (its error comes first).
#[test]
fn is_operator_resolves_right_name_first() {
    check(
        "is-right-first",
        r#"
CREATE TABLE t3(x, y, z);
SELECT "a" IS DISTINCT FROM d ISNULL FROM t3;
SELECT "a" IS DISTINCT FROM d FROM t3;
SELECT "a" IS d FROM t3;
SELECT "a" + d FROM t3;
SELECT d IS "a" FROM t3;SELECT "a" = d ISNULL FROM t3;SELECT "a" IS NOT d FROM t3;
SELECT x IS y COLLATE nocase, x IS NOT nosuch1, nosuch2 IS nosuch3 FROM t3;
SELECT nosuch2 IS (nosuch3) FROM t3;
SELECT nosuch2 IS t3.nosuch3 FROM t3;
SELECT nosuch2 IS NOT true FROM t3;
SELECT x IS y, x IS NOT z, y IS NOT DISTINCT FROM 1 FROM t3;
EXPLAIN SELECT x IS y COLLATE nocase FROM t3 WHERE x IS z;
"#,
    );
}

/// `table %S has no column named …` / `… has N columns but M values were
/// supplied`: `%S` of the INSERT target names its alias, else `db.name`
/// when written qualified.
#[test]
fn insert_target_named_as_written() {
    check(
        "insert-target-%S",
        r#"
CREATE TABLE t1(a INTEGER PRIMARY KEY, b TEXT, c);
CREATE TABLE t2(a, b UNIQUE, d);
INSERT INTO t2 AS a ( z ) DEFAULT VALUES;
REPLACE INTO main.t1 ( z , match ) DEFAULT VALUES;
INSERT INTO main.t1 AS q VALUES(1);
INSERT INTO main.t1 VALUES(1);
INSERT INTO t1 AS q VALUES(1);
INSERT INTO t1 AS q(a,b) VALUES(1);
INSERT INTO t1 AS q(nosuch) VALUES(1) ON CONFLICT DO NOTHING;
CREATE TABLE log(x);
CREATE TRIGGER tr AFTER INSERT ON log BEGIN INSERT INTO t1 AS q(nosuch) VALUES(1); END;
INSERT INTO log VALUES(1);
CREATE TEMP TRIGGER tr2 AFTER INSERT ON log BEGIN INSERT INTO main.t1(nosuch) VALUES(1); END;
INSERT INTO log VALUES(1);
"#,
    );
}

/// sqlite3TwoPartName's `unknown database %T` of VACUUM / REINDEX /
/// ANALYZE names the database as written (quotes kept), at its token.
#[test]
fn unknown_database_as_written() {
    check(
        "unknown-database-%T",
        r#"
VACUUM 's';
VACUUM `c`;
VACUUM [c];
VACUUM "c";
REINDEX 's'.v1;
REINDEX "s".v1;
ANALYZE 's'.v1;
ANALYZE "s".x;
DROP TABLE 's'.x;
VACUUM nosuch;
ANALYZE nosuch.x;
EXPLAIN VACUUM 's';
EXPLAIN REINDEX 's' . v1;
EXPLAIN ANALYZE `x`.y;
VACUUM main;
ANALYZE main.nosuch;
REINDEX main.nosuch;
"#,
    );
}

/// Errors past an `ALTER TABLE … ADD COLUMN`'s type (sqlite3AlterBeginAddColumn
/// runs from the reduction that follows it) and the errors of a CREATE TABLE
/// column list's reductions (`syntax error after column name …`) come after
/// the table / database checks.
#[test]
fn deferred_add_column_errors() {
    check(
        "alter-add-deferred",
        r#"
CREATE TABLE t1(a INTEGER PRIMARY KEY, b TEXT, c);
CREATE VIEW v1 AS SELECT * FROM t1;
EXPLAIN ALTER TABLE b ADD COLUMN c generated q 'it''s' ( - 0.0 , + .5 ) REFERENCES rowid ( c ASC , rowid ASC ) DEFAULT ( 1 );
EXPLAIN ALTER TABLE y . glob ADD COLUMN rowid REFERENCES rows ( a DESC , action DESC , rowid COLLATE '' DESC ) ON UPDATE NO ACTION UNIQUE;
EXPLAIN ALTER TABLE c ADD key CONSTRAINT d DEFAULT - TRUE;
ALTER TABLE nosuch ADD COLUMN x DEFAULT - TRUE;
ALTER TABLE v1 ADD COLUMN x DEFAULT - TRUE;
ALTER TABLE t1 ADD COLUMN x DEFAULT - TRUE;
ALTER TABLE t1 ADD COLUMN b DEFAULT - TRUE;
ALTER TABLE t1 ADD COLUMN d REFERENCES t1(a DESC);
ALTER TABLE nosuch ADD COLUMN d REFERENCES t1(a DESC);
ALTER TABLE nosuch ADD COLUMN d INT(;
ALTER TABLE nosuch ADD COLUMN d INT garbage(;
ALTER TABLE nosuch ADD COLUMN d INT) x;
ALTER TABLE nosuch ADD COLUMN select;
ALTER TABLE nosuch ADD COLUMN d INT x;
ALTER TABLE nosuch ADD COLUMN d INT DEFAULT 1 x;
ALTER TABLE sqlite_master ADD COLUMN d INT DEFAULT 1 x;
ALTER TABLE t1 ADD COLUMN d INT DEFAULT 1 x;
ALTER TABLE t1 ADD COLUMN d
EXPLAIN CREATE TABLE IF NOT EXISTS z . replace ( x , FOREIGN KEY ( temp , t1 , nosuch COLLATE 'x' DESC ) REFERENCES returning ( nothing , x DESC ) ON INSERT RESTRICT ON DELETE CASCADE ) WITHOUT d;
CREATE TABLE z.r(x, FOREIGN KEY(x DESC) REFERENCES t1(a)) WITHOUT d;
CREATE TABLE t1(x, FOREIGN KEY(x DESC) REFERENCES t1(a)) WITHOUT d;
CREATE TABLE IF NOT EXISTS t1(x, FOREIGN KEY(x DESC) REFERENCES t1(a)) WITHOUT d;
CREATE TABLE t9(x, FOREIGN KEY(x DESC) REFERENCES t1(a)) WITHOUT d;
CREATE TABLE t9(x, FOREIGN KEY(x DESC) REFERENCES t1(a));
CREATE TABLE t9(x, FOREIGN KEY(x) REFERENCES t1(a DESC));
"#,
    );
}

/// A table-valued function that names no table is "no such table" only
/// when selectExpander looks it up (never in a CTE nothing reads), and a
/// trigger's `ON 's'.z` names database `s` (the fix check comes first).
#[test]
fn deferred_table_function_lookup() {
    check(
        "tvf-deferred",
        r#"
CREATE TABLE t1(a);
WITH c AS (SELECT * FROM y()) SELECT 1;
WITH c AS (SELECT * FROM nosuch) SELECT 1;
WITH c AS (SELECT * FROM y()) SELECT RAISE(IGNORE);
SELECT 1 FROM t1 WHERE a IN (SELECT * FROM y());
SELECT RAISE(IGNORE) FROM y();
SELECT RAISE(IGNORE) FROM nosuch;
SELECT * FROM current_date();
SELECT 1 UNION SELECT * FROM current_date() WHERE RAISE(IGNORE);
WITH RECURSIVE t3 AS ( SELECT 1 UNION SELECT * FROM current_date ( ) WHERE RAISE ( IGNORE ) ) VALUES ( - RAISE ( IGNORE ) );
SELECT * FROM y(1, nosuchcol);
SELECT * FROM t1, y(t1.a);
SELECT * FROM t1 LEFT JOIN y(t1.a) ON 1;
SELECT * FROM main.y(1);
CREATE TRIGGER r INSTEAD OF UPDATE ON 's'.z BEGIN SELECT 1; END;
CREATE TRIGGER r INSTEAD OF UPDATE ON s.z BEGIN SELECT 1; END;
CREATE TRIGGER r INSTEAD OF UPDATE ON "s".z BEGIN SELECT 1; END;
CREATE TRIGGER r INSTEAD OF UPDATE ON [s].z BEGIN SELECT 1; END;
CREATE TRIGGER r AFTER UPDATE ON 'main'.z BEGIN SELECT 1; END;
CREATE TRIGGER IF NOT EXISTS nosuch INSTEAD OF UPDATE ON 's' . z FOR EACH ROW WHEN 1 BEGIN SELECT 1; END;
"#,
    );
}

/// sqlite3ProcessJoin's "a NATURAL join may not have an ON or USING
/// clause" comes from selectExpander, after the FROM terms are looked up
/// (and never for a CTE nothing reads).
#[test]
fn natural_join_on_checked_after_lookup() {
    check(
        "natural-on-order",
        r#"
CREATE TABLE t1(a);
WITH c AS (SELECT 1 FROM t1 NATURAL JOIN t1 AS x ON 1) SELECT 1;
SELECT 1 FROM nosuch NATURAL JOIN t1 ON 1;
SELECT 1 FROM t1 NATURAL JOIN t1 AS y USING (a);
SELECT 1 FROM z() NATURAL JOIN d ON 1;
SELECT nosuchcol FROM t1 NATURAL JOIN t1 AS y ON 1;
SELECT 1 FROM t1 NATURAL JOIN t1 AS y ON nosuchcol;
"#,
    );
}

/// sqlite3MultiValues: after a row that falls back to UNION ALL, the next
/// row may start a co-routine (on a previous row without affinity), whose
/// width check is raised as that row is reduced.
#[test]
fn multi_values_coroutine_restarts() {
    check(
        "multivalues-restart",
        r#"
CREATE TABLE t1(a, b);
EXPLAIN VALUES ( RAISE ( IGNORE ) ) , ( :a ) , ( ?3 , ?1 ) , ( - CURRENT_TIMESTAMP ) , ( cast ( ORDER BY CURRENT_TIME ) );
VALUES (CAST(1 AS INT)), (2), (3, 4);
VALUES (CAST(1 AS INT)), (2), (3, 4), (5;
VALUES (a), (2), (3, 4);
VALUES (1), (2), (3, 4);
VALUES (1), (b), (3, 4), (6);
VALUES (1), (abs(2)), (3, 4);
VALUES (1, 2), (3), (4, 5);
INSERT INTO t1 VALUES (1, 2), (3), (4, 5);
INSERT INTO t1 VALUES (CAST(1 AS INT), 2), (3, 4), (4, 5, 6);
SELECT * FROM (VALUES (1), (2, 3));
WITH x AS (SELECT 1) VALUES (1), (2, 3);
VALUES (1, 2), (3, 4), (nosuch, 1), (5), (6);
"#,
    );
}

/// selectExpander's "no tables specified" leaves the walk going on, into
/// the compound's arms to the left: a later "no such table" replaces it.
#[test]
fn star_without_tables_error_is_replaced() {
    check(
        "star-no-tables",
        r#"
CREATE TABLE t1(a);
SELECT ALL ?3 , ( CURRENT_TIMESTAMP ) FROM rowid EXCEPT SELECT CURRENT_DATE , * , RAISE ( IGNORE ) AS rowid;
SELECT 1 FROM nosuch UNION SELECT *;
SELECT * UNION SELECT 1 FROM nosuch;
SELECT x.* FROM t1 UNION SELECT 1 FROM nosuch;
SELECT * UNION SELECT a FROM t1;
SELECT *, (SELECT 1 FROM nosuch);
SELECT *, (SELECT nosuchcol FROM t1);
SELECT *, nosuchcol;
SELECT 1 FROM t1 UNION SELECT * , (SELECT * FROM nosuch2);
SELECT v1.* EXCEPT SELECT *;
SELECT * EXCEPT SELECT v1.*;
SELECT v1.* EXCEPT SELECT v2.*;
SELECT 1 FROM n1 EXCEPT SELECT 1 FROM n2;
SELECT v1.* UNION SELECT 1 FROM n2;
SELECT 1 FROM n1 UNION SELECT v2.*;
SELECT v1.*, v2.*;
SELECT 1 FROM n1 UNION SELECT 1 UNION SELECT v2.*;
SELECT 1 FROM n1 UNION SELECT *;
SELECT 1 FROM n1 UNION ALL SELECT v2.*;
SELECT 1 FROM n1 EXCEPT SELECT v2.*;
SELECT v1.* UNION ALL SELECT *;
SELECT 1 FROM n1 UNION SELECT 2 UNION SELECT *;
SELECT 1 FROM n1 UNION ALL SELECT 2 FROM n3 UNION ALL SELECT *;
SELECT x FROM n1 UNION SELECT v2.*;
SELECT 1 FROM n1 UNION SELECT v2.* FROM n5;
SELECT 1 EXISTS (SELECT v1.* EXCEPT SELECT *);
SELECT EXISTS (SELECT v1.* EXCEPT SELECT *);
SELECT c.*, 1 LIMIT 5 LIKE c ESCAPE (SELECT *);
SELECT c.* LIMIT (SELECT 1 FROM nosuch);
SELECT *, (SELECT 1 FROM nosuch);
SELECT * FROM (SELECT v.*) ;
SELECT (SELECT *), (SELECT 1 FROM nn);
SELECT (SELECT v.*), (SELECT *);
SELECT * FROM (SELECT *), nosuch;
SELECT * FROM (SELECT *) AS a, (SELECT * FROM n9);
SELECT 1 FROM t1 WHERE (SELECT *) AND (SELECT 1 FROM n8);
CREATE TABLE t1(a);
SELECT 1 FROM t1 WHERE (SELECT *) AND (SELECT 1 FROM n8);
SELECT 1 FROM t1 WHERE (SELECT *) AND nosuchcol;
SELECT * FROM t1 WHERE a IN (SELECT *);
"#,
    );
}

// --- virtual tables -----------------------------------------------------------

/// fts3near-2.*, fts3near-3.*: `offsets()` of a NEAR query reports only
/// the positions that satisfy the NEAR constraint. FTS3 trims the
/// poslists of a single-token incremental phrase in place, inside the
/// segment's node buffer, so the doclist `offsets()` reloads keeps the
/// edit.
#[test]
fn fts3_near_offsets_are_trimmed() {
    check(
        "fts3near-2/3",
        "CREATE VIRTUAL TABLE t1 USING fts3(content);
         INSERT INTO t1(content) VALUES('A X B C D A B');
         SELECT offsets(t1) FROM t1 WHERE content MATCH 'A NEAR/0 B';
         SELECT offsets(t1) FROM t1 WHERE content MATCH 'B NEAR/0 A';
         SELECT offsets(t1) FROM t1 WHERE content MATCH '\"C D\" NEAR/0 A';
         SELECT offsets(t1) FROM t1 WHERE content MATCH 'A NEAR/0 \"C D\"';
         SELECT snippet(t1) FROM t1 WHERE content MATCH 'A NEAR/0 B';
         CREATE VIRTUAL TABLE t2 USING fts4(content);
         INSERT INTO t2 VALUES('one two three two four six three');
         INSERT INTO t2 VALUES('three one six five three');
         SELECT offsets(t2), matchinfo(t2) FROM t2 WHERE content MATCH 'three NEAR/1 one';
         SELECT offsets(t2) FROM t2 WHERE content MATCH 'three NEAR/0 \"two four\"';
         SELECT offsets(t2) FROM t2 WHERE content MATCH 'one NEAR/1 three OR six';
         BEGIN;
         INSERT INTO t2 VALUES('one three three one');
         SELECT offsets(t2) FROM t2 WHERE content MATCH 'three NEAR/0 one';
         COMMIT;",
    );
}

/// fts3atoken-1.11 / 1.13: a `SQLITE_DIRECTONLY` function in a view or a
/// trigger body is an `unsafe use of …()` (sqlite3ExprFunctionUsable), and
/// so, with `trusted_schema` off, is any function not `SQLITE_INNOCUOUS`.
/// fts3atoken2-1.1.2: `fts3_tokenizer(NAME)` hands out the module pointer
/// (a blob) when NAME is a bound parameter.
#[test]
fn directonly_functions_in_schema_and_fts3_tokenizer() {
    check(
        "fts3atoken-1.11",
        "CREATE VIEW v1(x) AS SELECT fts3_tokenizer('simple') IS NULL;
         SELECT * FROM v1;
         CREATE VIEW v2(x) AS SELECT fts3_tokenizer('tok110', fts3_tokenizer('simple')) IS NULL;
         SELECT * FROM v2;
         CREATE TEMP VIEW v3(x) AS SELECT fts3_tokenizer('simple') IS NULL;
         SELECT * FROM v3;
         CREATE TABLE t110(a,b);
         CREATE TRIGGER r110 AFTER INSERT ON t110 BEGIN
           SELECT fts3_tokenizer('tok110', fts3_tokenizer('simple')) IS NULL;
         END;
         INSERT INTO t110(a,b) VALUES(1,2);
         SELECT * FROM t110;
         .parameter set ?1 'simple'
         SELECT typeof(fts3_tokenizer(?1)), length(fts3_tokenizer(?1)),
                fts3_tokenizer(?1) = fts3_tokenizer(?1);
         SELECT typeof(fts3_tokenizer('simple'));
         .parameter set ?2 'nosuch'
         SELECT fts3_tokenizer(?2);",
    );
}

/// fts3conf-4.3: a virtual table that joins a transaction under an open
/// SAVEPOINT gets an `xSavepoint` for it (sqlite3VtabBegin), so ROLLBACK
/// TO discards the pending terms of the rolled-back rows.
#[test]
fn fts4_rollback_to_savepoint_of_second_table() {
    check(
        "fts3conf-4.3",
        "CREATE VIRTUAL TABLE t01 USING fts4;
         CREATE VIRTUAL TABLE t02 USING fts4;
         INSERT INTO t01 VALUES('1 1 1');
         INSERT INTO t02 VALUES('2 2 2');
         BEGIN;
           SAVEPOINT abc;
             INSERT INTO t01 VALUES('a b c');
             INSERT INTO t02 VALUES('a b c');
           ROLLBACK TO abc;
         COMMIT;
         SELECT * FROM t01 WHERE t01 MATCH 'b';
         INSERT INTO t01(t01) VALUES('integrity-check');
         INSERT INTO t02(t02) VALUES('integrity-check');
         SELECT level, idx, quote(root) FROM t01_segdir;
         SELECT level, idx, quote(root) FROM t02_segdir;
         PRAGMA integrity_check;",
    );
}

/// fts5content-10.*, fts4content-13.1: FTS3/FTS4 and FTS5 prepare their
/// statements with SQLITE_PREPARE_FROM_DDL, so a risky content table is
/// an `unsafe use of virtual table` unless `PRAGMA trusted_schema` is on
/// (which a view of the connection honours too).
#[test]
fn fts_content_statements_are_from_ddl() {
    check(
        "fts5content-10",
        "PRAGMA trusted_schema = on;
         CREATE VIEW v1 AS SELECT rowid, name FROM pragma_table_list;
         CREATE VIRTUAL TABLE ft USING fts5(
           name, content='pragma_table_list', content_rowid='rowid'
         );
         SELECT count(*)>0 FROM v1;
         SELECT count(*)>0 FROM ft;
         PRAGMA trusted_schema = off;
         SELECT * FROM v1;
         SELECT * FROM ft;
         SELECT * FROM ft ORDER BY rowid DESC;
         SELECT * FROM ft WHERE rowid=1;
         PRAGMA trusted_schema = on;
         SELECT count(*)>0 FROM ft;",
    );
    check(
        "fts4content-13.1",
        "PRAGMA trusted_schema = off;
         CREATE VIRTUAL TABLE t1 USING fts4(data, content=sqlite_dbpage);
         INSERT INTO t1(t1) VALUES('rebuild');
         CREATE TABLE src(a INTEGER PRIMARY KEY, b);
         INSERT INTO src VALUES(1, 'one two'), (2, 'two three');
         CREATE VIRTUAL TABLE ft3 USING fts5(b, content='src', content_rowid='a');
         INSERT INTO ft3(ft3) VALUES('rebuild');
         SELECT rowid, b FROM ft3('three');
         CREATE VIRTUAL TABLE ft4 USING fts4(content=src, b);
         INSERT INTO ft4(ft4) VALUES('rebuild');
         SELECT rowid, b FROM ft4 WHERE ft4 MATCH 'two';",
    );
}

/// fts5al-4.4.4: `rank MATCH NULL` fails with the rank-function parse
/// error of an empty (NULL) text.
#[test]
fn fts5_rank_match_null() {
    check(
        "fts5al-4.4.4",
        "CREATE VIRTUAL TABLE t3 USING fts5(x);
         INSERT INTO t3 VALUES('a b c');
         SELECT *, rank FROM t3 WHERE t3 MATCH 'a' AND rank MATCH NULL;
         SELECT *, rank FROM t3 WHERE t3 MATCH 'a' AND rank MATCH 'nosuch(';
         SELECT x FROM t3 WHERE t3 MATCH 'a' AND rank MATCH 'bm25()';",
    );
}

/// A doclist whose last varint runs into the end of its node (a 0x80
/// continuation byte before the terminator): FTS3 reads past the end into
/// the node padding (zeros) rather than failing.
#[test]
fn fts3_poslist_runs_past_node_end() {
    if !sqlite3_355() {
        return;
    }
    let dir = std::env::temp_dir().join(format!("gsql_fts3_pad_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    for (k, root) in [
        "00047465726D0401018100",
        "00047465726D050101818100",
        "00047465726D0401028100",
        "00047465726D04018100",
    ]
    .iter()
    .enumerate()
    {
        let db = dir.join(format!("c{k}.db"));
        let _ = std::fs::remove_file(&db);
        let db = db.to_str().unwrap();
        let s = run(
            "sqlite3",
            &[db],
            &format!(
                ".dbconfig defensive off
                 CREATE VIRTUAL TABLE t USING fts3(a, b);
                 INSERT INTO t VALUES('x', 'term');
                 UPDATE t_segdir SET root = x'{root}';"
            ),
        );
        assert_eq!(s.2, 0, "{s:?}");
        check_args(
            root,
            &[db],
            "SELECT rowid FROM t WHERE t MATCH 'term';
             SELECT rowid FROM t WHERE t MATCH 'b:term';
             SELECT rowid, offsets(t) FROM t WHERE t MATCH 'a:term';
             SELECT rowid FROM t WHERE t MATCH 'term NEAR x';",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// In a UTF-16 database the text of a blob is its bytes read as UTF-16:
/// `||` joins the operands' bytes (an odd trailing byte is dropped), and
/// `replace()`, `trim()` and `printf()` read blob arguments as text.
#[test]
fn utf16_blob_text_in_concat_and_string_functions() {
    for enc in ["UTF-16le", "UTF-16be"] {
        check(
            enc,
            &format!(
                "PRAGMA encoding = '{enc}';
                 CREATE TABLE t(a);
                 INSERT INTO t VALUES(x'6100620063'), (x'0061006200');
                 SELECT 'x' || x'6100620063' || 'y', typeof('x' || x'6100');
                 SELECT x'61006200' || x'63', x'610062' || x'0063', length(x'610062' || 'z');
                 SELECT replace(x'6100620063', 'b', 'Z'), replace('abc', x'6200', x'5a00');
                 SELECT trim(x'2000610020'), ltrim(x'2000610020'), rtrim(x'0020006100'),
                        trim('xax', x'7800');
                 SELECT printf('%s-%d-%q', x'61006200', x'31003200', x'27006100'),
                        format('%s', x'6100');
                 SELECT hex(a || a), replace(a, 'b', 'B'), printf('%s', a) FROM t;
                 SELECT 1 || x'3200', 1.5 || x'', NULL || x'6100';"
            ),
        );
    }
}

/// join-35.1 / join-35.2: 37 nested scalar subqueries under 63 RIGHT JOINs
/// reach SQLite's "too many RIGHT JOINs" before the native-stack guard (in
/// an unoptimized build too), and plain deep subquery nesting works.
#[test]
fn too_many_right_joins_before_the_stack_limit() {
    let mut sql = String::from("SELECT 1 FROM a AS ia1 RIGHT JOIN a AS ib1 ON 1");
    for i in 2..=37 {
        sql = format!("SELECT ({sql}) FROM a AS ia{i} RIGHT JOIN a AS ib{i} ON 1");
    }
    sql = format!("SELECT ({sql}) FROM a AS o0");
    for i in 1..=63 {
        sql.push_str(&format!(" RIGHT JOIN a AS o{i} ON 1"));
    }
    let mut deep = String::from("SELECT x FROM a");
    for _ in 0..40 {
        deep = format!("SELECT ({deep}) FROM a AS q JOIN a AS r ON 1");
    }
    check(
        "join-35.1",
        &format!("CREATE TABLE a(x); INSERT INTO a VALUES(1);\n{sql};\n{deep};\n"),
    );
}

/// fts4content-6.2.2 / 6.2.8: DDL that leaves a virtual table alone keeps
/// its connected instance (SQLite's `VTable` list survives it): the FTS4
/// table still reads its content table's columns as it connected them, so
/// a dropped or reshaped content table makes queries fail with
/// "SQL logic error" rather than reconnecting.
#[test]
fn ddl_keeps_connected_virtual_tables() {
    check(
        "fts4content-6.2",
        "CREATE TABLE t7(one, two);
         CREATE VIRTUAL TABLE ft7 USING fts4(content=t7);
         INSERT INTO t7 VALUES('A B', 'B A');
         INSERT INTO t7 VALUES('C D', 'A A');
         SELECT * FROM ft7;
         DROP TABLE t7;
         SELECT * FROM ft7;
         CREATE TABLE t7(x, y);
         INSERT INTO t7 VALUES('A B', 'B A');
         INSERT INTO t7 VALUES('C D', 'A A');
         SELECT * FROM ft7;
         BEGIN; DROP TABLE t7; CREATE TABLE t7(one, two); COMMIT;
         INSERT INTO t7 VALUES('A B', 'B A');
         SELECT * FROM ft7;
         CREATE TABLE other(z);
         SELECT * FROM ft7;
         DROP TABLE ft7;
         CREATE VIRTUAL TABLE ft7 USING fts4(content=t7);
         SELECT * FROM ft7;",
    );
}

/// fts3snippet2-3.1: `length()` of a text that is not well-formed UTF-8
/// counts a byte from 0x80 up together with the continuation bytes after
/// it, so a stray continuation byte is a character of its own (a snippet
/// of binary garbage was 2 characters short).
#[test]
fn length_of_malformed_utf8_text() {
    check(
        "fts3snippet2-3.1",
        "SELECT length(CAST(x'3c623e843c2f623e05' AS TEXT)),
                length(CAST(x'80bfc3a9ff7f0180' AS TEXT)),
                length(CAST(x'41c3a9a9a942' AS TEXT)),
                length(CAST(x'e282ac41' AS TEXT)),
                length(CAST(x'6162636465666768848061' AS TEXT)),
                length(CAST(x'61626364656667686162636465666768c3' AS TEXT));
         CREATE VIRTUAL TABLE f USING fts3(b);
         INSERT INTO f VALUES(x'056584058005650565');
         SELECT length(snippet(f)), hex(snippet(f)) FROM f WHERE b MATCH x'056584058005650565';",
    );
}

/// Custom column types (`COLFLAG_HASTYPE`): only a type that is, as a
/// whole (quoted at most once around all of it), one of the standard names
/// is a standard type, reported in its canonical spelling; `"int" x` is the
/// custom type `int`, reported as written and refused by a STRICT table.
#[test]
fn custom_column_types() {
    check(
        "custom-type",
        r#"CREATE TABLE t(a "int" x, b int, c "int", d INTEGER, e "x" "y", f [int],
                       g `real`, h "INT" (5), i int(5), j "in""t", k [in"t]);
           PRAGMA table_info(t);
           CREATE VIEW v AS SELECT * FROM t;
           PRAGMA table_info(v);
           CREATE TABLE s(a "int", b "text" x) STRICT;
           CREATE TABLE s1(a "int", b [real]) STRICT;
           PRAGMA table_info(s1);
           INSERT INTO s1 VALUES(1.5, 2);
           CREATE TABLE s4(a INT) STRICT;
           ALTER TABLE s4 ADD COLUMN b "int" x;
           ALTER TABLE s4 ADD COLUMN c "real";
           PRAGMA table_info(s4);
           CREATE TABLE u(a "int" x, b "int");
           INSERT INTO u VALUES('1', '2');
           SELECT typeof(a), typeof(b) FROM u;
           CREATE TABLE u2(a "int" x, b "int");
           INSERT INTO u2 SELECT * FROM u;
           PRAGMA integrity_check;"#,
    );
}

/// A statement that fails with SQLITE_CORRUPT inside a transaction (here a
/// CREATE VIEW whose stored text would not re-parse: "malformed database
/// schema") sets `SQLITE_CorruptRdOnly`: later writes fail, and COMMIT
/// fails and rolls the transaction back; ROLLBACK clears it.
#[test]
fn corrupt_error_in_a_transaction_fails_its_commit() {
    check(
        "view-29-commit",
        "CREATE TABLE t(a);
BEGIN;
INSERT INTO t VALUES(1);
CREATE VIEW IF NOT EXISTS IF AS SELECT null;
SELECT * FROM t;
INSERT INTO t VALUES(2);
CREATE TABLE u(x);
COMMIT;
SELECT * FROM t;
SELECT name FROM sqlite_master;
BEGIN;
INSERT INTO t VALUES(3);
COMMIT;
BEGIN;
CREATE VIEW IF NOT EXISTS IF AS SELECT null;
ROLLBACK;
INSERT INTO t VALUES(4);
SELECT * FROM t;
PRAGMA integrity_check;
",
    );
}
