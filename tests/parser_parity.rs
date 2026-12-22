//! Parser parity with sqlite3's `parse.y`: accept what it accepts, reject
//! what it rejects, with the same message and error offset (the CLI's
//! `^--- error here` caret).
//!
//! Two parts, both differential against the `sqlite3` CLI on `PATH`:
//!
//! - a curated list of statements around the parse.y rules graphitesql
//!   used to get wrong (parenthesized joins, `INSERT … AS alias`, `ATTACH …
//!   AS <expr>`, names written as strings, join-operator words, `LIMIT x, y`
//!   parameter numbering, …), run for real and compared on stdout + stderr;
//! - a grammar-driven sweep: statements generated from a transcription of
//!   parse.y's productions (plus token-level mutations of them, for the
//!   reject side), each prepared with `EXPLAIN` so nothing runs, comparing
//!   the error each CLI reports per statement.
//!
//! The sweep is deterministic (fixed seeds: the default one plus
//! `MORE_SEEDS`). `PARSER_PARITY_N` / `PARSER_PARITY_SEED` (that seed alone)
//! widen it locally; `PARSER_PARITY_VERBOSE=1` prints
//! every divergence; `PARSER_PARITY_BIN` runs the sweep against another
//! graphitesql binary; `PARSER_PARITY_DUMP=<file>` saves the generated
//! script.

#![cfg(feature = "std")]

use std::collections::BTreeMap;
use std::io::Write;
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3").arg("--version").output().is_ok()
}

/// Run `script` through `bin` on a fresh in-memory database; returns
/// (stdout, stderr).
fn run(bin: &str, script: &str) -> (String, String) {
    let mut child = Command::new(bin)
        .arg(":memory:")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let script = script.to_string();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(script.as_bytes());
    });
    let o = child.wait_with_output().unwrap();
    writer.join().unwrap();
    (
        String::from_utf8_lossy(&o.stdout).into_owned(),
        String::from_utf8_lossy(&o.stderr).into_owned(),
    )
}

const GRAPHITE: &str = env!("CARGO_BIN_EXE_graphitesql");

const SCHEMA: &str = "\
CREATE TABLE t1(a INTEGER PRIMARY KEY, b TEXT, c);
CREATE TABLE t2(a, b UNIQUE, d);
CREATE TABLE t3(x, y, z, UNIQUE(x, y));
CREATE INDEX i1 ON t1(b);
CREATE VIEW v1 AS SELECT a, b FROM t1;
INSERT INTO t1 VALUES(1,'one',10),(2,'two',20),(3,'three',NULL);
INSERT INTO t2 VALUES(1,'one',100),(3,'x',300),(4,'four',NULL);
INSERT INTO t3 VALUES(1,2,3),(2,3,4);
";

// ---------------------------------------------------------------------------
// Curated statements: run for real, compare everything.

const CURATED: &[&str] = &[
    // FROM: parenthesized join trees (parse.y `LP seltablist RP`).
    "SELECT * FROM (t1 JOIN t2 USING(a));",
    "SELECT * FROM (t1, t2) WHERE t1.a=t2.a;",
    "SELECT * FROM ((t1 JOIN t2 USING(a)));",
    "SELECT * FROM t3, (t1 JOIN t2 USING(a)) AS s WHERE s.d>100;",
    "SELECT s.* FROM t3, (t1 JOIN t2 USING(a)) AS s;",
    "SELECT t2.* FROM t3, (t1 JOIN t2 USING(a)) AS s;",
    "SELECT * FROM t3 LEFT JOIN (t1 LEFT JOIN t2 USING(a)) AS s ON s.a=t3.x;",
    "SELECT * FROM t1 LEFT JOIN (t2 JOIN t3 ON t2.a=t3.x) USING(a);",
    "SELECT * FROM t1, (t1 JOIN t2 USING(a)) AS s;",
    "SELECT * FROM (t1 JOIN t2) ON 1;",
    "SELECT y.a FROM t2, (t1 AS y);",
    "SELECT t1.a FROM t2, (t1 AS y);",
    "SELECT * FROM (t1) INDEXED BY i1;",
    "SELECT * FROM (SELECT 1) INDEXED BY i1;",
    // `FROM a, b ON …` and ON / USING on the first term.
    "SELECT * FROM t1, t2 ON t1.a=t2.a;",
    "SELECT * FROM t1 ON 1;",
    "SELECT * FROM t1 USING(a);",
    "SELECT * FROM t1, (SELECT 1 AS a) USING(a);",
    // Join-operator words (sqlite3JoinType).
    "SELECT * FROM t1 LEFT foo JOIN t2;",
    "SELECT * FROM t1 LEFT OUTER foo JOIN t2;",
    "SELECT * FROM t1 NATURAL LEFT OUTER JOIN t2;",
    "SELECT * FROM t1 LEFT NATURAL JOIN t2;",
    "SELECT * FROM t1 OUTER JOIN t2;",
    "SELECT * FROM t1 INNER OUTER JOIN t2;",
    "SELECT * FROM t1 NATURAL;",
    "SELECT * FROM t1 CROSS JOIN t2 NATURAL JOIN t3;",
    // INSERT: VALUES as a full select, `AS alias`, the upsert ambiguity.
    "INSERT INTO t3 VALUES(7,8,9),(8,9,10) UNION SELECT 9,9,9; SELECT * FROM t3;",
    "INSERT INTO t3 VALUES(1,1,1) ORDER BY 1;",
    "INSERT INTO t2 AS n VALUES(5,'one',1) ON CONFLICT(b) DO UPDATE SET d=n.d+1; SELECT * FROM t2;",
    "INSERT INTO t2 AS n VALUES(5,'one',1) ON CONFLICT(b) DO UPDATE SET d=t2.d+1;",
    "INSERT INTO t2 AS n VALUES(5,'one',1) RETURNING n.a;",
    "INSERT INTO t2 AS n VALUES(5,'one',1) ON CONFLICT DO NOTHING RETURNING t2.a;",
    "INSERT INTO t2 SELECT * FROM t2 ON CONFLICT DO NOTHING;",
    "INSERT INTO t2 SELECT * FROM t2 WHERE 1 ON CONFLICT DO NOTHING;",
    "INSERT INTO t2 SELECT * FROM t2 JOIN t1 ON CONFLICT DO NOTHING;",
    "INSERT INTO t2 DEFAULT VALUES ON CONFLICT DO NOTHING;",
    "INSERT INTO t2 VALUES(9,'nine',9) ON CONFLICT DO NOTHING ON CONFLICT DO NOTHING;",
    "INSERT INTO t3 VALUES(1,2,0) ON CONFLICT(x,y) DO UPDATE SET (z, x) = (z+1, x); SELECT * FROM t3;",
    "INSERT OR foo INTO t1 VALUES(1);",
    // ATTACH / DETACH take expressions; ANALYZE / names take strings.
    "ATTACH ':memory:' AS 'a'||'b'; SELECT name FROM pragma_database_list;",
    "ATTACH ':memory:' AS aux KEY 'k'; DETACH 'aux'; SELECT name FROM pragma_database_list;",
    "ATTACH ':memory:' AS 1+1; DETACH 2; SELECT name FROM pragma_database_list;",
    "ATTACH ':memory:' AS x.y;",
    "DETACH DATABASE 'nope';",
    "ANALYZE 'main';",
    "ANALYZE 'main'.'t1'; SELECT tbl FROM sqlite_stat1;",
    "CREATE TABLE 'q'('a' INT, b); INSERT INTO 'q'('a') VALUES(1); SELECT * FROM 'q';",
    "SELECT 't1'.a FROM t1 WHERE t1.'b'='one';",
    "UPDATE 't1' SET 'c'=0 WHERE a=1; SELECT * FROM t1;",
    "PRAGMA 'table_info'('t1');",
    "SAVEPOINT 'x'; RELEASE 'x';",
    "WITH 'c'(x) AS (SELECT 1) SELECT * FROM c;",
    "CREATE TABLE f(a, FOREIGN KEY(a) REFERENCES 't1'('a'));",
    "CREATE TABLE g(a CONSTRAINT 'c' PRIMARY KEY);",
    "SELECT count(*) OVER 'w' FROM t1 WINDOW 'w' AS ();",
    // JOIN_KW words are names (`idj`), but not aliases or collations (`ids`).
    "SELECT left FROM (SELECT 1 AS left);",
    "SELECT left.a FROM t1 AS left;",
    "SELECT left(1);",
    "SELECT 1 left;",
    "SELECT 1 COLLATE 'nocase';",
    "SELECT 1 COLLATE left;",
    "SELECT CAST(1 AS 'int');",
    "SELECT CAST(1 AS left);",
    "SELECT CAST(1 AS int(abc));",
    "SELECT CAST('7.5' AS decimal(10, 2)), CAST(3 AS text(1,2,3));",
    // ORDER BY terms SQLite never codes; the caret of `- 1`.
    "SELECT 1 ORDER BY 0x10000000000000000;",
    "SELECT 1 ORDER BY - 1;",
    "SELECT 1 ORDER BY -  2;",
    // Errors SQLite's parse actions raise before the rest of the statement
    // parses (sqlite3StartTable, sqlite3BeginTrigger).
    "CREATE TABLE nosuch.x(a select);",
    "CREATE TABLE t1(a select);",
    "CREATE TABLE IF NOT EXISTS t1(a select);",
    "CREATE TRIGGER tr AFTER INSERT ON nosuch BEGIN SELECT 1 x y; END;",
    "CREATE TRIGGER tr AFTER INSERT ON t1 BEGIN SELECT 1 x y; END;",
    "CREATE TRIGGER tr AFTER INSERT ON t1 BEGIN SELECT count(*) OVER (PARTITION BY ?) FROM t1; END;",
    "CREATE TRIGGER tr AFTER INSERT ON t1 BEGIN SELECT count(*) OVER w FROM t1 WINDOW w AS (ORDER BY ?1); END;",
    "CREATE TABLE u(a INTEGER, b, PRIMARY KEY(a AUTOINCREMENT)); INSERT INTO u(b) VALUES(1); SELECT * FROM sqlite_sequence;",
    "CREATE TABLE u(a, b, UNIQUE(b, substr(a,1,5)));",
    "CREATE TABLE u(a INT GENERATED ALWAYS AS (1), b TEXT GENERATED ALWAYS, c GENERATED AS (2)); SELECT name, type FROM pragma_table_info('u');",
    "CREATE VIEW v(x, y DESC) AS SELECT 1, 2;",
    "SELECT 1 BETWEEN 0 AND 2<=(SELECT 1), 5 BETWEEN 0 AND 2<=(SELECT 1), 2 BETWEEN 1 OR 0 AND 3;",
    "SELECT * FROM t1 JOIN (t2 JOIN t3 ON t2.b=t3.x) ON t1.a=t2.a;",
    // Upsert conflict targets are a sortlist: expressions and COLLATE.
    "CREATE UNIQUE INDEX tl ON t3(lower(z)); INSERT INTO t3 VALUES(5,5,'Q'),(6,6,'q') ON CONFLICT(lower(z)) DO UPDATE SET x=x+100; SELECT * FROM t3;",
    "INSERT INTO t2 VALUES(7,'ONE',7) ON CONFLICT(b COLLATE nocase) DO NOTHING;",
    "INSERT INTO t2 VALUES(7,'one',7) ON CONFLICT(b COLLATE binary DESC) DO UPDATE SET d=-1; SELECT * FROM t2;",
    // `x IN ()` folds away `x` (no resolution, no rename).
    "SELECT nosuch IN (), nosuch NOT IN () FROM t1;",
    "CREATE TABLE u(b); CREATE VIEW vu AS SELECT * FROM u WHERE b IN (); ALTER TABLE u RENAME b TO c; SELECT sql FROM sqlite_schema WHERE name='vu';",
    // SQLite 3.55's ALTER TABLE constraint edits.
    "CREATE TABLE c(a NOT NULL, b, CONSTRAINT k CHECK(b>0)); ALTER TABLE c ALTER a DROP NOT NULL; ALTER TABLE c DROP CONSTRAINT k; INSERT INTO c VALUES(NULL,-1); SELECT sql FROM sqlite_schema WHERE name='c';",
    "CREATE TABLE c(a, b); INSERT INTO c VALUES(1,NULL); ALTER TABLE c ALTER b SET NOT NULL;",
    "CREATE TABLE c(a, b); ALTER TABLE c ALTER COLUMN b SET NOT NULL ON CONFLICT IGNORE; ALTER TABLE c ADD CONSTRAINT q CHECK(a<10); SELECT sql FROM sqlite_schema WHERE name='c'; INSERT INTO c VALUES(11, 1);",
    "CREATE TABLE c(a, b, CONSTRAINT q UNIQUE(a)); ALTER TABLE c DROP CONSTRAINT q;",
    "CREATE TABLE c(a); ALTER TABLE c DROP CONSTRAINT nope;",
    "ALTER TABLE v1 ALTER a SET NOT NULL;",
    // sqlite3BeginTrigger: a TEMP trigger's name may not be qualified (any
    // qualifier, ahead of the table lookup and the body); otherwise the
    // database is checked before the `ON db.t` qualifier.
    "CREATE TEMP TRIGGER y.t1 BEFORE UPDATE ON nosuch BEGIN DELETE FROM x; END;",
    "CREATE TEMP TRIGGER temp.t1 BEFORE UPDATE ON t1 BEGIN SELECT 1 x y; END;",
    "CREATE TRIGGER c.r INSTEAD OF UPDATE ON rowid.nosuch BEGIN DELETE FROM a; END;",
    "CREATE TRIGGER `c` AFTER UPDATE ON t3.t1 BEGIN SELECT 1 x y; END;",
    "CREATE TRIGGER main.c AFTER UPDATE ON main.t1 BEGIN SELECT 1; END; SELECT name FROM sqlite_schema WHERE type='trigger';",
    // sqlite3AddColumn dequotes the type text (`'x' (5)` is `x`).
    "CREATE TABLE c(n 'x' ( 1.5 ), m \"my type\" x, o 'integer', p '', q [a b], r \"a\"\"b\" (1), u 'int', v \"TEXT\"); SELECT name, type FROM pragma_table_info('c'); INSERT INTO c VALUES(1,1,1,1,1,1,1,1); SELECT typeof(n), typeof(m), typeof(o), typeof(u), typeof(v) FROM c;",
    "CREATE TABLE c(n '' ( 1.5 )) STRICT;",
    "CREATE TABLE c(n 'x' ( 1.5 )) STRICT;",
    // PRIMARY KEY / UNIQUE sortlists keep their COLLATE for the implied index.
    "CREATE TABLE x(a, b, PRIMARY KEY(a COLLATE nocase)); INSERT INTO x VALUES('A',1); INSERT INTO x VALUES('a',2);",
    "CREATE TABLE x(a, b, UNIQUE(a COLLATE nocase)); INSERT INTO x VALUES('A',1); INSERT INTO x VALUES('a',2);",
    "CREATE TABLE x(a, b, PRIMARY KEY(a COLLATE nocase, b COLLATE rtrim DESC)) WITHOUT ROWID; INSERT INTO x VALUES('A','b'); INSERT INTO x VALUES('a','b  '); SELECT * FROM pragma_index_xinfo('sqlite_autoindex_x_1');",
    "CREATE TABLE x(a COLLATE rtrim, b, UNIQUE(a), UNIQUE(a COLLATE binary)); SELECT * FROM pragma_index_list('x'); SELECT * FROM pragma_index_xinfo('sqlite_autoindex_x_2');",
    "CREATE TABLE x(a, b, UNIQUE(a COLLATE nocase)); INSERT INTO x VALUES('A',1),('b',2); SELECT * FROM x WHERE a='a' COLLATE nocase; PRAGMA integrity_check;",
    "CREATE TABLE x(a, b, UNIQUE(b, a COLLATE nosuch));",
    "CREATE TABLE x(a INTEGER, b, PRIMARY KEY(a COLLATE nosuch));",
    // A trigger body's "hex literal too big" is raised when it fires
    // (triggerG.test 300/310), not by CREATE TRIGGER.
    "CREATE TABLE t4(x); CREATE TRIGGER tr4 AFTER INSERT ON t4 BEGIN SELECT 0x2147483648e0e0099 AS y WHERE y; END; SELECT 'created'; INSERT INTO t4 VALUES(1);",
    "CREATE TABLE t4(x); CREATE TRIGGER tr4 AFTER INSERT ON t4 BEGIN SELECT -0x8000000000000000; END; SELECT 'created'; INSERT INTO t4 VALUES(1);",
    "CREATE TABLE t4(x); CREATE TRIGGER tr4 AFTER INSERT ON nosuch BEGIN SELECT 0x18000000000000000; END;",
    "CREATE TABLE x(a); CREATE TABLE y(b); CREATE TRIGGER r AFTER INSERT ON x BEGIN INSERT INTO y VALUES(0x10, -0x8000000000000000, 0xffffffffffffffff); END; INSERT INTO x VALUES(1);",
    "CREATE TABLE x(a); CREATE TABLE y(b); CREATE TRIGGER r AFTER INSERT ON x BEGIN INSERT INTO y VALUES(0x10 + 0x7fffffffffffffff); END; INSERT INTO x VALUES(1); SELECT * FROM y;",
    // The reductions one token triggers: the last error wins (the JOIN
    // check after `?0`), unless the erroring action built no expression.
    "SELECT 1 FROM (SELECT 1) ON ?0 HAVING 1;",
    "SELECT 1 FROM t1 ON #1 WHERE 1;",
    "SELECT 1 FROM t1 USING (a) WHERE ?0;",
    // An unterminated CREATE TABLE / TRIGGER: sqlite3StartTable /
    // sqlite3BeginTrigger run before "incomplete input".
    "CREATE TABLE nosuch.x(a",
    "CREATE TABLE t1(a",
    "CREATE TRIGGER nosuch.x AFTER INSERT ON t1 BEGIN SELECT 1;",
    "CREATE TRIGGER x AFTER INSERT ON nosuch BEGIN SELECT (1",
    "CREATE TRIGGER x AFTER INSERT ON t1 BEGIN SELECT 1;",
    "CREATE TRIGGER x AFTER INSERT ON nosuch BEGIN",
    // sqlite3AddPrimaryKey's AUTOINCREMENT check comes before
    // sqlite3CreateIndex's (which it then does not call).
    "CREATE TABLE k(v, PRIMARY KEY(CURRENT_TIME ASC AUTOINCREMENT));",
    "CREATE TABLE k(v, PRIMARY KEY(CURRENT_TIME ASC NULLS FIRST AUTOINCREMENT));",
    "CREATE TABLE k(v INTEGER, PRIMARY KEY(v NULLS FIRST AUTOINCREMENT));",
    "CREATE TABLE k(v INTEGER, w, PRIMARY KEY(v, w+1 AUTOINCREMENT));",
    "CREATE TABLE k(v INTEGER, w, PRIMARY KEY(v COLLATE nocase AUTOINCREMENT), UNIQUE(w COLLATE nocase)); INSERT INTO k VALUES(1,'a'),(2,'A');",
    // CREATE INDEX: sqlite3HasExplicitNulls before the schema checks.
    "CREATE INDEX nosuch.x1 ON t1(a NULLS LAST);",
    "CREATE INDEX x1 ON nosuch(a, b NULLS FIRST);",
    "CREATE INDEX x1 ON t1(a, b NULLS LAST) WHERE ?0;",
    // `GLOB … ESCAPE` calls the function named as written.
    "SELECT 1 GlOb 2 ESCAPE 3;",
    "SELECT 1 NOT GlOb 2 ESCAPE 3;",
    "SELECT 'abc' GLOB 'a*', 'abc' NOT GLOB 'a*', 1 GLOB 1 AND 2;",
    // Trailing tokens after CREATE TABLE come after sqlite3StartTable; one
    // that cannot follow a table option replaces "unknown table option".
    "CREATE TABLE t2 AS SELECT 1 x y;",
    "CREATE TABLE t9 AS SELECT 1 x y;",
    "CREATE TABLE t2(a) x y;",
    "CREATE TABLE t9(a) x y;",
    "CREATE TABLE t9(a) x, y z;",
    "CREATE TABLE t9(a) WITHOUT x y;",
    // sqlite3CreateView checks for parameters first, from the reduction
    // at the end of the statement.
    "CREATE VIEW over AS SELECT ?1 WINDOW w AS (), t3 AS (t3);",
    "CREATE TEMP VIEW main.over AS SELECT :a;",
    "CREATE VIEW nosuch.over AS SELECT :a;",
    "CREATE VIEW vv AS SELECT 1 FROM t1 ON ?1;",
    // sqlite3MultiValues checks a co-routine row's width when the row is
    // reduced, before the rest of the statement parses.
    "VALUES (1), (2, 3) EXCEPT VALUES (;",
    "VALUES (1), (2, 3), (?0);",
    "VALUES (CAST(1 AS INT)), (2, 3) x;",
    "VALUES (1), (a, 3) x;",
    "VALUES (1), (2 COLLATE nocase), (3, 4) x;",
    "WITH c AS (SELECT 1) VALUES (1), (2, 3) x;",
    "INSERT INTO t1 VALUES (1, 2, 3), (4, 5) x;",
    "CREATE TRIGGER tr AFTER INSERT ON t1 BEGIN INSERT INTO t2 VALUES (1,2,3),(4,5) x; END;",
    "VALUES (?1), (CURRENT_TIME, :a), (- CURRENT_TIMESTAMP OVER);",
    // The shell ends a statement at a `;` that sqlite3_complete accepts:
    // BEGIN is a name outside CREATE TRIGGER (a %fallback keyword).
    "CREATE TABLE BEGIN(BEGIN); INSERT INTO BEGIN VALUES(1); SELECT BEGIN FROM BEGIN;",
    "SAVEPOINT BEGIN; RELEASE BEGIN; SELECT 1;",
    "CREATE TABLE \"a;b\"(x); SELECT name FROM sqlite_schema WHERE name LIKE 'a%';",
    "CREATE TRIGGER r AFTER INSERT ON t1 BEGIN SELECT CASE WHEN 1 THEN 2 END; INSERT INTO t2 VALUES(1,2,3); END; INSERT INTO t1 VALUES(9,'x',1); SELECT * FROM t2;",
    "BEGIN; SELECT 1; END; SELECT CASE 1 WHEN 1 THEN 'end' END; SELECT 'x;y';",
    // WINDOW followed by `name AS` is the keyword (analyzeWindowKeyword),
    // never a name or an operand.
    "WITH WINDOW b AS (SELECT 1) SELECT 1;",
    "SELECT * FROM t3, t1 AS WINDOW a AS ( );",
    "SELECT WINDOW t3 AS ( );",
    "WITH window AS (SELECT 1) SELECT * FROM window;",
    "SELECT over, filter FROM (SELECT 1 AS over, 2 AS filter);",
    // A trigger step that fails to parse: the errors its reductions raise
    // never happen, while a recorded syntax error (or `tridxby`'s) ahead of
    // the failure is where SQLite stopped.
    "CREATE TEMP TRIGGER z AFTER UPDATE ON t3 BEGIN INSERT INTO y(d) SELECT 1 RETURNING join(); END;",
    "CREATE TRIGGER z AFTER UPDATE ON t3 BEGIN INSERT INTO t2 VALUES(1,2,3) RETURNING 1 x y; END;",
    "CREATE TRIGGER z AFTER UPDATE ON t3 BEGIN INSERT INTO main.t2 VALUES(1,2,3) x; END;",
    "CREATE TRIGGER z AFTER UPDATE ON t3 BEGIN UPDATE main.t2 SET a=1 x; END;",
    "CREATE TRIGGER z AFTER UPDATE ON t3 BEGIN DELETE FROM t2 RETURNING join(); END;",
    "CREATE TRIGGER z AFTER UPDATE ON t3 BEGIN UPDATE t2 SET a=1 RETURNING 1 x y; END;",
    "CREATE TRIGGER z AFTER UPDATE ON t3 BEGIN DELETE FROM t2 NOT INDEXED WHERE x y; END;",
    "CREATE TRIGGER z AFTER UPDATE ON t3 BEGIN UPDATE t2 INDEXED BY i SET a=1 x y; END;",
    "CREATE TRIGGER z AFTER UPDATE ON t3 BEGIN DELETE FROM t2 NOT INDEXED x; END;",
    // sqlite3AddDefaultValue's error is raised as the DEFAULT is reduced,
    // ahead of a later syntax error.
    "CREATE TEMP TABLE c(t3 'one' DEFAULT x'' DEFAULT (~ $c), l over (- 9223372036854775808, + BY)) z;",
    "CREATE TABLE c(a DEFAULT (b), x y z);",
    "CREATE TABLE c(a DEFAULT (b) x);",
    "CREATE TABLE IF NOT EXISTS t1(a DEFAULT (b));",
    "CREATE TABLE t1(a DEFAULT (b), x y z);",
    "CREATE TABLE c(a DEFAULT (?0), x y z);",
    // `LIMIT x, y` numbers named parameters in source order.
    ".param set :a 1\n.param set ?2 2\nSELECT value FROM generate_series(1,5) LIMIT :a, ?;",
    ".param set :b 1\n.param set :a 2\nSELECT value FROM generate_series(1,9) LIMIT :a, :b;",
    ".param set ?1 3\n.param set :a 1\nSELECT value FROM generate_series(1,9) LIMIT ? OFFSET :a;",
    // The DDL compiler's error offsets are relative to the whole prepared
    // text, a leading `EXPLAIN [QUERY PLAN]` included.
    "EXPLAIN CREATE TABLE IF NOT EXISTS nosuch.x(a);",
    "EXPLAIN QUERY PLAN CREATE TABLE y.c(a);",
    "EXPLAIN CREATE VIRTUAL TABLE t2.q USING t3;",
    "EXPLAIN CREATE VIRTUAL TABLE v1 USING b;",
    "EXPLAIN CREATE TABLE v1(a);",
    "EXPLAIN   CREATE INDEX i1 ON t1(a);",
    "EXPLAIN CREATE TABLE t9(a REFERENCES t1(a, b));",
    "EXPLAIN ALTER TABLE t1 RENAME COLUMN nosuch TO x;",
    "EXPLAIN ALTER TABLE t1 DROP COLUMN nosuch;",
    "EXPLAIN CREATE TRIGGER r1 AFTER INSERT ON t1 BEGIN SELECT 1; END;\nCREATE TRIGGER r1 AFTER INSERT ON t1 BEGIN SELECT 1; END;\nEXPLAIN CREATE TRIGGER r1 AFTER INSERT ON t1 BEGIN SELECT 1; END;",
    // `EXPLAIN ANALYZE temp` lists the program that opens a fresh TEMP.
    "EXPLAIN ANALYZE temp;",
    // "subqueries prohibited" points at a parameter left operand.
    "CREATE INDEX ix ON t1((?3 IS 1 IN (SELECT 1)));",
    "CREATE INDEX ix ON t1((?3 IS b IN (SELECT 1)));",
    "CREATE INDEX ix ON t1((:x COLLATE nocase IN (SELECT 1)));",
    // Vector errors of code generation are recorded and coding goes on: a
    // later RAISE() outside a trigger replaces the message.
    "ATTACH +(1, 2) AS x KEY RAISE(IGNORE);",
    "ATTACH 'f' AS x KEY 1 IN t2 IS RAISE(IGNORE);",
    "SELECT (1, 2), RAISE(IGNORE);",
    "SELECT (1, 2) IN (SELECT 1), 3;",
    // A subquery's expansion error inside a function argument stands.
    "DETACH coalesce(EXISTS(SELECT *), 1);",
    "DETACH RAISE(IGNORE) < EXISTS(SELECT ALL v1.* EXCEPT SELECT *) -> a;",
    // The WHEN clause's DISTINCT-window error is reduced at BEGIN, ahead of
    // sqlite3BeginTrigger's checks.
    "CREATE TRIGGER r9 BEFORE INSERT ON nosuch WHEN count(DISTINCT 1) OVER w BEGIN SELECT 1; END;",
    "CREATE TRIGGER r9 BEFORE INSERT ON t1 WHEN count(DISTINCT 1) OVER w BEGIN SELECT 1; END;",
    "CREATE TRIGGER r9 BEFORE INSERT ON t1 WHEN count(DISTINCT 1) OVER w BEGIN SELECT nosuch; END;",
    // A trigger step's index hint is reduced at the token after it: a
    // RETURNING / ORDER / LIMIT there is a syntax error first.
    "CREATE TRIGGER r9 AFTER INSERT ON t1 BEGIN DELETE FROM t2 NOT INDEXED RETURNING a; END;",
    "CREATE TRIGGER r9 AFTER INSERT ON t1 BEGIN DELETE FROM t2 INDEXED BY i1 RETURNING *; END;",
    "CREATE TRIGGER r9 AFTER INSERT ON t1 BEGIN DELETE FROM t2 NOT INDEXED ORDER BY a; END;",
    "CREATE TRIGGER r9 AFTER INSERT ON t1 BEGIN DELETE FROM t2 NOT INDEXED WHERE a RETURNING a; END;",
    "CREATE TRIGGER r9 AFTER INSERT ON t1 BEGIN UPDATE t2 NOT INDEXED SET a=1 RETURNING a; END;",
    // CREATE VIRTUAL TABLE: sqlite3VtabBeginParse's checks run at the token
    // after the module name, ahead of an error in the arguments.
    "CREATE VIRTUAL TABLE t1 USING do ( on ( 's' ) , if ( begin;",
    "CREATE VIRTUAL TABLE IF NOT EXISTS current_date . c USING t3 ( rows \"a\";",
    "CREATE VIRTUAL TABLE IF NOT EXISTS t1 USING m(a;",
    "CREATE VIRTUAL TABLE t1 USING m(a) x;",
    "CREATE VIRTUAL TABLE t1 USING m x;",
    "CREATE VIRTUAL TABLE x USING fts4(a) x;",
    // selectExpander looks the FROM terms up in order: a missing table
    // outranks a later term's INDEXED BY or table-function call; `IN t()`
    // with no arguments is no table-function call.
    "SELECT * FROM nosuch, t1 INDEXED BY nosuch_idx;",
    "SELECT * FROM nosuch, t1();",
    "WITH c AS (SELECT * FROM t1()) SELECT 1;",
    "SELECT * FROM v1 INDEXED BY i1;",
    "SELECT 1 IN t1();",
    "SELECT nosuch.* FROM t2 WHERE 1 IN t1(1);",
    // An error under NOT NULL does not stop the walk: a later one replaces
    // it. A string qualifier ('t'.c) is where the error lands.
    "SELECT c NOT NULL + a;",
    "SELECT 's' . rowid;",
    // "hex literal too big" is a coding error: resolution errors come first,
    // and a literal never coded (0 AND x, an unused CTE) raises nothing.
    "SELECT 0x1ffffffffffffffff FROM nosuch;",
    "SELECT 1 WHERE 0 AND 0x1ffffffffffffffff;",
    "WITH c AS (SELECT 0x1ffffffffffffffff) SELECT 1;",
    "SELECT -(0x1ffffffffffffffff), 0x2ffffffffffffffff;",
    "CREATE INDEX i9 ON nosuch(a) WHERE 0x1ffffffffffffffff;",
    "EXPLAIN CREATE TRIGGER r9 AFTER INSERT ON t1 WHEN 0x1ffffffffffffffff BEGIN SELECT 1; END;",
    // Coding errors keep coding: the last one wins.
    "SELECT RAISE(IGNORE), (1,2);",
    "SELECT (1,2), RAISE(IGNORE);",
    "INSERT INTO t1 SELECT RAISE(IGNORE);",
    "SELECT 1 FROM t1 WHERE a = (1,2);",
    // RETURNING is coded as a trigger: RAISE() is allowed there.
    "INSERT INTO t2 VALUES(9,9,9) RETURNING RAISE(IGNORE), a;",
    // CREATE TABLE: the parse actions before a syntax error run first,
    // except the one the erroneous token would have reduced.
    "CREATE TABLE x(a, b, a, c ( );",
    "CREATE TABLE x(a COLLATE nosuch DEFAULT ( );",
    "CREATE TABLE x(a, FOREIGN KEY(zz) REFERENCES t1, b c d (;",
    "CREATE TABLE x(a, FOREIGN KEY(a, b DESC) REFERENCES t1, CHECK(#1));",
    "CREATE TABLE c(a DEFAULT (b) x);",
    "CREATE TABLE IF NOT EXISTS t1(a), t2;",
    // A PRIMARY KEY / UNIQUE expression term is resolved before it is
    // refused.
    "CREATE TABLE x(a, UNIQUE(a, ?3));",
    "CREATE TABLE x(a, PRIMARY KEY(random()));",
    "CREATE TABLE x(a, UNIQUE(zz, a+1));",
    "CREATE TABLE x(a, UNIQUE(x.a+1));",
    // Reduce errors: ?0 before BEGIN stops the parse; `ON ~ #1` needs a
    // join; the IN-list reduction checks the row-value sizes.
    "CREATE TRIGGER r9 AFTER DELETE ON nosuch WHEN - ?0 IS NULL BEGIN SELECT 1; END;",
    "CREATE TRIGGER r9 AFTER DELETE ON nosuch WHEN #1 BEGIN SELECT 1; END;",
    "SELECT * FROM t1 ON ~ #1 WHERE 1;",
    "SELECT (1,2) IN ((1,2),(3)) x y;",
    // A trigger step's index hint stops the body parse.
    "CREATE TRIGGER r9 AFTER INSERT ON t1 BEGIN DELETE FROM t2 NOT INDEXED; SELECT #1; END;",
    // CREATE TEMP VIEW's qualified-name check comes at the end.
    "CREATE TEMP VIEW main.v9 AS SELECT 1 AS main.t1;",
    "CREATE TEMP VIEW main.v9 AS SELECT 1 FROM t1 USING (a);",
    // DDL message details.
    "CREATE TEMP TRIGGER r9 INSTEAD OF DELETE ON main.t1 BEGIN SELECT 1; END;",
    "DETACH DATABASE (a);",
    "EXPLAIN VACUUM temp INTO a;",
    // `#N` leaves a NULL expression: the reductions of its trigger token
    // that do not look at it still run, and replace its error.
    "SELECT 1 ORDER BY 1 UNION SELECT #1;",
    "CREATE TEMP TRIGGER main.r9 AFTER INSERT ON t1 WHEN #1 BEGIN SELECT 1; END;",
    "UPDATE t1 SET (a, b) = 1 <= #1;",
    "CREATE VIEW v9 AS SELECT ?1, #1;",
    "CREATE TRIGGER r9 AFTER INSERT ON t1 BEGIN UPDATE main.t2 SET a = #1; END;",
    // CREATE VIEW's checks replace an error of its last token's reductions.
    "CREATE VIEW nosuch.v9 AS SELECT * FROM t1 USING (a);",
    "CREATE VIEW v1 AS SELECT * FROM t1 USING (a);",
    "CREATE VIEW nosuch.v9 AS SELECT 1 + #1;",
    "CREATE VIEW nosuch.v9 AS SELECT 1 ORDER BY 1 UNION SELECT 2;",
    "CREATE VIEW nosuch.v9 AS SELECT 1 FROM t1 WINDOW a AS (b);",
    // Window names are matched as written, quotes included.
    "SELECT count(*) OVER \"w\" FROM t1 WINDOW w AS ();",
    "SELECT count(*) OVER [w] FROM t1 WINDOW [w] AS (), x AS ([w] ORDER BY a);",
    "SELECT count(*) OVER x FROM t1 WINDOW `w` AS (), x AS (\"w\");",
    // IF NOT EXISTS naming an existing table: the new table's parse
    // actions do nothing (UNIQUE's NULLS check comes first).
    "CREATE TABLE IF NOT EXISTS t3 ( d , UNIQUE ( 1 + 1 ) ) z;",
    "CREATE TABLE IF NOT EXISTS t3 ( d , UNIQUE ( (SELECT 1) ) );",
    "CREATE TABLE IF NOT EXISTS t1 ( a b DEFAULT ( ?1 ) , FOREIGN KEY ( a ) nosuch );",
    "CREATE TABLE IF NOT EXISTS t1 ( a , UNIQUE ( a NULLS LAST ) );",
    "CREATE TABLE IF NOT EXISTS t1 ( a , PRIMARY KEY ( a NULLS LAST ) );",
    // VALUES co-routine rows: IS / IS NOT is not constant, `x IN ()` is,
    // and a row value coded there is misused.
    "INSERT INTO t1 VALUES ( ? ) , ( CURRENT_TIME ) , ( 1, 2, 3 IS 4 );",
    "VALUES ( 1, 2 ) , ( ?3 IN ( ) ) , ( ?0 );",
    "VALUES ( ?1 ) , ( ( 1 , 2 ) ) , ( #1 );",
    // After an unknown table option only the start of the first CHECK is
    // resolved.
    "CREATE TABLE q ( b , CHECK ( z COLLATE nocase ) ) a;",
    "CREATE TABLE q ( b , CHECK ( z ) ) a;",
    "CREATE TABLE q ( a , CHECK ( y -> 1 ) ) c;",
    "CREATE TABLE q ( a , CHECK ( abs(y + ?) ) ) c;",
    // Only INDEX may follow CREATE UNIQUE; OVER after `)` is the keyword.
    "CREATE UNIQUE TABLE x(a);",
    "CREATE TABLE x9 ( a ) OVER WITHOUT b;",
    // A call's error does not stop the walk: a later FROM lookup replaces
    // it; the OFFSET is walked with the LIMIT.
    "EXPLAIN DETACH b ( (SELECT * FROM nosuch) ORDER BY 1 );",
    "EXPLAIN DETACH DATABASE b ( DISTINCT EXISTS ( SELECT INDEXED . * ) ORDER BY 1 );",
    "SELECT abs(1,2) + (SELECT 1 FROM t1 WHERE nosuchcol);",
    "EXPLAIN SELECT 1 FROM t1 LIMIT abs(1,2) OFFSET d ( * ) FILTER ( WHERE 1 ) OVER ( );",
    // A partial index's WHERE is resolved first; a term's walk then stops
    // at its first node.
    "CREATE INDEX i9 ON t3 ( x + (SELECT 1) ) WHERE nosuch;",
    "CREATE INDEX i9 ON t3 ( (SELECT 1) ) WHERE nosuch;",
    "CREATE INDEX i9 ON t3 ( x ) WHERE z . main.t1;",
    "CREATE INDEX i9 ON t3 ( x NOT IN ( SELECT 1 ) MATCH CURRENT_TIMESTAMP );",
    "CREATE INDEX i9 ON t3 ( CASE WHEN CURRENT_DATE THEN 1 END IN ( nosuch ) );",
    // Literals and parameters carry their positions.
    "SELECT 9 IS DISTINCT FROM (1,2);",
    "SELECT x'00' IS (1,2);",
    "SELECT ( ?3 ) IS (1,2);",
    "SELECT -9223372036854775808 IS (1,2);",
    // A trigger named BEGIN on a table qualified by END.
    "CREATE TEMP TRIGGER begin INSTEAD OF DELETE ON end . t3 BEGIN SELECT 1; END;",
    // Only CREATE TABLE … AS codes a literal (and not after a syntax error).
    "CREATE TABLE c9 ( a , CHECK ( 0x1ffffffffffffffff ) );",
    "CREATE TEMP TABLE c9 ( a , CHECK ( 0x1ffffffffffffffff ) ON * ABORT );",
    "CREATE TABLE c9 AS SELECT 0x1ffffffffffffffff LIMIT 1 NOT;",
    "CREATE TABLE c9 AS SELECT 0x1ffffffffffffffff;",
    // A missing collation is a sqlite3ErrorMsg that coding goes on after:
    // a later error replaces it, a pParse->nErr check stops the rest.
    "EXPLAIN SELECT DISTINCT 1 COLLATE '' -> 2 FROM t2 GROUP BY RAISE(IGNORE) COLLATE 'one';",
    "EXPLAIN DETACH 1 IS 2 COLLATE true NOT NULL -> (1, 2);",
    "EXPLAIN VALUES ( 1 COLLATE 'x' NOT BETWEEN 2 AND - RAISE ( IGNORE ) );",
    "SELECT 1 COLLATE nosuch = 2, (1, 2);",
    // A row value coded by the False-WHERE-Term-Bypass stops WhereBegin.
    "EXPLAIN SELECT RAISE(ABORT, 1) FROM t1 WHERE (RAISE(IGNORE), 1);",
    "EXPLAIN SELECT RAISE(ABORT, 1) FROM t1 WHERE (1, ?);",
    // LIKE / GLOB / MATCH / `->` are calls at their operator token.
    "SELECT 1 NOT GLOB 2 GLOB 3 ESCAPE 4;",
    "SELECT abs(1) NOT GLOB 2 GLOB 3 ESCAPE 4;",
    "SELECT 1 LIKE 2 IS (1,2), 1 -> 2 IS (1,2);",
    "SELECT 1 NOT GLOB 2 IS (1,2);",
    "SELECT 1 MATCH 2 IS (1,2);",
    // `x IN (SELECT …)` in an index is reported at its left operand's
    // leftmost token that has a position.
    "CREATE INDEX i9 ON t2 ( abs(a) IN (SELECT 2) );",
    "CREATE INDEX i9 ON t2 ( x(*) NOT IN (SELECT 2) );",
    "CREATE INDEX i9 ON t2 ( CURRENT_TIME IN (SELECT 2) );",
    "CREATE INDEX i9 ON t2 ( -5 IN (SELECT 2) );",
    "CREATE INDEX i9 ON t2 ( CAST(?2 AS int) IN (SELECT 2) );",
    "CREATE INDEX i9 ON t2 ( a LIKE 'x' IN (SELECT 2) );",
    "CREATE INDEX i9 ON t2 ( 1 NOT NULL IN (SELECT 2) );",
    // A call in a PRIMARY KEY / UNIQUE term of a table outside TEMP has no
    // position (NC_FromDDL).
    "CREATE TABLE y ( a, UNIQUE ( d ( * ) FILTER ( WHERE ?3 ) ) );",
    "CREATE TABLE y ( a, PRIMARY KEY ( max(a) ) );",
    "CREATE TEMP TABLE y ( a, UNIQUE ( abs(a,2) ) );",
    "CREATE TABLE y ( a, UNIQUE ( abs(nosuch) ) );",
    // A misused row value is reported at the qualifier of `tbl.col`.
    "SELECT t1.a IS (1,2) FROM t1;",
    "SELECT main.t1.a IS (1,2) FROM t1;",
    "ATTACH + b . first . c IS ( 1 , 2 ) AS x;",
    // A nested statement opens TEMP even under EXPLAIN.
    "EXPLAIN ALTER TABLE t2 RENAME TO c;\nEXPLAIN PRAGMA temp.c(-2.);\nSELECT name FROM pragma_database_list;",
    "EXPLAIN ALTER TABLE t2 RENAME COLUMN d TO e;\nEXPLAIN PRAGMA temp.c = DEFAULT;\nCREATE TEMP TABLE x(a);\nINSERT INTO x VALUES(1);\nSELECT * FROM temp.x;\nPRAGMA temp.integrity_check;",
    "EXPLAIN CREATE TEMP TABLE x(a);\nEXPLAIN PRAGMA temp.c(1);\nSELECT name FROM pragma_database_list;",
    // A message-less error keeps the previous failed prepare's offset.
    "EXPLAIN VACUUM rowid;\nEXPLAIN PRAGMA temp.d = DEFAULT;\nEXPLAIN PRAGMA temp.d = DEFAULT;",
    "SELECT abs(1,2);\nSELECT 1;\nEXPLAIN PRAGMA temp.d = DEFAULT;",
];

#[test]
fn curated_statements_match_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 not on PATH; skipping");
        return;
    }
    let mut bad = Vec::new();
    for stmt in CURATED {
        let script = format!("{SCHEMA}{stmt}\n");
        let o = run("sqlite3", &script);
        let g = run(GRAPHITE, &script);
        if o != g {
            bad.push(format!(
                "{stmt}\n  sqlite3:     {:?}\n  graphitesql: {:?}",
                o.0 + &o.1,
                g.0 + &g.1
            ));
        }
    }
    assert!(
        bad.is_empty(),
        "{} divergences:\n{}",
        bad.len(),
        bad.join("\n")
    );
}

// ---------------------------------------------------------------------------
// The grammar sweep.

/// A transcription of parse.y's productions (SQLite 3.55.0), weighted by
/// repeating alternatives. Lowercase words are nonterminals; everything else
/// is a terminal. Special terminals: `NAME` (an identifier, sometimes a
/// fallback keyword, a quoted name or a string), `TBL` / `COL` (names from
/// the schema), `INT`, `FLT`, `STR`, `BLOB`, `VAR`. `_` is the empty
/// alternative.
const GRAMMAR: &str = r#"
cmd := select | select | select | select | insert | insert | update | delete | create_table | create_index | create_view | create_trigger | drop | alter | pragma | trans | attach | analyze | vacuum | reindex | create_vtab
trans := BEGIN transtype trans_opt | COMMIT trans_opt | END trans_opt | ROLLBACK trans_opt | SAVEPOINT nm | RELEASE savepoint_opt nm | ROLLBACK trans_opt TO savepoint_opt nm
trans_opt := _ | TRANSACTION | TRANSACTION nm
transtype := _ | DEFERRED | IMMEDIATE | EXCLUSIVE
savepoint_opt := _ | SAVEPOINT
create_table := CREATE temp TABLE ifnotexists nm dbnm create_table_args
temp := _ | _ | TEMP | TEMPORARY
ifnotexists := _ | _ | IF NOT EXISTS
create_table_args := ( columnlist conslist_opt ) table_option_set | ( columnlist conslist_opt ) table_option_set | AS select
table_option_set := _ | _ | table_option | table_option_set , table_option
table_option := WITHOUT nm | WITHOUT ROWID | STRICT | nm
columnlist := columnname carglist | columnname carglist | columnlist , columnname carglist
columnname := nm typetoken
typetoken := _ | typename | typename ( signed ) | typename ( signed , signed )
typename := ids | ids | typename ids
signed := plus_num | minus_num
plus_num := + number | number
minus_num := - number
number := INT | FLT
carglist := _ | _ | carglist ccons
ccons := CONSTRAINT nm | DEFAULT term | DEFAULT ( expr ) | DEFAULT + term | DEFAULT - term | DEFAULT id | NULL onconf | NOT NULL onconf | PRIMARY KEY sortorder onconf autoinc | UNIQUE onconf | CHECK ( expr ) | REFERENCES nm eidlist_opt refargs | defer_subclause | COLLATE ids | GENERATED ALWAYS AS generated | AS generated
generated := ( expr ) | ( expr ) STORED | ( expr ) VIRTUAL
autoinc := _ | AUTOINCREMENT
refargs := _ | refargs refarg
refarg := MATCH nm | ON INSERT refact | ON DELETE refact | ON UPDATE refact
refact := SET NULL | SET DEFAULT | CASCADE | RESTRICT | NO ACTION
defer_subclause := NOT DEFERRABLE init_deferred_pred_opt | DEFERRABLE init_deferred_pred_opt
init_deferred_pred_opt := _ | INITIALLY DEFERRED | INITIALLY IMMEDIATE
conslist_opt := _ | _ | , conslist
conslist := tcons | conslist tconscomma tcons
tconscomma := , | _
tcons := CONSTRAINT nm | PRIMARY KEY ( sortlist autoinc ) onconf | UNIQUE ( sortlist ) onconf | CHECK ( expr ) onconf | FOREIGN KEY ( eidlist ) REFERENCES nm eidlist_opt refargs defer_subclause_opt
defer_subclause_opt := _ | defer_subclause
onconf := _ | _ | ON CONFLICT resolvetype
orconf := _ | _ | OR resolvetype
resolvetype := ROLLBACK | ABORT | FAIL | IGNORE | REPLACE
drop := DROP TABLE ifexists fullname | DROP VIEW ifexists fullname | DROP INDEX ifexists fullname | DROP TRIGGER ifexists fullname
ifexists := _ | IF EXISTS
create_view := CREATE temp VIEW ifnotexists nm dbnm eidlist_opt AS select
select := selectnowith | selectnowith | selectnowith | WITH wqlist selectnowith | WITH RECURSIVE wqlist selectnowith
selectnowith := oneselect | oneselect | oneselect | selectnowith multiselect_op oneselect
multiselect_op := UNION | UNION ALL | EXCEPT | INTERSECT
oneselect := SELECT distinct selcollist from where_opt groupby_opt having_opt orderby_opt limit_opt | SELECT distinct selcollist from where_opt groupby_opt having_opt window_clause orderby_opt limit_opt | values | values | SELECT distinct selcollist from where_opt
values := VALUES ( nexprlist ) | values , ( nexprlist )
distinct := _ | _ | _ | DISTINCT | ALL
selcollist := sclp expr as | sclp * | sclp nm . * | sclp expr as
sclp := _ | _ | selcollist ,
as := _ | _ | _ | AS nm | ids
from := _ | FROM seltablist | FROM seltablist | FROM seltablist
seltablist := stl_prefix nm dbnm as on_using | stl_prefix nm dbnm as on_using | stl_prefix TBL as indexed_by on_using | stl_prefix nm dbnm ( exprlist ) as on_using | stl_prefix ( select ) as on_using | stl_prefix ( seltablist ) as on_using
stl_prefix := _ | _ | seltablist joinop
dbnm := _ | _ | _ | . nm
fullname := nm | nm . nm
xfullname := nm | nm . nm | nm AS nm | nm . nm AS nm
joinop := , | JOIN | joinkw JOIN | joinkw nm JOIN | joinkw joinkw JOIN | joinkw nm nm JOIN
joinkw := LEFT | RIGHT | FULL | INNER | CROSS | NATURAL | OUTER
on_using := _ | _ | ON expr | USING ( idlist )
indexed_by := INDEXED BY nm | NOT INDEXED
orderby_opt := _ | _ | ORDER BY sortlist
sortlist := expr sortorder nulls | sortlist , expr sortorder nulls
sortorder := _ | _ | ASC | DESC
nulls := _ | _ | _ | NULLS FIRST | NULLS LAST
groupby_opt := _ | _ | GROUP BY nexprlist
having_opt := _ | _ | HAVING expr
limit_opt := _ | _ | LIMIT expr | LIMIT expr OFFSET expr | LIMIT expr , expr
delete := with DELETE FROM xfullname indexed_opt where_opt_ret
indexed_opt := _ | _ | indexed_by
where_opt := _ | _ | WHERE expr
where_opt_ret := _ | WHERE expr | RETURNING selcollist | WHERE expr RETURNING selcollist
update := with UPDATE orconf xfullname indexed_opt SET setlist from where_opt_ret
setlist := setlist , nm = expr | setlist , ( idlist ) = expr | nm = expr | nm = expr | ( idlist ) = expr
insert := with insert_cmd INTO xfullname idlist_opt select upsert | with insert_cmd INTO xfullname idlist_opt DEFAULT VALUES returning
upsert := _ | _ | RETURNING selcollist | ON CONFLICT ( sortlist ) where_opt DO UPDATE SET setlist where_opt upsert | ON CONFLICT ( sortlist ) where_opt DO NOTHING upsert | ON CONFLICT DO NOTHING returning | ON CONFLICT DO UPDATE SET setlist where_opt returning
returning := _ | RETURNING selcollist
insert_cmd := INSERT orconf | REPLACE
idlist_opt := _ | _ | ( idlist )
idlist := nm | idlist , nm
expr := term | term | ( expr ) | id | id | nm . nm | nm . nm . nm | VAR | expr COLLATE ids | CAST ( expr AS typetoken ) | id ( distinct exprlist ) | id ( distinct exprlist ORDER BY sortlist ) | id ( * ) | id ( distinct exprlist ) filter_over | id ( * ) filter_over | CTIME | ( nexprlist , expr ) | expr AND expr | expr OR expr | expr binop expr | expr binop expr | expr likeop expr | expr likeop expr ESCAPE expr | expr ISNULL | expr NOTNULL | expr NOT NULL | expr IS expr | expr IS NOT expr | expr IS NOT DISTINCT FROM expr | expr IS DISTINCT FROM expr | NOT expr | ~ expr | - expr | + expr | expr -> expr | expr ->> expr | expr between_op expr AND expr | expr in_op ( exprlist ) | ( select ) | expr in_op ( select ) | expr in_op nm dbnm paren_exprlist | EXISTS ( select ) | CASE case_operand case_exprlist case_else END | RAISE ( IGNORE ) | RAISE ( raisetype , expr )
binop := < | > | >= | <= | = | == | != | <> | & | BITOR | << | >> | + | - | * | / | % | CONCAT
term := NULL | FLT | BLOB | STR | INT | INT | TRUE | FALSE
likeop := LIKE | GLOB | MATCH | REGEXP | NOT LIKE | NOT GLOB
between_op := BETWEEN | NOT BETWEEN
in_op := IN | NOT IN
case_exprlist := WHEN expr THEN expr | case_exprlist WHEN expr THEN expr
case_else := _ | ELSE expr
case_operand := _ | expr
exprlist := _ | nexprlist
nexprlist := expr | expr | nexprlist , expr
paren_exprlist := _ | ( exprlist )
raisetype := ROLLBACK | ABORT | FAIL
create_index := CREATE uniqueflag INDEX ifnotexists nm dbnm ON nm ( sortlist ) where_opt
uniqueflag := _ | UNIQUE
eidlist_opt := _ | _ | ( eidlist )
eidlist := nm collate sortorder | eidlist , nm collate sortorder
collate := _ | _ | COLLATE ids
vacuum := VACUUM vinto | VACUUM nm vinto
vinto := _ | INTO expr
pragma := PRAGMA nm dbnm | PRAGMA nm dbnm = nmnum | PRAGMA nm dbnm ( nmnum ) | PRAGMA nm dbnm = minus_num | PRAGMA nm dbnm ( minus_num )
nmnum := plus_num | nm | ON | DELETE | DEFAULT
create_trigger := CREATE temp TRIGGER ifnotexists nm dbnm trigger_time trigger_event ON fullname foreach_clause when_clause BEGIN trigger_cmd_list END
trigger_time := BEFORE | AFTER | INSTEAD OF | _
trigger_event := DELETE | INSERT | UPDATE | UPDATE OF idlist
foreach_clause := _ | FOR EACH ROW
when_clause := _ | WHEN expr
trigger_cmd_list := trigger_cmd ; | trigger_cmd_list trigger_cmd ;
trigger_cmd := UPDATE orconf xfullname tridxby SET setlist from where_opt | insert_cmd INTO xfullname idlist_opt select upsert | DELETE FROM xfullname tridxby where_opt | select
tridxby := _ | _ | INDEXED BY nm | NOT INDEXED
attach := ATTACH database_kw_opt expr AS expr key_opt | DETACH database_kw_opt expr
key_opt := _ | KEY expr
database_kw_opt := _ | DATABASE
analyze := ANALYZE | ANALYZE nm dbnm
reindex := REINDEX | REINDEX nm dbnm
alter := ALTER TABLE fullname RENAME TO nm | ALTER TABLE fullname ADD kwcolumn_opt nm typetoken carglist | ALTER TABLE fullname DROP kwcolumn_opt nm | ALTER TABLE fullname RENAME kwcolumn_opt nm TO nm
kwcolumn_opt := _ | COLUMN
create_vtab := CREATE VIRTUAL TABLE ifnotexists nm dbnm USING nm | CREATE VIRTUAL TABLE ifnotexists nm dbnm USING nm ( vtabarglist )
vtabarglist := vtabarg | vtabarglist , vtabarg
vtabarg := _ | NAME | NAME NAME | NAME ( NAME )
with := _ | _ | _ | WITH wqlist | WITH RECURSIVE wqlist
wqas := AS | AS MATERIALIZED | AS NOT MATERIALIZED
wqitem := nm eidlist_opt wqas ( select )
wqlist := wqitem | wqlist , wqitem
windowdefn_list := windowdefn | windowdefn_list , windowdefn
windowdefn := nm AS ( window )
window := PARTITION BY nexprlist orderby_opt frame_opt | nm PARTITION BY nexprlist orderby_opt frame_opt | ORDER BY sortlist frame_opt | nm ORDER BY sortlist frame_opt | frame_opt | nm frame_opt
frame_opt := _ | _ | range_or_rows frame_bound_s frame_exclude_opt | range_or_rows BETWEEN frame_bound_s AND frame_bound_e frame_exclude_opt
range_or_rows := RANGE | ROWS | GROUPS
frame_bound_s := frame_bound | UNBOUNDED PRECEDING
frame_bound_e := frame_bound | UNBOUNDED FOLLOWING
frame_bound := expr PRECEDING | expr FOLLOWING | CURRENT ROW
frame_exclude_opt := _ | _ | EXCLUDE frame_exclude
frame_exclude := NO OTHERS | CURRENT ROW | GROUP | TIES
window_clause := WINDOW windowdefn_list
filter_over := filter_clause over_clause | over_clause | filter_clause
over_clause := OVER ( window ) | OVER nm
filter_clause := FILTER ( WHERE expr )
nm := NAME | NAME | COL | TBL | COL
id := COL | COL | COL | NAME
ids := NAME | STR
"#;

#[derive(Clone, Debug)]
enum Sym {
    T(String),
    N(String),
}

struct Grammar {
    rules: BTreeMap<String, Vec<Vec<Sym>>>,
    /// Minimal derivation height of each nonterminal.
    min_h: BTreeMap<String, u32>,
}

impl Grammar {
    fn parse(text: &str) -> Grammar {
        let mut rules = BTreeMap::new();
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let (name, rhs) = line.split_once(":=").expect("rule");
            let alts = rhs
                .split(" | ")
                .map(|alt| {
                    alt.split_whitespace()
                        .filter(|w| *w != "_")
                        .map(|w| Sym::T(w.to_string()))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            rules.insert(name.trim().to_string(), alts);
        }
        // Resolve nonterminals (lowercase words naming a rule).
        let names: Vec<String> = rules.keys().cloned().collect();
        for alts in rules.values_mut() {
            for alt in alts.iter_mut() {
                for s in alt.iter_mut() {
                    if let Sym::T(w) = s
                        && names.contains(w)
                    {
                        *s = Sym::N(w.clone());
                    }
                }
            }
        }
        let mut min_h: BTreeMap<String, u32> = BTreeMap::new();
        loop {
            let mut changed = false;
            for (name, alts) in &rules {
                let best = alts
                    .iter()
                    .filter_map(|alt| {
                        alt.iter().try_fold(0u32, |m, s| match s {
                            Sym::T(_) => Some(m),
                            Sym::N(n) => min_h.get(n).map(|h| m.max(*h)),
                        })
                    })
                    .min()
                    .map(|h| h + 1);
                if let Some(b) = best
                    && min_h.get(name).is_none_or(|h| b < *h)
                {
                    min_h.insert(name.clone(), b);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        for n in rules.keys() {
            assert!(min_h.contains_key(n), "rule {n} never terminates");
        }
        Grammar { rules, min_h }
    }
}

/// xorshift64*.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, v: &'a [T]) -> &'a T {
        &v[self.below(v.len())]
    }
}

const NAMES: &[&str] = &[
    "a",
    "b",
    "c",
    "x",
    "y",
    "t1",
    "t2",
    "q",
    "main",
    "temp",
    "\"a\"",
    "[b]",
    "`c`",
    "'s'",
    "key",
    "offset",
    "first",
    "rowid",
    "replace",
    "action",
    "if",
    "do",
    "filter",
    "over",
    "window",
    "indexed",
    "left",
    "natural",
    "current_date",
    "generated",
    "end",
    "begin",
    "match",
    "like",
    "glob",
    "rows",
    "nothing",
    "select",
    "from",
    "on",
    "join",
    "default",
    "returning",
    "nulls",
    "raise",
    "cast",
    "temp",
    "within",
    "true",
    "false",
    "rowid",
];
const COLS: &[&str] = &["a", "b", "c", "d", "x", "y", "z", "rowid"];
const TBLS: &[&str] = &["t1", "t2", "t3", "v1", "main.t1", "nosuch"];

fn terminal(rng: &mut Rng, t: &str) -> String {
    match t {
        "NAME" => rng.pick(NAMES).to_string(),
        "COL" => rng.pick(COLS).to_string(),
        "TBL" => rng.pick(TBLS).to_string(),
        "INT" => rng
            .pick(&[
                "0",
                "1",
                "2",
                "10",
                "0x10",
                "9223372036854775807",
                "9223372036854775808",
                "0x1ffffffffffffffff",
                "1_000",
            ])
            .to_string(),
        "FLT" => rng.pick(&["1.5", "0.0", "1e3", ".5", "2."]).to_string(),
        "STR" => rng.pick(&["'x'", "'one'", "''", "'it''s'"]).to_string(),
        "BLOB" => rng.pick(&["x'00'", "X'ab'", "x''"]).to_string(),
        "VAR" => rng
            .pick(&["?", "?1", "?3", ":a", "@b", "$c", "?0", "#1"])
            .to_string(),
        "CTIME" => rng
            .pick(&["CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP"])
            .to_string(),
        "BITOR" => "|".to_string(),
        "CONCAT" => "||".to_string(),
        _ => t.to_string(),
    }
}

fn expand(
    g: &Grammar,
    rng: &mut Rng,
    sym: &str,
    depth: u32,
    budget: &mut u32,
    out: &mut Vec<String>,
) {
    let alts = &g.rules[sym];
    let alt = if depth > 7 || *budget == 0 {
        // Out of room: the alternatives of minimal height.
        let h = |alt: &Vec<Sym>| {
            alt.iter()
                .map(|s| match s {
                    Sym::T(_) => 0,
                    Sym::N(n) => g.min_h[n],
                })
                .max()
                .unwrap_or(0)
        };
        let m = alts.iter().map(h).min().unwrap();
        let cands: Vec<&Vec<Sym>> = alts.iter().filter(|a| h(a) == m).collect();
        *rng.pick(&cands)
    } else {
        rng.pick(alts)
    };
    *budget = budget.saturating_sub(1);
    for s in alt {
        match s {
            Sym::T(t) => out.push(terminal(rng, t)),
            Sym::N(n) => expand(g, rng, n, depth + 1, budget, out),
        }
    }
}

/// Tokens a mutation may insert.
const MUTANTS: &[&str] = &[
    "(",
    ")",
    ",",
    ";",
    ".",
    "*",
    "+",
    "-",
    "=",
    "SELECT",
    "FROM",
    "WHERE",
    "ON",
    "USING",
    "JOIN",
    "LEFT",
    "AS",
    "NOT",
    "NULL",
    "IN",
    "IS",
    "ORDER",
    "BY",
    "LIMIT",
    "OFFSET",
    "VALUES",
    "DEFAULT",
    "CONFLICT",
    "DO",
    "SET",
    "RETURNING",
    "a",
    "t1",
    "1",
    "'s'",
    "?",
    "CASE",
    "END",
    "WHEN",
    "THEN",
    "ELSE",
    "COLLATE",
    "DISTINCT",
    "ALL",
    "UNION",
    "INDEXED",
    "FILTER",
    "OVER",
    "WINDOW",
    "PRIMARY",
    "KEY",
    "CHECK",
    "TABLE",
    "INTO",
    "NATURAL",
    "CROSS",
    "OUTER",
];

fn mutate(rng: &mut Rng, toks: &mut Vec<String>) {
    if toks.len() < 2 {
        return;
    }
    match rng.below(4) {
        0 => {
            let i = rng.below(toks.len());
            toks.remove(i);
        }
        1 => {
            let i = rng.below(toks.len() + 1);
            toks.insert(i, rng.pick(MUTANTS).to_string());
        }
        2 => {
            let i = rng.below(toks.len());
            toks[i] = rng.pick(MUTANTS).to_string();
        }
        _ => {
            let i = 1 + rng.below(toks.len() - 1);
            toks.truncate(i);
        }
    }
}

/// The error records of a CLI's stderr, keyed by script line.
fn errors_by_line(stderr: &str) -> BTreeMap<usize, String> {
    let mut out: BTreeMap<usize, String> = BTreeMap::new();
    let mut cur: Option<usize> = None;
    for line in stderr.lines() {
        let line_no = [
            "Parse error near line ",
            "Runtime error near line ",
            "Error near line ",
        ]
        .iter()
        .find_map(|p| line.strip_prefix(p))
        .and_then(|r| r.split(':').next())
        .and_then(|n| n.parse::<usize>().ok());
        if let Some(n) = line_no {
            cur = Some(n);
            out.entry(n).or_default().push_str(line);
            continue;
        }
        if let Some(n) = cur {
            let e = out.entry(n).or_default();
            e.push('\n');
            e.push_str(line);
        }
    }
    out
}

/// Divergences of each sweep that remain; a sweep fails if a change adds
/// any.
const KNOWN_DIVERGENCES: usize = 0;

/// The default seed.
const SEED: u64 = 0x5eed_1e55;

/// More seeds the CI sweep runs (3000 statements each, about half a second
/// per seed). The generator uses `seed | 1`: an even seed repeats the odd
/// one after it.
const MORE_SEEDS: &[u64] = &[
    3, 7, 9, 15, 17, 19, 23, 27, 29, 37, 39, 45, 51, 53, 55, 111, 125, 131, 177, 203, 279,
];

/// Generate `n` statements from `seed`, prepare them with both CLIs, and
/// return the divergences (statement, then each CLI's error).
fn sweep(seed: u64, n: usize) -> Vec<String> {
    let g = Grammar::parse(GRAMMAR);
    let mut rng = Rng(seed | 1);
    let mut stmts = Vec::with_capacity(n);
    while stmts.len() < n {
        let mut toks = Vec::new();
        let mut budget = 60;
        expand(&g, &mut rng, "cmd", 0, &mut budget, &mut toks);
        // A trigger body hides `;`: mutating one could swallow the lines
        // after it.
        if rng.below(2) == 0 && !toks.iter().any(|t| t.eq_ignore_ascii_case("TRIGGER")) {
            mutate(&mut rng, &mut toks);
        }
        let s = toks.join(" ");
        // A stray `;` would split the line into two statements.
        if s.contains(';') && !s.contains("TRIGGER") {
            continue;
        }
        stmts.push(s);
    }
    let schema_lines = SCHEMA.lines().count();
    let mut script = String::from(SCHEMA);
    for s in &stmts {
        script.push_str("EXPLAIN ");
        script.push_str(s);
        script.push_str(";\n");
    }
    // `PARSER_PARITY_DUMP=<file>` saves the generated script.
    if let Ok(path) = std::env::var("PARSER_PARITY_DUMP") {
        std::fs::write(path, &script).unwrap();
    }
    let o = errors_by_line(&run("sqlite3", &script).1);
    // `PARSER_PARITY_BIN` points the sweep at another build (to compare).
    let bin = std::env::var("PARSER_PARITY_BIN").unwrap_or_else(|_| GRAPHITE.to_string());
    let gr = errors_by_line(&run(&bin, &script).1);
    let mut diverged = Vec::new();
    for (k, s) in stmts.iter().enumerate() {
        let line = schema_lines + 1 + k;
        let (a, b) = (o.get(&line), gr.get(&line));
        if a != b {
            diverged.push(format!(
                "EXPLAIN {s};\n  sqlite3:     {}\n  graphitesql: {}",
                a.map_or("ok".to_string(), |m| m.replace('\n', "\n               ")),
                b.map_or("ok".to_string(), |m| m.replace('\n', "\n               "))
            ));
        }
    }
    diverged
}

#[test]
// (While KNOWN_DIVERGENCES is 0 the bound is an exact match.)
#[allow(clippy::absurd_extreme_comparisons)]
fn grammar_sweep_matches_sqlite() {
    if !sqlite3_available() {
        eprintln!("sqlite3 not on PATH; skipping");
        return;
    }
    let n: usize = std::env::var("PARSER_PARITY_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3000);
    // `PARSER_PARITY_SEED` runs that seed alone.
    let seeds: Vec<u64> = match std::env::var("PARSER_PARITY_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        Some(seed) => vec![seed],
        None => core::iter::once(SEED)
            .chain(MORE_SEEDS.iter().copied())
            .collect(),
    };
    let verbose = std::env::var("PARSER_PARITY_VERBOSE").is_ok();
    let mut failed = Vec::new();
    for seed in seeds {
        let diverged = sweep(seed, n);
        if verbose {
            for d in &diverged {
                eprintln!("{d}");
            }
        }
        eprintln!(
            "seed {seed}: {} of {n} generated statements diverge",
            diverged.len()
        );
        if diverged.len() > KNOWN_DIVERGENCES {
            failed.push(format!(
                "seed {seed}: {} of {n} generated statements diverge; first:\n{}",
                diverged.len(),
                diverged
                    .iter()
                    .take(20)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join("\n")
            ));
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}
