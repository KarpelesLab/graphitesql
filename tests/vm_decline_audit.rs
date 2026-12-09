//! Differential gates for the VM decline audit: SQL that used to reach an
//! `Error::Unsupported` in the code generator (and fell back to the legacy
//! executor, now being retired) — each script runs through the real
//! `sqlite3` (3.55.0) shell and the `graphitesql` shell on fresh databases,
//! and the two outputs must be identical. While the fallback census
//! (`GRAPHITESQL_VM_TRACE`) still exists, no statement may fall back.

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

/// A fresh file `name` in a directory of its own (each shell runs in its
/// database's directory, so relative ATTACH targets do not collide).
fn tmp(tag: &str, name: &str) -> PathBuf {
    let dir = std::env::temp_dir()
        .join("graphitesql_vm_decline_audit")
        .join(format!("{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// Run `script` through `cmd` on `db` (stdout then stderr).
fn run(cmd: &str, db: &Path, trace: Option<&Path>, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.arg(db).current_dir(db.parent().unwrap());
    if let Some(t) = trace {
        c.env("GRAPHITESQL_VM", "1").env("GRAPHITESQL_VM_TRACE", t);
    }
    let mut child = c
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
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// Both shells agree on `script`, and the VM ran every statement of it.
fn check(tag: &str, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmp(&format!("{tag}_a"), "t.db");
    let b = tmp(&format!("{tag}_b"), "t.db");
    let t = tmp(&format!("{tag}_t"), "trace");
    let want = run("sqlite3", &a, None, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), &b, Some(&t), script);
    // The census file is only written when something falls back (and not
    // at all once the census is gone).
    let trace = std::fs::read_to_string(&t).unwrap_or_default();
    for p in [&a, &b, &t] {
        let _ = std::fs::remove_dir_all(p.parent().unwrap());
    }
    if want != got {
        let w: Vec<&str> = want.lines().collect();
        let g: Vec<&str> = got.lines().collect();
        let i = w
            .iter()
            .zip(&g)
            .position(|(x, y)| x != y)
            .unwrap_or(w.len().min(g.len()));
        panic!(
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}\n--- full sqlite3:\n{want}\n--- full graphite:\n{got}",
            w.get(i),
            g.get(i)
        );
    }
    let fallbacks: Vec<&str> = trace
        .lines()
        .filter(|l| !l.contains("PRAGMA function_list") && !l.contains("PRAGMA module_list"))
        .collect();
    assert!(
        fallbacks.is_empty(),
        "{tag}: statements fell back to the legacy executor:\n{}",
        fallbacks.join("\n")
    );
}

/// `xferOptimization` of WITHOUT ROWID tables (the PRIMARY KEY index is
/// copied like any other index), and the variant whose destination must be
/// empty (the transfer, then `OP_Halt`, then the general INSERT … SELECT).
#[test]
fn xfer_without_rowid_and_empty_destination() {
    check(
        "xfer_wr",
        "
CREATE TABLE a(x PRIMARY KEY, y) WITHOUT ROWID;
CREATE TABLE b(x PRIMARY KEY, y) WITHOUT ROWID;
INSERT INTO a VALUES(1,2),(3,4);
EXPLAIN INSERT INTO b SELECT * FROM a;
INSERT INTO b SELECT * FROM a;
SELECT changes();
SELECT * FROM b;
INSERT INTO b SELECT * FROM a;
INSERT OR IGNORE INTO b SELECT * FROM a;
SELECT changes();
PRAGMA integrity_check;
",
    );
    check(
        "xfer_wr_idx",
        "
CREATE TABLE a(x,y,z, PRIMARY KEY(y,x)) WITHOUT ROWID;
CREATE INDEX ai ON a(z); CREATE UNIQUE INDEX au ON a(z,x);
CREATE TABLE b(x,y,z, PRIMARY KEY(y,x)) WITHOUT ROWID;
CREATE INDEX bi ON b(z); CREATE UNIQUE INDEX bu ON b(z,x);
INSERT INTO a VALUES(1,2,3),(4,5,6);
EXPLAIN INSERT INTO b SELECT * FROM a;
INSERT INTO b SELECT * FROM a;
SELECT changes(), total_changes();
SELECT * FROM b;
PRAGMA integrity_check;
CREATE TABLE c(x TEXT PRIMARY KEY COLLATE nocase, y) WITHOUT ROWID;
CREATE TABLE d(x TEXT PRIMARY KEY COLLATE nocase, y) WITHOUT ROWID;
INSERT INTO c VALUES('A',1),('b',2);
INSERT INTO d SELECT * FROM c;
SELECT * FROM d WHERE x='a';
CREATE TABLE r(x, y);
INSERT INTO r SELECT * FROM a;
SELECT * FROM r;
PRAGMA integrity_check;
",
    );
    check(
        "xfer_empty_dest",
        "
CREATE TABLE a(x,y); CREATE INDEX ai ON a(x);
CREATE TABLE b(x,y); CREATE INDEX bi ON b(x);
INSERT INTO a VALUES(1,2),(3,4);
EXPLAIN INSERT INTO b SELECT * FROM a;
INSERT INTO b SELECT * FROM a;
INSERT INTO b SELECT * FROM a;
SELECT * FROM b;
PRAGMA integrity_check;
CREATE TABLE p(x INTEGER PRIMARY KEY AUTOINCREMENT, y UNIQUE);
CREATE TABLE q(x INTEGER PRIMARY KEY AUTOINCREMENT, y UNIQUE);
INSERT INTO p VALUES(5,2),(7,4);
EXPLAIN INSERT INTO q SELECT * FROM p;
INSERT INTO q SELECT * FROM p;
SELECT * FROM sqlite_sequence;
INSERT INTO q SELECT * FROM p;
CREATE TABLE s(x INTEGER PRIMARY KEY AUTOINCREMENT, y);
EXPLAIN INSERT OR REPLACE INTO s SELECT * FROM p;
INSERT OR REPLACE INTO s SELECT * FROM p;
SELECT * FROM sqlite_sequence ORDER BY name;
PRAGMA integrity_check;
",
    );
}

/// A `WINDOW` clause does not stop the transfer (`xferOptimization` does
/// not look at it), and an upsert that follows it is ignored by the
/// transfer; a virtual-table source is never transferred.
#[test]
fn xfer_window_upsert_and_virtual_source() {
    check(
        "xfer_window",
        "
CREATE TABLE a(x,y); CREATE TABLE b(x,y);
INSERT INTO a VALUES(1,2);
EXPLAIN INSERT INTO b SELECT * FROM a WINDOW w AS ();
INSERT INTO b SELECT * FROM a WINDOW w AS ();
SELECT * FROM b;
CREATE TABLE c(x PRIMARY KEY,y); CREATE TABLE d(x PRIMARY KEY,y);
INSERT INTO c VALUES(1,2); INSERT INTO d VALUES(1,3);
INSERT INTO d SELECT * FROM c WINDOW w AS () ON CONFLICT DO NOTHING;
SELECT * FROM d;
INSERT INTO d SELECT * FROM c WINDOW w AS () ON CONFLICT(x) DO UPDATE SET y=9;
SELECT * FROM d;
CREATE TABLE e(x PRIMARY KEY, y) WITHOUT ROWID;
CREATE VIRTUAL TABLE f USING fts5(x, y);
INSERT INTO f VALUES(1,2);
INSERT INTO e SELECT * FROM f;
SELECT * FROM e;
PRAGMA integrity_check;
",
    );
}

/// AUTOINCREMENT tables written by trigger programs: `autoIncBegin`
/// allocates the counter registers in the top-level program, the trigger
/// frame reaches them through `OP_NewRowid` P3 / `OP_MemMax` P1, and the
/// top-level INSERT / UPDATE / DELETE writes `sqlite_sequence` back.
#[test]
fn autoincrement_in_trigger_bodies() {
    check(
        "ainc_trigger",
        "
CREATE TABLE a(x INTEGER PRIMARY KEY AUTOINCREMENT, y);
CREATE TABLE b(x INTEGER PRIMARY KEY AUTOINCREMENT, y);
CREATE TABLE s(z);
CREATE TRIGGER tr AFTER INSERT ON s BEGIN
  INSERT INTO a(y) VALUES(new.z); INSERT INTO b(y) VALUES(new.z*2);
END;
CREATE TRIGGER tr2 AFTER INSERT ON a BEGIN INSERT INTO b(y) VALUES(-new.y); END;
EXPLAIN INSERT INTO s VALUES(5);
INSERT INTO s VALUES(5);
INSERT INTO s SELECT value FROM generate_series(1,3);
SELECT * FROM a; SELECT * FROM b; SELECT * FROM sqlite_sequence;
CREATE TRIGGER td AFTER DELETE ON s BEGIN INSERT INTO a(y) VALUES(old.z); END;
CREATE TRIGGER tu AFTER UPDATE ON s BEGIN INSERT INTO a(y) VALUES(new.z); END;
EXPLAIN DELETE FROM s WHERE z=1;
DELETE FROM s WHERE z=1;
UPDATE s SET z=9 WHERE z=2;
SELECT * FROM a; SELECT * FROM sqlite_sequence;
CREATE VIEW v AS SELECT 1 AS c;
CREATE TRIGGER tv INSTEAD OF INSERT ON v BEGIN INSERT INTO a(y) VALUES(new.c); END;
INSERT INTO v VALUES(3);
CREATE TABLE u(k PRIMARY KEY); INSERT INTO u VALUES(1);
CREATE TRIGGER tuu AFTER UPDATE ON u BEGIN INSERT INTO a(y) VALUES(new.k); END;
INSERT INTO u VALUES(1) ON CONFLICT(k) DO UPDATE SET k=k+10;
CREATE TABLE src(x INTEGER PRIMARY KEY AUTOINCREMENT, y); INSERT INTO src VALUES(400,4);
CREATE TABLE w(z);
CREATE TRIGGER tw AFTER INSERT ON w BEGIN INSERT INTO a SELECT * FROM src; END;
INSERT INTO w VALUES(1);
SELECT * FROM a; SELECT * FROM sqlite_sequence ORDER BY name;
PRAGMA integrity_check;
",
    );
}

/// `ATTACH` of any expression (`resolveAttachExpr`): a bare identifier is
/// a string, anything else is resolved with an empty name context and coded.
#[test]
fn attach_expressions() {
    check(
        "attach_expr",
        "
ATTACH 'x'||'.db' AS y;
EXPLAIN ATTACH 'x'||'.db' AS y2;
ATTACH (SELECT 'q.db') AS z;
ATTACH printf('%s.db', 'p') AS c;
SELECT name FROM pragma_database_list;
DETACH c;
ATTACH abc AS d;
ATTACH \"abd\" AS e;
CREATE TABLE t(a); INSERT INTO t VALUES('tt.db');
ATTACH (SELECT a FROM t) AS f;
SELECT name, file LIKE '%.db' OR file LIKE '%abc' OR file LIKE '%abd' FROM pragma_database_list;
ATTACH a.b AS g;
ATTACH nosuchfunc(1) AS g;
ATTACH count(*) AS g;
ATTACH (SELECT x FROM nosuch) AS g;
ATTACH upper(abc) AS g;
",
    );
}

/// Foreign keys of TEMP and attached databases (`pFKey->pFrom` is found in
/// the key's own schema), a virtual table as the parent (no index fits:
/// `foreign key mismatch`, or skipped while the table is being dropped).
#[test]
fn foreign_keys_other_databases_and_virtual_parents() {
    check(
        "fk_attached",
        "
PRAGMA foreign_keys=on;
ATTACH 'fk_o.db' AS o;
CREATE TABLE o.p(a PRIMARY KEY, b);
CREATE TABLE o.c(x REFERENCES p(a) ON DELETE CASCADE ON UPDATE CASCADE, y);
CREATE TABLE o.d(x REFERENCES p(a) ON DELETE SET NULL ON UPDATE SET DEFAULT DEFAULT 9, y);
INSERT INTO o.p VALUES(1,1),(9,9);
INSERT INTO o.c VALUES(1,1);
INSERT INTO o.d VALUES(1,1);
INSERT INTO o.c VALUES(2,2);
UPDATE o.p SET a=2 WHERE a=1;
SELECT * FROM o.c; SELECT * FROM o.d;
DELETE FROM o.p WHERE a=2;
SELECT * FROM o.d; SELECT * FROM o.c;
EXPLAIN DELETE FROM o.p;
CREATE TEMP TABLE tp(a PRIMARY KEY);
CREATE TEMP TABLE tc(x REFERENCES tp(a) ON UPDATE CASCADE ON DELETE RESTRICT);
INSERT INTO tp VALUES(1); INSERT INTO tc VALUES(1);
UPDATE tp SET a=5; SELECT * FROM tc;
INSERT INTO tc VALUES(7);
DELETE FROM tp;
DETACH o;
",
    );
    check(
        "fk_vtab_parent",
        "
PRAGMA foreign_keys=on;
CREATE VIRTUAL TABLE r USING fts5(a);
CREATE TABLE c(x REFERENCES r(a));
INSERT INTO c VALUES(NULL);
INSERT INTO c VALUES(1);
CREATE TABLE c2(x REFERENCES r ON DELETE CASCADE);
INSERT INTO r VALUES('z');
DELETE FROM r;
DROP TABLE c2;
PRAGMA foreign_keys=off;
INSERT INTO c VALUES(1);
PRAGMA foreign_keys=on;
DROP TABLE r;
SELECT name FROM sqlite_master WHERE type='table' AND name IN ('r','c');
",
    );
}

/// `DROP TABLE` of an eponymous virtual table (`table %s may not be
/// dropped`, even with IF EXISTS), and of a table with five or more TEMP
/// triggers (the TEMP `trigHash` bucket order of hash.c).
#[test]
fn drop_eponymous_and_temp_trigger_hash_order() {
    check(
        "drop_epo",
        "
DROP TABLE json_each;
DROP TABLE IF EXISTS json_each;
DROP TABLE main.json_each;
DROP TABLE JSON_TREE;
DROP TABLE pragma_table_info;
DROP TABLE generate_series;
DROP TABLE temp.json_each;
",
    );
    check(
        "drop_hash",
        "
CREATE TABLE x(a); CREATE TABLE y(b); CREATE TEMP TABLE l(v);
CREATE TEMP TRIGGER a1 AFTER INSERT ON x BEGIN INSERT INTO l VALUES('a1'); END;
CREATE TEMP TRIGGER bb AFTER INSERT ON y BEGIN INSERT INTO l VALUES('bb'); END;
CREATE TEMP TRIGGER c3 AFTER INSERT ON x BEGIN INSERT INTO l VALUES('c3'); END;
CREATE TEMP TRIGGER Dd AFTER INSERT ON x BEGIN INSERT INTO l VALUES('Dd'); END;
CREATE TEMP TRIGGER e5 AFTER INSERT ON y BEGIN INSERT INTO l VALUES('e5'); END;
CREATE TEMP TRIGGER f_6 AFTER INSERT ON x BEGIN INSERT INTO l VALUES('f6'); END;
CREATE TEMP TRIGGER g7 AFTER INSERT ON x BEGIN INSERT INTO l VALUES('g7'); END;
CREATE TEMP TRIGGER h8 AFTER INSERT ON x BEGIN INSERT INTO l VALUES('h8'); END;
CREATE TEMP TRIGGER i9 AFTER INSERT ON x BEGIN INSERT INTO l VALUES('i9'); END;
CREATE TEMP TRIGGER j10 AFTER INSERT ON x BEGIN INSERT INTO l VALUES('j10'); END;
CREATE TEMP TRIGGER k11 AFTER INSERT ON x BEGIN INSERT INTO l VALUES('k11'); END;
INSERT INTO x VALUES(1); INSERT INTO y VALUES(1);
SELECT * FROM l;
EXPLAIN DROP TABLE x;
DROP TABLE x;
SELECT name FROM temp.sqlite_master;
",
    );
    // (The hash state depends on the history of the TEMP schema — elements
    // dropped leave the bucket count as it was — so start afresh.)
    check(
        "drop_hash2",
        "
CREATE TABLE y(b);
CREATE TEMP TRIGGER bb AFTER INSERT ON y BEGIN SELECT 0; END;
CREATE TEMP TRIGGER e5 AFTER INSERT ON y BEGIN SELECT 0; END;
CREATE TABLE z(a);
CREATE TEMP TRIGGER t1 AFTER INSERT ON z BEGIN SELECT 1; END;
CREATE TEMP TRIGGER t2 AFTER INSERT ON z BEGIN SELECT 2; END;
CREATE TEMP TRIGGER t3 AFTER INSERT ON z BEGIN SELECT 3; END;
EXPLAIN DROP TABLE z;
DROP TABLE z;
SELECT count(*) FROM temp.sqlite_master;
",
    );
}

/// An authorizer IGNORE on a column of an implied (PRIMARY KEY / UNIQUE)
/// index makes it a NULL expression, which `sqlite3CreateIndex` refuses
/// (behaviour checked against SQLite 3.53 through Python's `sqlite3`).
#[test]
fn ignored_read_in_implied_index() {
    let mut c = graphitesql::Connection::open_memory().unwrap();
    c.set_authorizer(|op, _a1, a2, _db, _ctx| {
        // SQLITE_READ of a column named `a`: SQLITE_IGNORE.
        if op == 20 && a2 == Some("a") { 2 } else { 0 }
    });
    for sql in [
        "CREATE TABLE u(x, a UNIQUE)",
        "CREATE TABLE w(a PRIMARY KEY, b)",
    ] {
        let e = c.execute(sql).unwrap_err().to_string();
        assert!(
            e.contains("expressions prohibited in PRIMARY KEY and UNIQUE constraints"),
            "{sql}: {e}"
        );
    }
    c.execute("CREATE TABLE v(x UNIQUE, b)").unwrap();
}

/// Window functions inside a subquery of an aggregate query
/// (`analyzeAggregate` walks their window lists like any other).
#[test]
fn window_functions_in_aggregate_subqueries() {
    check(
        "win_subq",
        "
CREATE TABLE t(a,b); INSERT INTO t VALUES(1,2),(3,4),(1,5);
SELECT a FROM t GROUP BY a HAVING (SELECT count(*) OVER ()) > 0;
EXPLAIN SELECT a FROM t GROUP BY a HAVING (SELECT count(*) OVER ()) > 0;
SELECT a, sum(b), (SELECT sum(a) OVER (ORDER BY a ROWS 1 PRECEDING) FROM t AS y LIMIT 1) FROM t GROUP BY a;
SELECT a, (SELECT max(b) OVER (PARTITION BY sum(t.b))) FROM t GROUP BY a;
SELECT a, (SELECT group_concat(x.b) OVER (ORDER BY count(*)) FROM t x WHERE x.a=t.a LIMIT 1) FROM t GROUP BY a;
EXPLAIN SELECT a, (SELECT group_concat(x.b) OVER (ORDER BY count(*)) FROM t x WHERE x.a=t.a LIMIT 1) FROM t GROUP BY a;
SELECT count(*), (SELECT row_number() OVER (ORDER BY max(t.b))) FROM t;
SELECT a FROM t GROUP BY a ORDER BY (SELECT sum(count(*)) OVER ());
SELECT a, (SELECT lag(sum(t.b)) OVER (ORDER BY 1)) FROM t GROUP BY a;
",
    );
}

/// Trigger programs that write virtual tables (`sqlite3VtabMakeWritable`
/// records the table on the top-level parse: `OP_VBegin` in the prologue).
#[test]
fn virtual_table_writes_in_triggers() {
    check(
        "vtab_trigger",
        "
CREATE VIRTUAL TABLE f USING fts5(x);
CREATE VIRTUAL TABLE r USING rtree(id, a, b);
CREATE TABLE t(a);
CREATE TRIGGER tr AFTER INSERT ON t BEGIN
  INSERT INTO f VALUES(new.a); INSERT INTO r VALUES(NULL, 1, 2);
END;
CREATE TRIGGER td AFTER DELETE ON t BEGIN DELETE FROM f WHERE x = old.a; END;
INSERT INTO t VALUES('q'), ('w');
SELECT * FROM f; SELECT * FROM r;
DELETE FROM t WHERE a = 'q';
SELECT * FROM f;
INSERT INTO f(f) VALUES('integrity-check');
PRAGMA integrity_check;
",
    );
}

/// Table-valued-function arguments holding an aggregate of an enclosing
/// query (`sqlite3WalkSelectFrom` walks them for `analyzeAggregate`) or a
/// subquery of a CTE in scope (and for the expander); `rowid` of a view
/// (`TF_NoVisibleRowid`).
#[test]
fn tvf_arguments_and_view_rowid() {
    check(
        "tvf_args",
        "
CREATE TABLE t(a); INSERT INTO t VALUES(3),(5);
SELECT (SELECT count(*) FROM generate_series(1, max(t.a))) FROM t;
SELECT (SELECT count(*) FROM generate_series(1, max(t.a) FILTER (WHERE a<5))) FROM t;
SELECT (SELECT group_concat(value) FROM generate_series(1, count(*) FILTER (WHERE a>3))) FROM t;
SELECT (SELECT json_group_array(value) FROM json_each(json_group_array(a ORDER BY a DESC))) FROM t;
SELECT (SELECT count(*) FROM generate_series(1, sum(a) OVER ())) FROM t;
SELECT * FROM t, json_each(json_array(max(t.a)));
SELECT * FROM generate_series(1, count(*) FILTER (WHERE 1));
SELECT a, (SELECT sum(value) FROM generate_series(1, t.a)) FROM t GROUP BY a;
WITH c AS (SELECT 2 x) SELECT * FROM json_each((SELECT json_array(x) FROM c)), c;
WITH c AS (SELECT 2 x) SELECT value FROM c, generate_series(1, (SELECT max(x) FROM c));
CREATE VIEW v AS SELECT a FROM t;
SELECT rowid FROM v;
SELECT v.rowid FROM v;
SELECT _rowid_, * FROM v WHERE rowid > 0;
SELECT oid, * FROM (SELECT * FROM t);
CREATE TRIGGER tt INSTEAD OF UPDATE ON v BEGIN SELECT new.rowid; END;
",
    );
}

/// Multi-row VALUES met by the parser outside the statement's main
/// clauses: CREATE TABLE … AS, ATTACH arguments, upsert and RETURNING
/// expressions (co-routines coded as the parser meets them), trigger
/// bodies (schema text: always UNION ALL), index expressions (an error);
/// `INSERT … WITH … VALUES`; ORDER BY / GROUP BY integers beyond 32 bits.
#[test]
fn values_clauses_in_every_parse_context() {
    check(
        "values_ctx",
        "
CREATE TABLE t AS VALUES(1),(2);
SELECT * FROM t;
EXPLAIN CREATE TABLE t2 AS SELECT * FROM (VALUES(1),(2));
CREATE TABLE t3 AS SELECT * FROM (VALUES(1),(2));
SELECT * FROM t3;
ATTACH (VALUES('vx.db'),('vy.db')) AS z;
SELECT name FROM pragma_database_list;
EXPLAIN ATTACH (VALUES('vx.db'),('vy.db')) AS z2;
CREATE TABLE u(a, b DEFAULT 3);
INSERT INTO u(a) VALUES(1),(2) RETURNING *, (VALUES(9),(10));
EXPLAIN INSERT INTO u(a) VALUES(1),(2) RETURNING *, (VALUES(9),(10));
CREATE TABLE k(a PRIMARY KEY, b);
INSERT INTO k VALUES(1,1),(2,2) ON CONFLICT(a) DO UPDATE SET b=(VALUES(9),(8));
INSERT INTO k VALUES(1,1),(2,2) ON CONFLICT(a) DO UPDATE SET b=(SELECT max(column1) FROM (VALUES(9),(8)));
EXPLAIN INSERT INTO k VALUES(1,1),(2,2) ON CONFLICT(a) DO UPDATE SET b=(VALUES(9),(8));
SELECT * FROM k;
CREATE TABLE l(x);
CREATE TRIGGER tr AFTER INSERT ON t BEGIN
  INSERT INTO l VALUES(1),(2); SELECT (VALUES(5),(6));
  INSERT INTO l SELECT * FROM (VALUES(7),(8));
END;
INSERT INTO t VALUES(1);
SELECT * FROM l;
CREATE INDEX i ON u(a) WHERE a IN (VALUES(1),(2));
CREATE TABLE w(a);
INSERT INTO w WITH c(x) AS (VALUES(7),(8)) VALUES(1),(2);
INSERT INTO w WITH c(x) AS (SELECT 7) VALUES(3);
INSERT INTO w WITH c(x) AS (SELECT 7) VALUES((SELECT x FROM c));
INSERT INTO w WITH c(x) AS (SELECT 7) VALUES(4),((SELECT x FROM c));
SELECT * FROM w;
EXPLAIN INSERT INTO w WITH c(x) AS (SELECT 7) VALUES(4),((SELECT x FROM c));
SELECT 1 ORDER BY 3000000000;
SELECT 1 UNION SELECT 2 ORDER BY 3000000000;
SELECT 1 GROUP BY 3000000000;
SELECT 1 ORDER BY 0x100000000;
SELECT a FROM w ORDER BY 3000000000, 1;
EXPLAIN SELECT a FROM w ORDER BY 3000000000, 1;
SELECT a FROM w GROUP BY 4000000000, a;
",
    );
}

/// An application function is registered without SQLITE_DETERMINISTIC
/// (the registration API has no such flag): SQLite refuses it in an index
/// expression, a partial-index WHERE and a generated column, and accepts
/// it in a CHECK constraint.
#[test]
fn app_functions_in_schema_expressions() {
    let mut c = graphitesql::Connection::open_memory().unwrap();
    c.register_function("twice", |a: &[graphitesql::Value]| match a.first() {
        Some(graphitesql::Value::Integer(i)) => Ok(graphitesql::Value::Integer(2 * i)),
        _ => Ok(graphitesql::Value::Null),
    });
    c.execute("CREATE TABLE t(a, b CHECK (twice(b) >= 0))")
        .unwrap();
    for (sql, what) in [
        ("CREATE INDEX i1 ON t(twice(a))", "index expressions"),
        (
            "CREATE INDEX i2 ON t(a) WHERE twice(a) > 0",
            "partial index WHERE clauses",
        ),
        ("CREATE TABLE g(a, b AS (twice(a)))", "generated columns"),
    ] {
        let e = c.execute(sql).unwrap_err().to_string();
        assert!(
            e.contains(&format!("non-deterministic functions prohibited in {what}")),
            "{sql}: {e}"
        );
    }
    c.execute("INSERT INTO t VALUES(1, 2)").unwrap();
}

/// An upsert target of more than 64 (`BMS`) columns: the terms past the
/// mask are matched one by one.
#[test]
fn upsert_target_wider_than_64() {
    let cols: Vec<String> = (0..70).map(|i| format!("c{i}")).collect();
    let cols = cols.join(",");
    let ones = vec!["1"; 70].join(",");
    let dup: Vec<String> = (0..69)
        .map(|i| format!("c{i}"))
        .chain(["c0".into()])
        .collect();
    let dup = dup.join(",");
    check(
        "upsert_wide",
        &format!(
            "CREATE TABLE t({cols}, v, UNIQUE({cols}));
INSERT INTO t({cols},v) VALUES({ones},1);
INSERT INTO t({cols},v) VALUES({ones},2) ON CONFLICT({cols}) DO UPDATE SET v=v+10;
SELECT v FROM t;
INSERT INTO t({cols},v) VALUES({ones},3) ON CONFLICT({dup}) DO UPDATE SET v=99;
SELECT v FROM t;
"
        ),
    );
}

/// EXPLAIN QUERY PLAN of every DML shape (the plan is read back from the
/// program's OP_Explain opcodes, sorters, aggregates and subqueries
/// included; a multi-row INSERT scans its VALUES co-routine).
#[test]
fn eqp_of_dml_shapes() {
    check(
        "eqp_dml",
        "
CREATE TABLE t(a,b); CREATE INDEX ti ON t(a);
CREATE TABLE u(c,d);
EXPLAIN QUERY PLAN INSERT INTO t SELECT * FROM t WHERE a IN (SELECT a FROM t);
EXPLAIN QUERY PLAN UPDATE t SET b=1 WHERE a IN (SELECT a FROM t ORDER BY b LIMIT 3);
EXPLAIN QUERY PLAN DELETE FROM t WHERE rowid IN (SELECT max(rowid) FROM t GROUP BY a);
EXPLAIN QUERY PLAN UPDATE t SET b=(SELECT count(*) FROM t AS x WHERE x.a=t.a);
EXPLAIN QUERY PLAN UPDATE t SET b=u.d FROM (SELECT c, max(d) d FROM u GROUP BY c) u WHERE u.c=t.a;
EXPLAIN QUERY PLAN DELETE FROM t WHERE a IN (SELECT c FROM u UNION SELECT d FROM u);
EXPLAIN QUERY PLAN INSERT INTO t SELECT c,d FROM u UNION ALL SELECT d,c FROM u ORDER BY 1;
EXPLAIN QUERY PLAN INSERT INTO t WITH r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<5) SELECT n,n FROM r;
EXPLAIN QUERY PLAN INSERT INTO t SELECT * FROM u WHERE c=(SELECT max(c) FROM u) RETURNING *, (SELECT 1);
EXPLAIN QUERY PLAN INSERT INTO t VALUES(1,2),(3,4);
EXPLAIN QUERY PLAN INSERT INTO t DEFAULT VALUES;
EXPLAIN QUERY PLAN WITH c AS (SELECT c FROM u) DELETE FROM t WHERE a IN c;
EXPLAIN QUERY PLAN WITH c AS MATERIALIZED (SELECT c FROM u) UPDATE t SET b=1 WHERE a IN (SELECT * FROM c);
EXPLAIN QUERY PLAN INSERT INTO t SELECT c, count(*) FROM u GROUP BY c;
EXPLAIN QUERY PLAN INSERT INTO t SELECT DISTINCT c, d FROM u;
EXPLAIN QUERY PLAN INSERT INTO t SELECT c, sum(d) OVER (ORDER BY c) FROM u;
EXPLAIN QUERY PLAN INSERT INTO t SELECT * FROM u ORDER BY c LIMIT 10;
EXPLAIN QUERY PLAN UPDATE t SET (a,b)=(SELECT c,d FROM u WHERE c=t.a);
EXPLAIN QUERY PLAN DELETE FROM t WHERE EXISTS (SELECT 1 FROM u WHERE c=a);
EXPLAIN QUERY PLAN INSERT INTO t SELECT * FROM u WHERE c NOT IN (SELECT a FROM t);
CREATE TABLE k(a INTEGER PRIMARY KEY, b);
EXPLAIN QUERY PLAN INSERT INTO k SELECT c,d FROM u WHERE 1 ON CONFLICT(a) DO UPDATE SET b=excluded.b WHERE (SELECT count(*) FROM u)>0;
",
    );
}

/// A small generator of statements over a schema with every object kind
/// (rowid / WITHOUT ROWID / AUTOINCREMENT / generated-column tables,
/// partial and expression indexes, views, fts5 and rtree tables, foreign
/// keys, triggers, TEMP objects): none may reach a VM decline
/// (`Unsupported`, the fallback census) nor an internal error or a panic.
/// Outputs are not compared (the shells differ on rows printed before a
/// run-time error), only the absence of declines.
#[test]
fn generated_statements_never_decline() {
    struct Lcg(u64);
    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            self.0 >> 33
        }
        fn pick<'a>(&mut self, xs: &[&'a str]) -> &'a str {
            xs[(self.next() % xs.len() as u64) as usize]
        }
        fn chance(&mut self, pct: u64) -> bool {
            self.next() % 100 < pct
        }
    }
    const SETUP: &str = "
CREATE TABLE t1(a INTEGER PRIMARY KEY, b TEXT, c REAL, d);
CREATE TABLE t2(x, y UNIQUE, z DEFAULT 5, CHECK(z IS NOT NULL));
CREATE TABLE t3(p, q, r, PRIMARY KEY(p,q)) WITHOUT ROWID;
CREATE TABLE t4(id INTEGER PRIMARY KEY AUTOINCREMENT, v, w AS (v*2) STORED, u AS (v+1));
CREATE INDEX i1 ON t1(b, c); CREATE INDEX i2 ON t2(x) WHERE x > 0; CREATE INDEX i3 ON t4(v+1);
CREATE VIEW v1 AS SELECT a, b FROM t1 WHERE a > 0;
CREATE VIEW v2 AS SELECT x, count(*) n FROM t2 GROUP BY x;
CREATE VIRTUAL TABLE f1 USING fts5(body, tag);
CREATE VIRTUAL TABLE r1 USING rtree(id, x0, x1);
CREATE TABLE c1(k REFERENCES t2(y) ON DELETE CASCADE ON UPDATE SET NULL, m);
CREATE TRIGGER tr1 AFTER INSERT ON t1 BEGIN INSERT INTO t4(v) VALUES(new.a); INSERT INTO f1 VALUES(new.b, 'x'); END;
CREATE TRIGGER tr2 INSTEAD OF INSERT ON v1 BEGIN INSERT INTO t1(a,b) VALUES(new.a, new.b); END;
CREATE TEMP TABLE tt(e, f);
CREATE TEMP TRIGGER tr3 AFTER UPDATE ON t2 BEGIN INSERT INTO tt VALUES(old.x, new.x); END;
INSERT INTO t1 VALUES(1,'a',1.5,NULL),(2,'b',2.5,x'01'),(3,'c',NULL,'z');
INSERT INTO t2(x,y) VALUES(1,'p'),(2,'q'),(-1,'r');
INSERT INTO t3 VALUES(1,1,'u'),(1,2,'v');
INSERT INTO r1 VALUES(1,0,10),(2,5,15);
PRAGMA foreign_keys=on;
";
    let tabs: &[(&str, &[&str])] = &[
        ("t1", &["a", "b", "c", "d"]),
        ("t2", &["x", "y", "z"]),
        ("t3", &["p", "q", "r"]),
        ("t4", &["id", "v", "w", "u"]),
        ("v1", &["a", "b"]),
        ("v2", &["x", "n"]),
        ("tt", &["e", "f"]),
    ];
    let lits = ["1", "0", "-1", "NULL", "'a'", "1.5", "x'00'", "3000000000"];
    let mut r = Lcg(0x5eed);
    let mut script = String::from(SETUP);
    for _ in 0..400 {
        let (t, cols) = tabs[(r.next() % tabs.len() as u64) as usize];
        let c = r.pick(cols);
        let l = r.pick(&lits);
        let e = match r.next() % 10 {
            0 => l.to_string(),
            1 => format!("{c} + {l}"),
            2 => format!("({c}, {c}) < ({l}, {l})"),
            3 => format!("{c} IN (VALUES(1),(2))"),
            4 => format!("(SELECT max(x) FROM t2 WHERE x = {c})"),
            5 => format!("{c} IN (SELECT value FROM json_each('[1,2]'))"),
            6 => format!("CASE WHEN {c} THEN {l} END"),
            7 => format!("coalesce({c}, {l}) COLLATE nocase"),
            8 => "EXISTS (SELECT 1 FROM f1 WHERE f1 MATCH 'hello')".to_string(),
            _ => c.to_string(),
        };
        let agg = r.pick(&["count(*)", "sum(1)", "group_concat('x')", "max(1)"]);
        let win = r.pick(&[
            "row_number() OVER ()",
            "sum(1) OVER (ORDER BY 1 ROWS 1 PRECEDING)",
            "lag(1) OVER (PARTITION BY 1)",
        ]);
        let stmt = match r.next() % 12 {
            0..=3 => {
                let mut s = format!(
                    "SELECT {e}, {} FROM {t}",
                    if r.chance(30) { agg } else { c }
                );
                if r.chance(25) {
                    s = format!("SELECT {e}, {win} FROM {t}");
                }
                if r.chance(30) {
                    let j = r.pick(&[
                        "JOIN t2 ON 1",
                        "LEFT JOIN t3 ON p = 1",
                        "FULL JOIN generate_series(1,3) ON 1",
                        ", json_each('[1]')",
                        "JOIN r1 ON r1.id = 1",
                    ]);
                    s = format!("{s} {j}");
                }
                if r.chance(50) {
                    s = format!("{s} WHERE {e}");
                }
                if r.chance(30) {
                    s = format!("{s} GROUP BY 1");
                }
                if r.chance(20) {
                    s = format!("{s} UNION SELECT 1, 2");
                }
                if r.chance(30) {
                    s = format!("{s} ORDER BY {}", r.pick(&["1", "2 DESC", "3000000000"]));
                }
                s
            }
            4 => format!(
                "INSERT {} INTO {} VALUES({l}, {l}){}",
                r.pick(&["", "OR REPLACE", "OR IGNORE"]),
                r.pick(&["t2(x, y)", "t3(p, q)", "t4(v, id)", "f1", "v1"]),
                r.pick(&[
                    "",
                    " RETURNING *",
                    " ON CONFLICT DO NOTHING",
                    ",(2, 3) RETURNING 1"
                ])
            ),
            5 => format!(
                "UPDATE {} SET {} WHERE {e}",
                r.pick(&["t1", "t2", "t3", "t4"]),
                r.pick(&["d = 1", "x = 2", "r = 'n'", "v = 3"])
            ),
            6 => format!(
                "DELETE FROM {} WHERE {e}",
                r.pick(&["t1", "t2", "t3", "t4", "c1"])
            ),
            7 => format!("EXPLAIN QUERY PLAN SELECT * FROM {t} WHERE {e}"),
            8 => format!(
                "PRAGMA {}{}",
                r.pick(&["", "main.", "temp."]),
                r.pick(&[
                    "table_info(t1)",
                    "index_list(t2)",
                    "foreign_key_check",
                    "integrity_check",
                    "user_version",
                    "table_list",
                    "cache_size"
                ])
            ),
            9 => r
                .pick(&[
                    "ANALYZE",
                    "ANALYZE t1",
                    "ANALYZE v1",
                    "ANALYZE f1",
                    "REINDEX",
                    "VACUUM",
                    "ALTER TABLE t2 ADD COLUMN n DEFAULT 3",
                ])
                .to_string(),
            10 => format!("WITH x(k) AS (VALUES(1),(2)) SELECT k, ({e}) FROM x, {t}"),
            _ => format!("SELECT * FROM (SELECT {e} FROM {t}) WHERE 1"),
        };
        script.push_str(&stmt);
        script.push_str(";\n");
    }
    let dir = tmp("gen_never_decline", "t.db");
    let trace = dir.with_file_name("trace");
    let out = run(
        env!("CARGO_BIN_EXE_graphitesql"),
        &dir,
        Some(&trace),
        &script,
    );
    let fell_back = std::fs::read_to_string(&trace).unwrap_or_default();
    let _ = std::fs::remove_dir_all(dir.parent().unwrap());
    let bad: Vec<&str> = out
        .lines()
        .chain(fell_back.lines())
        .filter(|l| {
            l.contains("vm-fallback")
                || l.contains("not yet implemented")
                || l.contains("internal error")
                || l.contains("panicked")
        })
        .collect();
    assert!(bad.is_empty(), "declines:\n{}", bad.join("\n"));
}
