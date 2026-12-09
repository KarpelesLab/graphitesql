//! Parity gates for the ALTER TABLE / ANALYZE shapes the VM used to hand to
//! the legacy executor: renames over recursive CTEs, virtual tables and
//! table-valued functions (`renameResolveTrigger` / `sqlite3SelectPrep` in
//! rename mode), TEMP triggers on attached tables, `ADD COLUMN` on
//! non-ASCII schema text (`addColOffset`, `alterRtrimFragment`), and
//! `ANALYZE` of views, virtual tables and eponymous modules.
//!
//! Each script runs through the real `sqlite3` (3.55.0) shell and the
//! `graphitesql` shell on fresh databases; the two outputs must be
//! identical, and no statement of the script may fall back to the legacy
//! executor (`GRAPHITESQL_VM_TRACE`, when the build still has one).

#![cfg(feature = "std")]

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn sqlite3_available() -> bool {
    Command::new("sqlite3")
        .arg("--version")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).starts_with("3.55."))
}

fn tmp(tag: &str, ext: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("graphitesql_vm_decline_audit_alter");
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(format!("{tag}_{}.{ext}", std::process::id()));
    let _ = std::fs::remove_file(&p);
    p
}

/// Run `script` through `cmd` on `db` (stdout then stderr).
fn run(cmd: &str, db: &Path, trace: Option<&Path>, script: &str) -> String {
    use std::io::Write;
    let mut c = Command::new(cmd);
    c.arg("-batch").arg(db);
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
    check_setup(tag, "", script);
}

/// [`check`], on databases both first built by `sqlite3` running `setup`
/// (with `SQLITE_DBCONFIG_DEFENSIVE` off, so that it may write the schema).
fn check_setup(tag: &str, setup: &str, script: &str) {
    if !sqlite3_available() {
        eprintln!("sqlite3 3.55 not available; skipping");
        return;
    }
    let a = tmp(&format!("{tag}_a"), "db");
    let b = tmp(&format!("{tag}_b"), "db");
    let t = tmp(tag, "trace");
    if !setup.is_empty() {
        let s = format!(".dbconfig defensive off\n{setup}");
        run("sqlite3", &a, None, &s);
        run("sqlite3", &b, None, &s);
    }
    let want = run("sqlite3", &a, None, script);
    let got = run(env!("CARGO_BIN_EXE_graphitesql"), &b, Some(&t), script);
    let trace = std::fs::read_to_string(&t).unwrap_or_default();
    for p in [&a, &b, &t] {
        let _ = std::fs::remove_file(p);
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
            "{tag}: output differs at line {i}\n sqlite3: {:?}\n graphite: {:?}",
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

const DUMP: &str = "SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY name;\n\
                    SELECT name, sql FROM sqlite_temp_schema ORDER BY name;\n\
                    PRAGMA integrity_check;\n";

#[test]
fn rename_over_recursive_cte() {
    let cases = [
        "CREATE VIEW v AS WITH RECURSIVE r(n) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM r WHERE n<3) SELECT * FROM r;
         ALTER TABLE t RENAME a TO c; ALTER TABLE t RENAME TO u;",
        "CREATE VIEW v AS WITH RECURSIVE r(n) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM r, t WHERE n<a) SELECT * FROM r;
         ALTER TABLE t RENAME a TO c;",
        "CREATE VIEW v AS WITH RECURSIVE r AS (SELECT a, b FROM t UNION SELECT a+1, b FROM r WHERE a<3) SELECT a, b FROM r;
         ALTER TABLE t RENAME a TO c;",
        "CREATE VIEW v AS WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<(SELECT max(a) FROM t)) SELECT * FROM r;
         ALTER TABLE t RENAME a TO c;",
        "CREATE VIEW v AS WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM r WHERE n<3 UNION ALL SELECT a FROM t JOIN r ON a=n) SELECT * FROM r;
         ALTER TABLE t RENAME a TO c;",
        "CREATE VIEW v AS WITH RECURSIVE r(n) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM r WHERE n<3 ORDER BY 1 LIMIT 10) SELECT * FROM r;
         ALTER TABLE t RENAME a TO c;",
        "CREATE VIEW v AS WITH RECURSIVE r(n) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM r WHERE n<3),
           s(k) AS (SELECT n FROM r UNION ALL SELECT k-1 FROM s WHERE k>0) SELECT * FROM s;
         ALTER TABLE t RENAME a TO c; ALTER TABLE t RENAME TO u;",
        "CREATE VIEW v AS SELECT * FROM t WHERE a IN (WITH RECURSIVE r(n) AS (SELECT b FROM t UNION ALL SELECT n+1 FROM r WHERE n<3) SELECT n FROM r);
         ALTER TABLE t RENAME a TO c; ALTER TABLE t RENAME b TO d;",
        "CREATE VIEW v AS WITH RECURSIVE r(a) AS (SELECT a FROM t UNION ALL SELECT a+1 FROM r WHERE a<3) SELECT r.a, t.b FROM r, t;
         ALTER TABLE t RENAME a TO c;",
        "CREATE TABLE w(x); CREATE TRIGGER tr AFTER INSERT ON w BEGIN
           INSERT INTO t WITH RECURSIVE r(n) AS (SELECT new.x UNION ALL SELECT n+1 FROM r WHERE n<5) SELECT n, n FROM r; END;
         ALTER TABLE t RENAME a TO c; ALTER TABLE w RENAME x TO y; INSERT INTO w VALUES(1); SELECT * FROM t;",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t SELECT * FROM
           (WITH RECURSIVE r(n,m) AS (SELECT new.a, 1 UNION ALL SELECT n+1, m FROM r WHERE n<3) SELECT * FROM r); END;
         ALTER TABLE t RENAME a TO c;",
    ];
    for (i, c) in cases.iter().enumerate() {
        check(
            &format!("cte{i}"),
            &format!("CREATE TABLE t(a,b);\n{c}\n{DUMP}"),
        );
    }
}

#[test]
fn rename_over_bad_recursive_cte() {
    // Views only writable_schema can store: the errors of
    // resolveFromTermToCte.
    let views = [
        "WITH RECURSIVE r(n) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM r, r AS r2 WHERE n<3) SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT a FROM r UNION ALL SELECT n+1 FROM r WHERE n<3) SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM r WHERE n<(SELECT count(*) FROM r)) SELECT * FROM r",
        "WITH RECURSIVE r(n) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM (SELECT * FROM r)) SELECT * FROM r",
        "WITH RECURSIVE r(n,m) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM r) SELECT * FROM r",
        "WITH r(n) AS (SELECT a FROM t UNION ALL SELECT n+1 FROM r INTERSECT SELECT 1) SELECT * FROM r",
    ];
    for (i, v) in views.iter().enumerate() {
        check_setup(
            &format!("badcte{i}"),
            &format!(
                "CREATE TABLE t(a,b); PRAGMA writable_schema=ON;
                 INSERT INTO sqlite_schema VALUES('view','v','v',0,'CREATE VIEW v AS {v}');"
            ),
            "ALTER TABLE t RENAME a TO c;\nSELECT sql FROM sqlite_schema;\n",
        );
    }
}

#[test]
fn rename_over_virtual_tables() {
    let cases = [
        "CREATE VIRTUAL TABLE f USING fts5(x); CREATE VIEW v AS SELECT * FROM t, f; ALTER TABLE t RENAME a TO c;",
        "CREATE VIRTUAL TABLE f USING fts5(x); CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO f(x) VALUES(new.a); END;
         ALTER TABLE t RENAME a TO c;",
        "CREATE VIRTUAL TABLE f USING fts5(x); CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO f(x) SELECT a FROM t; END;
         ALTER TABLE t RENAME a TO c;",
        "CREATE VIRTUAL TABLE f USING fts5(x); CREATE TRIGGER tr AFTER INSERT ON t BEGIN
           UPDATE f SET x=new.a WHERE x MATCH 'a'; DELETE FROM f WHERE x=new.b; END;
         ALTER TABLE t RENAME b TO c; ALTER TABLE f RENAME TO g;",
        "CREATE VIRTUAL TABLE r USING rtree(id, x0, x1); CREATE VIEW v AS SELECT * FROM t, r WHERE r.id=t.a;
         ALTER TABLE t RENAME a TO y; ALTER TABLE r RENAME TO r2;",
        "CREATE VIRTUAL TABLE f USING fts5(x, y); CREATE VIEW v AS SELECT f.x, t.a, rank FROM t, f WHERE f MATCH t.b ORDER BY rank;
         ALTER TABLE t RENAME b TO z;",
        "CREATE VIRTUAL TABLE f USING fts5(x); CREATE VIEW v AS SELECT * FROM t NATURAL JOIN f; ALTER TABLE t RENAME a TO x;",
        "CREATE VIRTUAL TABLE f USING fts5(x); CREATE TRIGGER tr AFTER INSERT ON t BEGIN
           UPDATE f SET x = new.a WHERE rowid=new.b; DELETE FROM f WHERE f MATCH new.a; INSERT INTO f(f) VALUES('optimize'); END;
         ALTER TABLE t RENAME a TO c; ALTER TABLE f RENAME TO g;",
        "CREATE VIRTUAL TABLE r USING rtree(id, x0, x1); INSERT INTO r VALUES(1,2,3); ALTER TABLE r RENAME TO \"ř\"; SELECT * FROM \"ř\";",
        "CREATE VIRTUAL TABLE f USING fts4(x); INSERT INTO f VALUES('hello'); ALTER TABLE f RENAME TO g;
         SELECT * FROM g WHERE g MATCH 'hello';",
        "CREATE VIRTUAL TABLE f USING fts5(x); ALTER TABLE f RENAME COLUMN x TO y;",
        "CREATE VIRTUAL TABLE f USING fts5(x); ALTER TABLE f DROP COLUMN x;",
        "CREATE VIRTUAL TABLE f USING fts5(x); ALTER TABLE f ADD COLUMN y;",
    ];
    for (i, c) in cases.iter().enumerate() {
        check(
            &format!("vtab{i}"),
            &format!("CREATE TABLE t(a,b);\n{c}\n{DUMP}"),
        );
    }
}

#[test]
fn rename_with_unknown_module() {
    let setup = "CREATE TABLE t(a,b); PRAGMA writable_schema=ON;
                 INSERT INTO sqlite_schema VALUES('table','x','x',0,'CREATE VIRTUAL TABLE x USING nosuch(a)');";
    check_setup("nomod0", setup, "ALTER TABLE x RENAME TO y;\n");
    check_setup(
        "nomod1",
        setup,
        "ALTER TABLE t RENAME TO u; CREATE VIEW v AS SELECT * FROM u; ALTER TABLE u RENAME a TO b;\nSELECT name FROM sqlite_schema;\n",
    );
    check_setup(
        "nomod2",
        &format!(
            "{setup} INSERT INTO sqlite_schema VALUES('view','v','v',0,'CREATE VIEW v AS SELECT * FROM t, x');"
        ),
        "ALTER TABLE t RENAME a TO c;\n",
    );
}

#[test]
fn rename_over_table_valued_functions() {
    let cases = [
        "CREATE VIEW v AS SELECT * FROM t, json_each(t.b); ALTER TABLE t RENAME a TO c; ALTER TABLE t RENAME b TO d;",
        "CREATE VIEW v AS SELECT key, a FROM t, json_each(t.b) WHERE value=a; ALTER TABLE t RENAME a TO c;",
        "CREATE VIEW v AS SELECT * FROM t JOIN json_each(b) j ON j.value=t.a; ALTER TABLE t RENAME b TO x;",
        "CREATE VIEW v AS SELECT * FROM t NATURAL JOIN json_tree(t.b); ALTER TABLE t RENAME b TO x;",
        "CREATE VIEW v AS SELECT * FROM generate_series(1,3) g, t WHERE g.value=t.a; ALTER TABLE t RENAME a TO y;",
        "CREATE VIEW v AS SELECT * FROM pragma_table_info('t') p, t; ALTER TABLE t RENAME a TO y;",
        "CREATE VIEW v AS SELECT key, value, json, a FROM t, json_each(t.b); ALTER TABLE t RENAME a TO y;",
        "CREATE VIEW v AS SELECT * FROM t; CREATE VIEW w AS SELECT * FROM v, json_each(v.b); ALTER TABLE t RENAME b TO z;",
        "CREATE TRIGGER tr AFTER INSERT ON t BEGIN INSERT INTO t SELECT value, key FROM json_each(new.b);
           UPDATE t SET a=j.value FROM json_each(new.b) j WHERE j.key=t.b; END;
         ALTER TABLE t RENAME b TO z;",
        "CREATE VIEW v AS SELECT * FROM t, dbstat d WHERE d.name=t.a; ALTER TABLE t RENAME a TO c;",
        "CREATE TEMP VIEW tv AS SELECT * FROM t, pragma_table_info('t'); ALTER TABLE t RENAME a TO c;",
    ];
    for (i, c) in cases.iter().enumerate() {
        check(
            &format!("tvf{i}"),
            &format!("CREATE TABLE t(a,b);\n{c}\n{DUMP}"),
        );
    }
}

#[test]
fn temp_trigger_on_attached_table() {
    let base = "ATTACH ':memory:' AS aux; CREATE TABLE aux.t(a, b, c); CREATE TABLE u(x, y, z);
                CREATE INDEX aux.ai ON t(b);
                CREATE TEMP TRIGGER tt AFTER INSERT ON aux.t BEGIN INSERT INTO main.u VALUES(new.a, new.b, new.c); END;
                INSERT INTO aux.t VALUES(1,2,3);";
    let cases = [
        "ALTER TABLE u RENAME TO zz;",
        "ALTER TABLE aux.t RENAME TO \"Ä\"; ALTER TABLE u RENAME y TO q;",
        "ALTER TABLE aux.t RENAME COLUMN a TO \"n x\"; ALTER TABLE u DROP COLUMN z;",
        "ALTER TABLE aux.t DROP COLUMN b;",
        "ALTER TABLE aux.t RENAME c TO q; ALTER TABLE aux.t DROP COLUMN c;",
    ];
    for (i, c) in cases.iter().enumerate() {
        check(&format!("ttrig{i}"), &format!("{base}\n{c}\n{DUMP}"));
    }
}

#[test]
fn add_column_schema_text() {
    let cases = [
        "CREATE TABLE \"té\"(a, \"bé\"); ALTER TABLE \"té\" ADD COLUMN c; INSERT INTO \"té\" VALUES(1,2,3); SELECT * FROM \"té\";",
        "CREATE TABLE t(a /* é */); ALTER TABLE t ADD COLUMN c DEFAULT 'ü'; INSERT INTO t(a) VALUES(1); SELECT * FROM t;",
        "CREATE TABLE \"ü\"(a, b, PRIMARY KEY(a)); ALTER TABLE \"ü\" ADD d TEXT DEFAULT 'x';",
        "CREATE TABLE t(a); ALTER TABLE t ADD c -- trailing\n;",
        "CREATE TABLE t(a); ALTER TABLE t ADD c /* a */ /* b */;",
        "CREATE TABLE t(a); ALTER TABLE t ADD COLUMN column;",
        "CREATE TABLE t(a); ALTER TABLE t ADD COLUMN column column;",
        "CREATE TABLE t(a); ALTER TABLE t ADD COLUMN int;",
        "CREATE TABLE t(a); ALTER TABLE t ADD COLUMN \"column\" int;",
        "CREATE TABLE t(a); ALTER TABLE t ADD [column] int;",
        "CREATE TABLE t(a); ALTER TABLE t ADD COLUMN c int; -- after\n",
        "CREATE TABLE t(a); ALTER TABLE t ADD COLUMN c int /* x */ -- y\n;",
        "CREATE TABLE t /* hi */ (a, CONSTRAINT x CHECK(a>0)); ALTER TABLE t ADD COLUMN c int /* x *//**/ ;",
        "CREATE TABLE \"τ\"(a, b, c); ALTER TABLE \"τ\" RENAME TO \"σ\"; ALTER TABLE \"σ\" RENAME COLUMN b TO \"β\"; ALTER TABLE \"σ\" DROP COLUMN a;",
        "CREATE TABLE t(a /* ü */, b -- é\n, c); CREATE INDEX i ON t(b); CREATE VIEW v AS SELECT \"b\" AS \"ß\" FROM t;
         ALTER TABLE t RENAME b TO \"ẞ\"; ALTER TABLE t DROP COLUMN c; ALTER TABLE t RENAME TO \"ü\";",
        "ATTACH ':memory:' AS aux; CREATE TABLE aux.\"ê\"(a); ALTER TABLE aux.\"ê\" ADD \"ç\" DEFAULT 'à'; SELECT sql FROM aux.sqlite_schema;",
        "CREATE TABLE \"ü\"(a); EXPLAIN ALTER TABLE \"ü\" ADD COLUMN \"é\" DEFAULT 'ö';",
        "CREATE TABLE t(a); ALTER TABLE t DROP COLUMN c;",
        "CREATE TABLE t(a,b); ALTER TABLE t RENAME COLUMN c TO d;",
        "CREATE TABLE t(a,b); ALTER TABLE main.t DROP \"zz\";",
    ];
    for (i, c) in cases.iter().enumerate() {
        check(&format!("addcol{i}"), &format!("{c}\n{DUMP}"));
    }
}

#[test]
fn analyze_unordinary_objects() {
    let cases = [
        "CREATE VIRTUAL TABLE f USING fts5(x); ANALYZE f; SELECT * FROM sqlite_stat1; EXPLAIN ANALYZE f;",
        "CREATE TABLE t(a); CREATE INDEX i ON t(a); INSERT INTO t VALUES(1); ANALYZE; CREATE VIEW v AS SELECT 1;
         ANALYZE v; SELECT * FROM sqlite_stat1; EXPLAIN ANALYZE v;",
        "CREATE VIRTUAL TABLE r USING rtree(id,x0,x1); ANALYZE r; SELECT * FROM sqlite_stat1; EXPLAIN ANALYZE r;",
        "ANALYZE json_each; SELECT name FROM sqlite_schema; EXPLAIN ANALYZE json_each;",
        "ANALYZE pragma_table_info; ANALYZE main.json_each; SELECT name FROM sqlite_schema;",
        "ANALYZE fts5;",
        "CREATE TABLE t(a); CREATE VIEW v AS SELECT 1; ANALYZE main.v; SELECT name FROM sqlite_schema;",
        "CREATE TEMP VIEW v AS SELECT 1; ANALYZE v; ANALYZE temp.v; SELECT name FROM sqlite_temp_schema;",
        "CREATE TABLE t(a); CREATE INDEX i ON t(a); INSERT INTO t VALUES (1),(2); CREATE TEMP VIEW t AS SELECT 1;
         ANALYZE t; ANALYZE main.t; SELECT * FROM sqlite_stat1; EXPLAIN ANALYZE t;",
        "ATTACH ':memory:' AS aux; CREATE VIEW aux.v AS SELECT 1; ANALYZE aux.v; SELECT name FROM aux.sqlite_schema;",
        "CREATE VIRTUAL TABLE f USING fts5(x); CREATE TABLE sqlite_stat1(tbl,idx,stat);
         INSERT INTO sqlite_stat1 VALUES('f',NULL,'5'); ANALYZE f; SELECT * FROM sqlite_stat1;",
        "CREATE TABLE \"ü\"(a); CREATE INDEX \"ï\" ON \"ü\"(a); INSERT INTO \"ü\" VALUES(1),(2); ANALYZE \"ü\"; ANALYZE \"ï\";
         SELECT * FROM sqlite_stat1;",
        "ANALYZE temp; SELECT name FROM sqlite_temp_schema;",
    ];
    for (i, c) in cases.iter().enumerate() {
        check(&format!("analyze{i}"), &format!("{c}\n"));
    }
}
